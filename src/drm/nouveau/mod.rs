/*
 *
 *       src/drm/nouveau/mod.rs
 *       Linux-ABI nouveau DRM driver core (VM_BIND / EXEC / GEM / channels)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Implements the modern Linux `nouveau` DRM UAPI (`include/uapi/drm/nouveau_drm.h`)
//! used by Mesa `NVK` (Vulkan 1.4), `Zink` (OpenGL over Vulkan), and `libdrm_nouveau`:
//! * `GETPARAM` / `GET_ZCULL_INFO`
//! * `VM_INIT` / `VM_BIND` (sync & async, sparse regions, split/replace, TLB flush)
//! * `CHANNEL_ALLOC` / `CHANNEL_FREE` / `EXEC` (multi-pushbuf + binary/timeline syncobjs)
//! * `GEM_NEW` / `GEM_INFO` / `GEM_CPU_PREP` / `GEM_CPU_FINI` (VRAM via BAR1 + GART sysmem)
//!
//! Hardware specifics (GSP-RM R570.190, Turing/Ampere/Ada `VER2` GMMU page tables,
//! `CHANNEL_GPFIFO_A`, `0xc597` 3D / `0xc5c0` Compute / `0xc5b5` Copy, TLB flush,
//! semaphore fences) sit behind [`NouveauBackend`], registered by `modules/xjgpu.ko`
//! via `src/module/nouveau.rs`.

pub mod abi;
pub mod bo;
pub mod chan;
#[cfg(feature = "boot-self-test")]
pub mod self_test;
pub mod vmm;

use super::{
    self as drm, Device, DeviceConfig, Driver, DriverFile, File, GemBacking, Ioctl,
    syncobj::{self, Fence, FenceSource},
};
use crate::{sync::SpinLock, user::uaccess, vfs::VfsError};
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec, vec::Vec};
use bo::NouveauBo;
use chan::NouveauChannel;
use core::sync::atomic::{AtomicI32, Ordering};
use vmm::NouveauVm;

/// Static hardware properties returned by [`NouveauBackend::info`].
#[derive(Clone, Debug)]
pub struct NouveauInfo {
    pub name: String,
    pub pci_address: String,
    pub pci_vendor: u32,
    pub pci_device: u32,
    pub chipset_id: u32,
    pub fb_size: u64,
    pub vram_bar_size: u64,
    pub agp_size: u64,
    pub graph_units: u32,
    pub exec_push_max: u32,
    pub va_bits: u32,
    pub class_3d: u32,
    pub class_compute: u32,
    pub class_copy: u32,
    pub has_vma_tilemode: bool,
    pub zcull: abi::GetZcullInfo,
}

/// Hardware backend contract implemented by real GPU drivers (e.g. `xjgpu`
/// Turing/Ampere/Ada GSP-RM backend) and by the boot self-test backend.
pub trait NouveauBackend: Send + Sync + 'static {
    fn info(&self) -> &NouveauInfo;
    fn vram_used(&self) -> u64;
    fn ptimer_ns(&self) -> u64 {
        crate::time::uptime_micros().saturating_mul(1000)
    }

    /// Allocate `size` bytes (page aligned) in device VRAM with `align`
    /// alignment. Returns `(vram_offset, optional_bar1_phys)`.
    fn vram_alloc(&self, size: u64, align: u64) -> Result<(u64, Option<u64>), VfsError>;
    fn vram_free(&self, offset: u64);

    /// Create/destroy a per-client GPU virtual address space (GMMU PDB root).
    fn vm_create(&self, kernel_addr: u64, kernel_size: u64) -> Result<u64, VfsError>;
    fn vm_destroy(&self, hw_vas: u64);
    /// Map contiguous physical memory (`is_vram` selects VID_MEM vs COH_SYS_MEM).
    fn vm_map(
        &self,
        hw_vas: u64,
        va: u64,
        phys: u64,
        size: u64,
        is_vram: bool,
        tile_flags: u32,
    ) -> Result<(), VfsError>;
    /// Install sparse (zero-read / drop-write) PTEs covering `[va, va + size)`.
    fn vm_map_sparse(&self, hw_vas: u64, va: u64, size: u64) -> Result<(), VfsError>;
    fn vm_unmap(&self, hw_vas: u64, va: u64, size: u64) -> Result<(), VfsError>;
    fn vm_tlb_flush(&self, hw_vas: u64) -> Result<(), VfsError>;

    /// Allocate/free a hardware GPFIFO channel bound to `hw_vas`.
    fn channel_alloc(&self, hw_vas: u64, engine: u32) -> Result<u64, VfsError>;
    fn channel_free(&self, hw_chan: u64);
    /// Submit push buffers into `hw_chan`'s GPFIFO and ring USERD doorbell.
    fn channel_exec(
        &self,
        hw_chan: u64,
        pushes: &[abi::ExecPush],
    ) -> Result<Arc<dyn FenceSource>, VfsError>;

    /// Optional hook to poll pending hardware fences.
    fn kick(&self) {}
}

pub struct NouveauDevice {
    pub backend: Arc<dyn NouveauBackend>,
    next_channel: Arc<AtomicI32>,
}

impl NouveauDevice {
    pub fn new(backend: Arc<dyn NouveauBackend>) -> Self {
        Self {
            backend,
            next_channel: Arc::new(AtomicI32::new(1)),
        }
    }
}

impl Driver for NouveauDevice {
    fn set_mode(&self, _pipe: usize, _mode: Option<&drm::Mode>) -> Result<(), VfsError> {
        Ok(())
    }

    fn update_plane(&self, _pipe: usize, _update: &drm::PlaneUpdate) -> Result<(), VfsError> {
        Ok(())
    }

    fn create_dumb(
        &self,
        width: u32,
        height: u32,
        bpp: u32,
    ) -> Result<(Arc<dyn GemBacking>, u32), VfsError> {
        let pitch = (width * bpp.div_ceil(8)).div_ceil(64) * 64;
        let bo = NouveauBo::new(
            &self.backend,
            u64::from(pitch) * u64::from(height),
            4096,
            abi::GEM_DOMAIN_GART | abi::GEM_DOMAIN_MAPPABLE,
            0,
            0,
        )?;
        Ok((Arc::new(bo), pitch))
    }

    fn ioctl_descriptor(&self, nr: u8) -> Option<(usize, u32)> {
        abi::ioctl_descriptor(nr)
    }

    fn open(&self, _file: &Arc<File>) -> Result<Option<Arc<dyn DriverFile>>, VfsError> {
        Ok(Some(Arc::new(NouveauFile {
            backend: self.backend.clone(),
            next_channel: self.next_channel.clone(),
            vm: SpinLock::new(None),
            has_bo_or_chan: core::sync::atomic::AtomicBool::new(false),
            channels: SpinLock::new(BTreeMap::new()),
        })))
    }

    fn kick(&self) {
        self.backend.kick();
    }
}

pub struct NouveauFile {
    backend: Arc<dyn NouveauBackend>,
    next_channel: Arc<AtomicI32>,
    vm: SpinLock<Option<Arc<NouveauVm>>>,
    has_bo_or_chan: core::sync::atomic::AtomicBool,
    channels: SpinLock<BTreeMap<i32, Arc<NouveauChannel>>>,
}

fn read_syncs(ptr: u64, count: u32) -> Result<Vec<abi::Sync>, VfsError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    if count > 4096 {
        return Err(VfsError::InvalidArgument);
    }
    let bytes = uaccess::read_vec(
        ptr,
        (count as usize)
            .checked_mul(16)
            .ok_or(VfsError::InvalidArgument)?,
        1024 * 1024,
    )?;
    let mut out = Vec::with_capacity(count as usize);
    for chunk in bytes.chunks_exact(16) {
        let flags = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
        let handle = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
        let timeline_value = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let kind = flags & abi::SYNC_TYPE_MASK;
        if flags & !abi::SYNC_TYPE_MASK != 0
            || (kind != abi::SYNC_SYNCOBJ && kind != abi::SYNC_TIMELINE_SYNCOBJ)
        {
            return Err(VfsError::InvalidArgument);
        }
        out.push(abi::Sync {
            flags,
            handle,
            timeline_value,
        });
    }
    Ok(out)
}

fn wait_syncs(
    file: &File,
    backend: &Arc<dyn NouveauBackend>,
    syncs: &[abi::Sync],
) -> Result<(), VfsError> {
    if syncs.is_empty() {
        return Ok(());
    }
    let targets: Vec<(Arc<syncobj::SyncObject>, u64)> = {
        let table = file.syncobjs();
        let mut out = Vec::with_capacity(syncs.len());
        for s in syncs {
            let point = if s.flags & abi::SYNC_TYPE_MASK == abi::SYNC_TIMELINE_SYNCOBJ {
                s.timeline_value
            } else {
                0
            };
            out.push((table.get(s.handle)?, point));
        }
        out
    };
    let deadline = crate::time::uptime_micros().saturating_add(5_000_000);
    for (so, point) in targets {
        loop {
            backend.kick();
            let seen = syncobj::fence_events();
            if let Some(fence) = so.fence(point) {
                let status = fence.status();
                if status > 0 {
                    break;
                }
                if status < 0 {
                    return Err(VfsError::IoError);
                }
            }
            if crate::time::uptime_micros() >= deadline {
                return Err(VfsError::TimedOut);
            }
            syncobj::wait_fence_event(seen, Some(deadline));
        }
    }
    Ok(())
}

fn signal_syncs(file: &File, syncs: &[abi::Sync], fence: &Arc<Fence>) -> Result<(), VfsError> {
    if syncs.is_empty() {
        return Ok(());
    }
    let table = file.syncobjs();
    for s in syncs {
        let so = table.get(s.handle)?;
        let point = if s.flags & abi::SYNC_TYPE_MASK == abi::SYNC_TIMELINE_SYNCOBJ {
            s.timeline_value
        } else {
            0
        };
        so.insert(point, fence.clone())?;
    }
    Ok(())
}

impl NouveauFile {
    pub fn getparam(&self, param: u64) -> Result<u64, VfsError> {
        let info = self.backend.info();
        Ok(match param {
            abi::GETPARAM_PCI_VENDOR => u64::from(info.pci_vendor),
            abi::GETPARAM_PCI_DEVICE => u64::from(info.pci_device),
            abi::GETPARAM_BUS_TYPE => abi::NV_PCIE,
            abi::GETPARAM_FB_SIZE => info.fb_size,
            abi::GETPARAM_AGP_SIZE => info.agp_size,
            abi::GETPARAM_CHIPSET_ID => u64::from(info.chipset_id),
            abi::GETPARAM_VM_VRAM_BASE => 0,
            abi::GETPARAM_GRAPH_UNITS => u64::from(info.graph_units),
            abi::GETPARAM_PTIMER_TIME => self.backend.ptimer_ns(),
            abi::GETPARAM_HAS_BO_USAGE => 1,
            abi::GETPARAM_HAS_PAGEFLIP => 1,
            abi::GETPARAM_EXEC_PUSH_MAX => u64::from(info.exec_push_max),
            abi::GETPARAM_VRAM_BAR_SIZE => info.vram_bar_size,
            abi::GETPARAM_VRAM_USED => self.backend.vram_used(),
            abi::GETPARAM_HAS_VMA_TILEMODE => u64::from(info.has_vma_tilemode),
            _ => return Err(VfsError::InvalidArgument),
        })
    }

    pub fn vm_init(&self, kernel_addr: u64, kernel_size: u64) -> Result<(), VfsError> {
        if self.has_bo_or_chan.load(Ordering::Acquire) {
            return Err(VfsError::NotSupported);
        }
        let mut vm_guard = self.vm.lock();
        if vm_guard.is_some() {
            return Err(VfsError::InvalidArgument);
        }
        let vm = Arc::new(NouveauVm::new(
            self.backend.clone(),
            kernel_addr,
            kernel_size,
        )?);
        *vm_guard = Some(vm);
        Ok(())
    }

    pub fn vm_bind(
        &self,
        file: &File,
        op_count: u32,
        flags: u32,
        wait_count: u32,
        sig_count: u32,
        wait_ptr: u64,
        sig_ptr: u64,
        op_ptr: u64,
    ) -> Result<(), VfsError> {
        let vm = self.vm.lock().clone().ok_or(VfsError::InvalidArgument)?;
        if flags & !abi::VM_BIND_RUN_ASYNC != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let is_async = flags & abi::VM_BIND_RUN_ASYNC != 0;
        if !is_async && (wait_count != 0 || sig_count != 0) {
            return Err(VfsError::InvalidArgument);
        }
        if op_count > 4096 {
            return Err(VfsError::InvalidArgument);
        }
        let waits = read_syncs(wait_ptr, wait_count)?;
        let sigs = read_syncs(sig_ptr, sig_count)?;
        let mut ops = Vec::with_capacity(op_count as usize);
        if op_count != 0 {
            let bytes = uaccess::read_vec(
                op_ptr,
                (op_count as usize)
                    .checked_mul(40)
                    .ok_or(VfsError::InvalidArgument)?,
                1024 * 1024,
            )?;
            for chunk in bytes.chunks_exact(40) {
                let op = abi::VmBindOp {
                    op: u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                    flags: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                    handle: u32::from_le_bytes(chunk[8..12].try_into().unwrap()),
                    pad: u32::from_le_bytes(chunk[12..16].try_into().unwrap()),
                    addr: u64::from_le_bytes(chunk[16..24].try_into().unwrap()),
                    bo_offset: u64::from_le_bytes(chunk[24..32].try_into().unwrap()),
                    range: u64::from_le_bytes(chunk[32..40].try_into().unwrap()),
                };
                let bo = if op.op == abi::VM_BIND_OP_MAP && op.flags & abi::VM_BIND_SPARSE == 0 {
                    Some(file.object(op.handle)?)
                } else {
                    None
                };
                ops.push((op, bo));
            }
        }
        wait_syncs(file, &self.backend, &waits)?;
        let _touched = vm.apply_ops(&ops)?;
        if is_async {
            signal_syncs(file, &sigs, &Fence::signaled())?;
        }
        Ok(())
    }

    pub fn channel_alloc(&self, engine_mask: u32) -> Result<abi::ChannelAlloc, VfsError> {
        let vm = self.vm.lock().clone().ok_or(VfsError::NotSupported)?;
        let id = self.next_channel.fetch_add(1, Ordering::Relaxed);
        let (chan, resp) = NouveauChannel::alloc(self.backend.clone(), vm, id, engine_mask)?;
        self.has_bo_or_chan.store(true, Ordering::Release);
        self.channels.lock().insert(id, Arc::new(chan));
        Ok(resp)
    }

    pub fn channel_free(&self, id: i32) -> Result<(), VfsError> {
        let chan = self.channels.lock().remove(&id).ok_or(VfsError::NotFound)?;
        drop(chan);
        Ok(())
    }

    pub fn exec(
        &self,
        file: &File,
        channel_id: i32,
        push_count: u32,
        wait_count: u32,
        sig_count: u32,
        wait_ptr: u64,
        sig_ptr: u64,
        push_ptr: u64,
    ) -> Result<(), VfsError> {
        let chan = self
            .channels
            .lock()
            .get(&channel_id)
            .cloned()
            .ok_or(VfsError::InvalidArgument)?;
        if push_count > self.backend.info().exec_push_max {
            return Err(VfsError::InvalidArgument);
        }
        let waits = read_syncs(wait_ptr, wait_count)?;
        let sigs = read_syncs(sig_ptr, sig_count)?;
        let mut pushes = Vec::with_capacity(push_count as usize);
        if push_count != 0 {
            let bytes = uaccess::read_vec(
                push_ptr,
                (push_count as usize)
                    .checked_mul(16)
                    .ok_or(VfsError::InvalidArgument)?,
                1024 * 1024,
            )?;
            for chunk in bytes.chunks_exact(16) {
                pushes.push(abi::ExecPush {
                    va: u64::from_le_bytes(chunk[0..8].try_into().unwrap()),
                    va_len: u32::from_le_bytes(chunk[8..12].try_into().unwrap()),
                    flags: u32::from_le_bytes(chunk[12..16].try_into().unwrap()),
                });
            }
        }
        wait_syncs(file, &self.backend, &waits)?;
        let fence = chan.exec(&pushes)?;
        signal_syncs(file, &sigs, &fence)?;
        Ok(())
    }

    pub fn gem_new(&self, file: &File, req: &mut abi::GemNew) -> Result<(), VfsError> {
        let bo = Arc::new(NouveauBo::new(
            &self.backend,
            req.info.size,
            req.align,
            req.info.domain,
            req.info.tile_mode,
            req.info.tile_flags,
        )?);
        let (handle, obj) = file.add_object(bo.clone())?;
        self.has_bo_or_chan.store(true, Ordering::Release);
        req.info.handle = handle;
        req.info.domain = bo.domain;
        req.info.size = bo.size;
        req.info.offset = bo.legacy_offset();
        req.info.map_handle = obj.mmap_offset();
        Ok(())
    }

    pub fn gem_info(&self, file: &File, info: &mut abi::GemInfo) -> Result<(), VfsError> {
        let obj = file.object(info.handle)?;
        let bo = obj
            .backing::<NouveauBo>()
            .ok_or(VfsError::InvalidArgument)?;
        info.domain = bo.domain;
        info.size = bo.size;
        info.offset = bo.legacy_offset();
        info.map_handle = obj.mmap_offset();
        info.tile_mode = bo.tile_mode;
        info.tile_flags = bo.tile_flags;
        Ok(())
    }
}

impl DriverFile for NouveauFile {
    fn ioctl(&self, file: &File, arg: &mut Ioctl) -> Result<(), VfsError> {
        match arg.nr {
            abi::NR_GETPARAM => {
                let value = self.getparam(arg.u64(0))?;
                arg.set_u64(8, value);
            }
            abi::NR_CHANNEL_ALLOC => {
                let engine_mask = arg.u32(4);
                let resp = self.channel_alloc(engine_mask)?;
                arg.set_u32(0, resp.fb_ctxdma_handle);
                arg.set_u32(4, resp.tt_ctxdma_handle);
                arg.set_u32(8, resp.channel as u32);
                arg.set_u32(12, resp.pushbuf_domains);
                arg.set_u32(16, resp.notifier_handle);
                for i in 0..8 {
                    let off = 20 + i * 8;
                    arg.set_u32(off, resp.subchan[i].handle);
                    arg.set_u32(off + 4, resp.subchan[i].grclass);
                }
                arg.set_u32(84, resp.nr_subchan);
            }
            abi::NR_CHANNEL_FREE => {
                self.channel_free(arg.u32(0) as i32)?;
            }
            abi::NR_VM_INIT => {
                self.vm_init(arg.u64(0), arg.u64(8))?;
            }
            abi::NR_VM_BIND => {
                self.vm_bind(
                    file,
                    arg.u32(0),
                    arg.u32(4),
                    arg.u32(8),
                    arg.u32(12),
                    arg.u64(16),
                    arg.u64(24),
                    arg.u64(32),
                )?;
            }
            abi::NR_EXEC => {
                self.exec(
                    file,
                    arg.u32(0) as i32,
                    arg.u32(4),
                    arg.u32(8),
                    arg.u32(12),
                    arg.u64(16),
                    arg.u64(24),
                    arg.u64(32),
                )?;
            }
            abi::NR_GET_ZCULL_INFO => {
                let z = self.backend.info().zcull;
                arg.set_u32(0, z.width_align_pixels);
                arg.set_u32(4, z.height_align_pixels);
                arg.set_u32(8, z.pixel_squares_by_aliquots);
                arg.set_u32(12, z.aliquot_total);
                arg.set_u32(16, z.zcull_region_byte_multiplier);
                arg.set_u32(20, z.zcull_region_header_size);
                arg.set_u32(24, z.zcull_subregion_header_size);
                arg.set_u32(28, z.subregion_count);
                arg.set_u32(32, z.subregion_width_align_pixels);
                arg.set_u32(36, z.subregion_height_align_pixels);
                arg.set_u32(40, z.ctxsw_size);
                arg.set_u32(44, z.ctxsw_align);
            }
            abi::NR_GEM_NEW => {
                let mut req = abi::GemNew {
                    info: abi::GemInfo {
                        handle: arg.u32(0),
                        domain: arg.u32(4),
                        size: arg.u64(8),
                        offset: arg.u64(16),
                        map_handle: arg.u64(24),
                        tile_mode: arg.u32(32),
                        tile_flags: arg.u32(36),
                    },
                    channel_hint: arg.u32(40),
                    align: arg.u32(44),
                };
                self.gem_new(file, &mut req)?;
                arg.set_u32(0, req.info.handle);
                arg.set_u32(4, req.info.domain);
                arg.set_u64(8, req.info.size);
                arg.set_u64(16, req.info.offset);
                arg.set_u64(24, req.info.map_handle);
                arg.set_u32(32, req.info.tile_mode);
                arg.set_u32(36, req.info.tile_flags);
            }
            abi::NR_GEM_INFO => {
                let mut info = abi::GemInfo {
                    handle: arg.u32(0),
                    ..Default::default()
                };
                self.gem_info(file, &mut info)?;
                arg.set_u32(4, info.domain);
                arg.set_u64(8, info.size);
                arg.set_u64(16, info.offset);
                arg.set_u64(24, info.map_handle);
                arg.set_u32(32, info.tile_mode);
                arg.set_u32(36, info.tile_flags);
            }
            abi::NR_GEM_CPU_PREP => {
                let obj = file.object(arg.u32(0))?;
                let bo = obj
                    .backing::<NouveauBo>()
                    .ok_or(VfsError::InvalidArgument)?;
                let nowait = arg.u32(4) & abi::GEM_CPU_PREP_NOWAIT != 0;
                bo.cpu_prep(nowait)?;
            }
            abi::NR_GEM_CPU_FINI => {
                let _ = file.object(arg.u32(0))?;
            }
            abi::NR_SVM_INIT | abi::NR_SVM_BIND | abi::NR_GEM_PUSHBUF => {
                return Err(VfsError::NotSupported);
            }
            _ => return Err(VfsError::InvalidArgument),
        }
        Ok(())
    }

    fn poll(&self, _file: &File) {
        self.backend.kick();
    }

    fn needs_tick(&self) -> bool {
        true
    }
}

/// Register a hardware backend as a Linux-ABI `nouveau` DRM device exposing
/// `/dev/dri/cardN` and `/dev/dri/renderD128+N`.
pub fn register(
    backend: Arc<dyn NouveauBackend>,
    width: u32,
    height: u32,
) -> Result<Arc<Device>, VfsError> {
    let info = backend.info().clone();
    let w = width.max(640);
    let h = height.max(480);
    let pipe = drm::PipeConfig {
        connector_type: drm::ConnectorType::DisplayPort,
        has_edid: true,
        display: drm::ConnectorInfo {
            connected: true,
            modes: vec![drm::Mode {
                clock_khz: w.saturating_mul(h).saturating_mul(60) / 1000,
                hdisplay: w as u16,
                hsync_start: (w + 16) as u16,
                hsync_end: (w + 32) as u16,
                htotal: (w + 64) as u16,
                vdisplay: h as u16,
                vsync_start: (h + 4) as u16,
                vsync_end: (h + 8) as u16,
                vtotal: (h + 16) as u16,
                vrefresh: 60,
                flags: 2 | 8,
                preferred: true,
            }],
            width_mm: 0,
            height_mm: 0,
            edid: Vec::new(),
        },
        formats: vec![drm::fourcc::XRGB8888, drm::fourcc::ARGB8888],
        cursor: None,
    };
    let mut config = DeviceConfig::new(
        "nouveau",
        &format!(
            "NVIDIA {} ({:04x}:{:04x})",
            info.name, info.pci_vendor, info.pci_device
        ),
        "20261218",
        vec![pipe],
    );
    // Report modern nouveau ABI version (>= 1.4.0 for VM_BIND / EXEC / NVK).
    config.version = (1, 4, 0);
    config.render = true;
    config.prime = true;
    config.syncobj = true;
    config.prefer_shadow = false;
    config.takes_over_console = false;
    config.claims_firmware_fb = false;
    config.parent = Some(info.pci_address);
    // vendor/device are attributes of the PCI function behind `device`.
    config.attributes = vec![("chipset", format!("0x{:x}", info.chipset_id))];
    drm::register(config, Arc::new(NouveauDevice::new(backend)))
}

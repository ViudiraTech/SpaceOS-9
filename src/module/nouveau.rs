/*
 *
 *       src/module/nouveau.rs
 *       C ABI bridge letting loadable GPU modules register a nouveau backend
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use crate::{
    drm::{
        self,
        nouveau::{self, NouveauBackend, NouveauInfo, abi},
        syncobj::FenceSource,
    },
    vfs::VfsError,
};
use alloc::{boxed::Box, string::String, sync::Arc};
use core::ffi::{c_char, c_int, c_void};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CSpkNouveauZcullInfo {
    pub width_align_pixels: u32,
    pub height_align_pixels: u32,
    pub pixel_squares_by_aliquots: u32,
    pub aliquot_total: u32,
    pub zcull_region_byte_multiplier: u32,
    pub zcull_region_header_size: u32,
    pub zcull_subregion_header_size: u32,
    pub subregion_count: u32,
    pub subregion_width_align_pixels: u32,
    pub subregion_height_align_pixels: u32,
    pub ctxsw_size: u32,
    pub ctxsw_align: u32,
}

#[repr(C)]
pub struct CSpkNouveauInfo {
    pub name: *const c_char,
    pub pci_address: *const c_char,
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
    pub has_vma_tilemode: c_int,
    pub zcull: CSpkNouveauZcullInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CSpkNouveauExecPush {
    pub va: u64,
    pub va_len: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CSpkNouveauOps {
    pub vram_used: Option<unsafe extern "C" fn(priv_data: *mut c_void) -> u64>,
    pub ptimer_ns: Option<unsafe extern "C" fn(priv_data: *mut c_void) -> u64>,
    pub vram_alloc: Option<
        unsafe extern "C" fn(
            priv_data: *mut c_void,
            size: u64,
            align: u64,
            offset_out: *mut u64,
            bar1_phys_out: *mut u64,
            has_bar1_out: *mut c_int,
        ) -> c_int,
    >,
    pub vram_free: Option<unsafe extern "C" fn(priv_data: *mut c_void, offset: u64)>,
    pub vm_create: Option<
        unsafe extern "C" fn(
            priv_data: *mut c_void,
            kernel_addr: u64,
            kernel_size: u64,
            hw_vas_out: *mut u64,
        ) -> c_int,
    >,
    pub vm_destroy: Option<unsafe extern "C" fn(priv_data: *mut c_void, hw_vas: u64)>,
    pub vm_map: Option<
        unsafe extern "C" fn(
            priv_data: *mut c_void,
            hw_vas: u64,
            va: u64,
            phys: u64,
            size: u64,
            is_vram: c_int,
            tile_flags: u32,
        ) -> c_int,
    >,
    pub vm_map_sparse: Option<
        unsafe extern "C" fn(priv_data: *mut c_void, hw_vas: u64, va: u64, size: u64) -> c_int,
    >,
    pub vm_unmap: Option<
        unsafe extern "C" fn(priv_data: *mut c_void, hw_vas: u64, va: u64, size: u64) -> c_int,
    >,
    pub vm_tlb_flush: Option<unsafe extern "C" fn(priv_data: *mut c_void, hw_vas: u64) -> c_int>,
    pub channel_alloc: Option<
        unsafe extern "C" fn(
            priv_data: *mut c_void,
            hw_vas: u64,
            engine: u32,
            hw_chan_out: *mut u64,
        ) -> c_int,
    >,
    pub channel_free: Option<unsafe extern "C" fn(priv_data: *mut c_void, hw_chan: u64)>,
    pub channel_exec: Option<
        unsafe extern "C" fn(
            priv_data: *mut c_void,
            hw_chan: u64,
            pushes: *const CSpkNouveauExecPush,
            count: u32,
            fence_id_out: *mut u64,
        ) -> c_int,
    >,
    pub fence_status:
        Option<unsafe extern "C" fn(priv_data: *mut c_void, hw_chan: u64, fence_id: u64) -> c_int>,
    pub fence_wait:
        Option<unsafe extern "C" fn(priv_data: *mut c_void, hw_chan: u64, fence_id: u64) -> c_int>,
    pub kick: Option<unsafe extern "C" fn(priv_data: *mut c_void)>,
}

fn c_errno(rc: c_int) -> VfsError {
    match -rc {
        12 => VfsError::NoMemory,
        14 => VfsError::Fault,
        16 => VfsError::Busy,
        19 => VfsError::NoDevice,
        22 => VfsError::InvalidArgument,
        38 => VfsError::NotSupported,
        110 => VfsError::TimedOut,
        _ => VfsError::IoError,
    }
}

unsafe fn read_cstr(ptr: *const c_char, fallback: &str) -> String {
    if ptr.is_null() {
        return String::from(fallback);
    }
    let mut len = 0usize;
    while len < 128 && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
    String::from(core::str::from_utf8(bytes).unwrap_or(fallback))
}

struct ModuleNouveauBackend {
    info: NouveauInfo,
    ops: CSpkNouveauOps,
    priv_data: usize,
}

// SAFETY: the registering GPU module guarantees `ops` and `priv_data` remain
// thread-safe and valid until `spk_nouveau_unregister` returns.
unsafe impl Send for ModuleNouveauBackend {}
unsafe impl Sync for ModuleNouveauBackend {}

struct ModuleFence {
    backend: Arc<ModuleNouveauBackend>,
    hw_chan: u64,
    fence_id: u64,
}

impl FenceSource for ModuleFence {
    fn status(&self) -> i32 {
        let Some(f) = self.backend.ops.fence_status else {
            return 1;
        };
        unsafe {
            f(
                self.backend.priv_data as *mut c_void,
                self.hw_chan,
                self.fence_id,
            )
        }
    }

    fn wait(&self) -> Result<(), VfsError> {
        let Some(f) = self.backend.ops.fence_wait else {
            return Ok(());
        };
        let rc = unsafe {
            f(
                self.backend.priv_data as *mut c_void,
                self.hw_chan,
                self.fence_id,
            )
        };
        if rc == 0 { Ok(()) } else { Err(c_errno(rc)) }
    }
}

impl NouveauBackend for ModuleNouveauBackend {
    fn info(&self) -> &NouveauInfo {
        &self.info
    }

    fn vram_used(&self) -> u64 {
        match self.ops.vram_used {
            Some(f) => unsafe { f(self.priv_data as *mut c_void) },
            None => 0,
        }
    }

    fn ptimer_ns(&self) -> u64 {
        match self.ops.ptimer_ns {
            Some(f) => unsafe { f(self.priv_data as *mut c_void) },
            None => crate::time::uptime_micros().saturating_mul(1000),
        }
    }

    fn vram_alloc(&self, size: u64, align: u64) -> Result<(u64, Option<u64>), VfsError> {
        let f = self.ops.vram_alloc.ok_or(VfsError::NotSupported)?;
        let (mut off, mut bar1, mut has_bar1) = (0u64, 0u64, 0 as c_int);
        let rc = unsafe {
            f(
                self.priv_data as *mut c_void,
                size,
                align,
                &mut off,
                &mut bar1,
                &mut has_bar1,
            )
        };
        if rc != 0 {
            return Err(c_errno(rc));
        }
        Ok((off, (has_bar1 != 0).then_some(bar1)))
    }

    fn vram_free(&self, offset: u64) {
        if let Some(f) = self.ops.vram_free {
            unsafe { f(self.priv_data as *mut c_void, offset) };
        }
    }

    fn vm_create(&self, kernel_addr: u64, kernel_size: u64) -> Result<u64, VfsError> {
        let f = self.ops.vm_create.ok_or(VfsError::NotSupported)?;
        let mut vas = 0u64;
        let rc = unsafe {
            f(
                self.priv_data as *mut c_void,
                kernel_addr,
                kernel_size,
                &mut vas,
            )
        };
        if rc == 0 { Ok(vas) } else { Err(c_errno(rc)) }
    }

    fn vm_destroy(&self, hw_vas: u64) {
        if let Some(f) = self.ops.vm_destroy {
            unsafe { f(self.priv_data as *mut c_void, hw_vas) };
        }
    }

    fn vm_map(
        &self,
        hw_vas: u64,
        va: u64,
        phys: u64,
        size: u64,
        is_vram: bool,
        tile_flags: u32,
    ) -> Result<(), VfsError> {
        let f = self.ops.vm_map.ok_or(VfsError::NotSupported)?;
        let rc = unsafe {
            f(
                self.priv_data as *mut c_void,
                hw_vas,
                va,
                phys,
                size,
                c_int::from(is_vram),
                tile_flags,
            )
        };
        if rc == 0 { Ok(()) } else { Err(c_errno(rc)) }
    }

    fn vm_map_sparse(&self, hw_vas: u64, va: u64, size: u64) -> Result<(), VfsError> {
        let f = self.ops.vm_map_sparse.ok_or(VfsError::NotSupported)?;
        let rc = unsafe { f(self.priv_data as *mut c_void, hw_vas, va, size) };
        if rc == 0 { Ok(()) } else { Err(c_errno(rc)) }
    }

    fn vm_unmap(&self, hw_vas: u64, va: u64, size: u64) -> Result<(), VfsError> {
        let f = self.ops.vm_unmap.ok_or(VfsError::NotSupported)?;
        let rc = unsafe { f(self.priv_data as *mut c_void, hw_vas, va, size) };
        if rc == 0 { Ok(()) } else { Err(c_errno(rc)) }
    }

    fn vm_tlb_flush(&self, hw_vas: u64) -> Result<(), VfsError> {
        let f = self.ops.vm_tlb_flush.ok_or(VfsError::NotSupported)?;
        let rc = unsafe { f(self.priv_data as *mut c_void, hw_vas) };
        if rc == 0 { Ok(()) } else { Err(c_errno(rc)) }
    }

    fn channel_alloc(&self, hw_vas: u64, engine: u32) -> Result<u64, VfsError> {
        let f = self.ops.channel_alloc.ok_or(VfsError::NotSupported)?;
        let mut ch = 0u64;
        let rc = unsafe { f(self.priv_data as *mut c_void, hw_vas, engine, &mut ch) };
        if rc == 0 { Ok(ch) } else { Err(c_errno(rc)) }
    }

    fn channel_free(&self, hw_chan: u64) {
        if let Some(f) = self.ops.channel_free {
            unsafe { f(self.priv_data as *mut c_void, hw_chan) };
        }
    }

    fn channel_exec(
        &self,
        hw_chan: u64,
        pushes: &[abi::ExecPush],
    ) -> Result<Arc<dyn FenceSource>, VfsError> {
        let f = self.ops.channel_exec.ok_or(VfsError::NotSupported)?;
        let c_pushes: alloc::vec::Vec<CSpkNouveauExecPush> = pushes
            .iter()
            .map(|p| CSpkNouveauExecPush {
                va: p.va,
                va_len: p.va_len,
                flags: p.flags,
            })
            .collect();
        let mut fence_id = 0u64;
        let rc = unsafe {
            f(
                self.priv_data as *mut c_void,
                hw_chan,
                c_pushes.as_ptr(),
                c_pushes.len() as u32,
                &mut fence_id,
            )
        };
        if rc != 0 {
            return Err(c_errno(rc));
        }
        // Return a fresh handle backed by the same C callbacks.
        Ok(Arc::new(ModuleFence {
            backend: Arc::new(ModuleNouveauBackend {
                info: self.info.clone(),
                ops: self.ops,
                priv_data: self.priv_data,
            }),
            hw_chan,
            fence_id,
        }))
    }

    fn kick(&self) {
        if let Some(f) = self.ops.kick {
            unsafe { f(self.priv_data as *mut c_void) };
        }
    }
}

/// # Safety
/// `info`, `ops`, and `priv_data` must be valid for the lifetime of the registration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spk_nouveau_register(
    info: *const CSpkNouveauInfo,
    ops: *const CSpkNouveauOps,
    priv_data: *mut c_void,
    width: u32,
    height: u32,
) -> *mut c_void {
    if info.is_null() || ops.is_null() {
        return core::ptr::null_mut();
    }
    let raw = unsafe { &*info };
    let z = raw.zcull;
    let info = NouveauInfo {
        name: unsafe { read_cstr(raw.name, "NVIDIA GPU") },
        pci_address: unsafe { read_cstr(raw.pci_address, "0000:00:00.0") },
        pci_vendor: raw.pci_vendor,
        pci_device: raw.pci_device,
        chipset_id: raw.chipset_id,
        fb_size: raw.fb_size,
        vram_bar_size: raw.vram_bar_size,
        agp_size: raw.agp_size,
        graph_units: raw.graph_units,
        exec_push_max: raw.exec_push_max.max(1),
        va_bits: raw.va_bits.clamp(40, 57),
        class_3d: raw.class_3d,
        class_compute: raw.class_compute,
        class_copy: raw.class_copy,
        has_vma_tilemode: raw.has_vma_tilemode != 0,
        zcull: abi::GetZcullInfo {
            width_align_pixels: z.width_align_pixels,
            height_align_pixels: z.height_align_pixels,
            pixel_squares_by_aliquots: z.pixel_squares_by_aliquots,
            aliquot_total: z.aliquot_total,
            zcull_region_byte_multiplier: z.zcull_region_byte_multiplier,
            zcull_region_header_size: z.zcull_region_header_size,
            zcull_subregion_header_size: z.zcull_subregion_header_size,
            subregion_count: z.subregion_count,
            subregion_width_align_pixels: z.subregion_width_align_pixels,
            subregion_height_align_pixels: z.subregion_height_align_pixels,
            ctxsw_size: z.ctxsw_size,
            ctxsw_align: z.ctxsw_align,
        },
    };
    let backend = Arc::new(ModuleNouveauBackend {
        info,
        ops: unsafe { *ops },
        priv_data: priv_data as usize,
    });
    match nouveau::register(backend, width, height) {
        Ok(device) => Box::into_raw(Box::new(device)) as *mut c_void,
        Err(_) => core::ptr::null_mut(),
    }
}

/// # Safety
/// `handle` must have been returned by [`spk_nouveau_register`] and not yet unregistered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spk_nouveau_unregister(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    let device = unsafe { Box::from_raw(handle as *mut Arc<drm::Device>) };
    drm::unregister(&device);
}

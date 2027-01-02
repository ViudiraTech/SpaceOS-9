/*
 *
 *       src/block/virtio_blk.rs
 *       Modern VirtIO 1.0 PCI block device driver with split virtqueue and IRQ completion
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Modern VirtIO 1.0 PCI block driver (`virtio-blk`).
//!
//! Discovers modern (`0x1af4:0x1042`) and transitional (`0x1af4:0x1001`) VirtIO
//! PCI block devices via PCI capabilities (`COMMON_CFG`, `NOTIFY_CFG`, `ISR_CFG`,
//! `DEVICE_CFG`), negotiates `VIRTIO_F_VERSION_1` and block feature bits, and
//! executes 3-descriptor split-virtqueue transfers backed by a 64 KiB DMA bounce
//! buffer with MSI-X / PCI INTx wakeups and early-boot polling fallback.

use super::{BlockDevice, BlockDeviceInfo, BlockDeviceKind, BlockError, Geometry};
use crate::{
    kinfo, kwarn,
    mm::{pmm, vmm},
    pci::{self, Bar, DeviceInfo},
    sched::{WaitQueueHead, WaitResult},
    sync::{Mutex, SpinLock},
};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering, fence};

const VIRTIO_VENDOR_ID: u16 = 0x1af4;
const VIRTIO_BLK_DEV_TRANSITIONAL: u16 = 0x1001;
const VIRTIO_BLK_DEV_MODERN: u16 = 0x1042;

// VirtIO PCI capability types (PCI cap ID 0x09)
const PCI_CAP_ID_VENDOR: u8 = 0x09;
#[cfg(target_arch = "x86_64")]
const PCI_CAP_ID_MSIX: u8 = 0x11;
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

// VirtIO status register bits
const VIRTIO_STATUS_ACKNOWLEDGE: u8 = 1;
const VIRTIO_STATUS_DRIVER: u8 = 2;
const VIRTIO_STATUS_DRIVER_OK: u8 = 4;
const VIRTIO_STATUS_FEATURES_OK: u8 = 8;

// VirtIO feature bits
const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;

// VirtIO block request types & status codes
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

// Split virtqueue descriptor flags
const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

const MAX_QUEUE_SIZE: usize = 128;
const BOUNCE_PAGES: usize = 16; // 64 KiB DMA bounce buffer
const BOUNCE_BYTES: usize = BOUNCE_PAGES * 4096;
const STATUS_OFFSET: usize = 64; // Separate cache line inside request DMA page
const COMMAND_TIMEOUT_MICROS: u64 = 30_000_000;
const FAST_SPIN_ITERS: u32 = 64;
const IRQ_WAIT_SLICE_MICROS: u64 = 50_000;

/// 16-byte VirtIO block request header (VirtIO 1.0 §5.2.6).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtioBlkReqHeader {
    type_: u32,
    reserved: u32,
    sector: u64,
}

const _: () = assert!(core::mem::size_of::<VirtioBlkReqHeader>() == 16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IrqKind {
    Msix,
    Intx,
    Poll,
}

impl IrqKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Msix => "msix",
            Self::Intx => "intx",
            Self::Poll => "poll",
        }
    }
}

struct IrqState {
    isr: u64,
    irq_line: u32,
    kind: IrqKind,
    wait: WaitQueueHead,
    irq_count: AtomicU32,
}

static IRQ_DEVICES: SpinLock<Vec<Arc<IrqState>>> = SpinLock::new(Vec::new());
static DEVICE_COUNT: AtomicUsize = AtomicUsize::new(0);

fn virtio_blk_irq(irq: u32) {
    let devices = IRQ_DEVICES.lock();
    for dev in devices.iter() {
        if dev.irq_line != irq {
            continue;
        }
        let mine = match dev.kind {
            IrqKind::Msix => true,
            IrqKind::Intx => rd8(dev.isr) != 0,
            IrqKind::Poll => false,
        };
        if mine {
            dev.irq_count.fetch_add(1, Ordering::Release);
            dev.wait.wake_all();
        }
    }
}

#[inline]
fn rd8(addr: u64) -> u8 {
    // SAFETY: mapped device MMIO or DMA ring address.
    unsafe { (addr as *const u8).read_volatile() }
}

#[inline]
fn rd16(addr: u64) -> u16 {
    // SAFETY: mapped device MMIO or DMA ring address.
    u16::from_le(unsafe { (addr as *const u16).read_volatile() })
}

#[inline]
fn rd32(addr: u64) -> u32 {
    // SAFETY: mapped device MMIO or DMA ring address.
    u32::from_le(unsafe { (addr as *const u32).read_volatile() })
}

#[inline]
fn wr8(addr: u64, val: u8) {
    // SAFETY: mapped device MMIO or DMA ring address.
    unsafe { (addr as *mut u8).write_volatile(val) }
}

#[inline]
fn wr16(addr: u64, val: u16) {
    // SAFETY: mapped device MMIO or DMA ring address.
    unsafe { (addr as *mut u16).write_volatile(val.to_le()) }
}

#[inline]
fn wr32(addr: u64, val: u32) {
    // SAFETY: mapped device MMIO or DMA ring address.
    unsafe { (addr as *mut u32).write_volatile(val.to_le()) }
}

#[inline]
fn wr64(addr: u64, val: u64) {
    wr32(addr, val as u32);
    wr32(addr + 4, (val >> 32) as u32);
}

struct DmaBuf {
    phys: u64,
    virt: u64,
    pages: usize,
}

impl DmaBuf {
    fn alloc_zeroed(pages: usize) -> Option<Self> {
        let phys = pmm::alloc(pages)?;
        let virt = pmm::phys_to_virt(phys) as u64;
        // SAFETY: freshly allocated, exclusively owned contiguous DMA pages.
        unsafe {
            core::ptr::write_bytes(virt as *mut u8, 0, pages * 4096);
        }
        Some(Self { phys, virt, pages })
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        let _ = pmm::free(self.phys, self.pages);
    }
}

struct VirtioBlkQueue {
    ring: DmaBuf,
    req: DmaBuf,
    bounce: DmaBuf,
    size: usize,
    avail_idx: u16,
    last_used: u16,
    notify_addr: u64,
    irq: Arc<IrqState>,
}

// SAFETY: `VirtioBlkQueue` is accessed exclusively through `Mutex<VirtioBlkQueue>`.
unsafe impl Send for VirtioBlkQueue {}

impl VirtioBlkQueue {
    fn submit_sync(
        &mut self,
        req_type: u32,
        sector: u64,
        data_len: usize,
    ) -> Result<(), BlockError> {
        let header = VirtioBlkReqHeader {
            type_: req_type.to_le(),
            reserved: 0,
            sector: sector.to_le(),
        };
        let header_ptr = self.req.virt as *mut VirtioBlkReqHeader;
        let status_ptr = (self.req.virt as usize + STATUS_OFFSET) as *mut u8;
        // SAFETY: `self.req` is 1 full page; header is at +0 (16 B), status at +64 (1 B).
        unsafe {
            header_ptr.write_volatile(header);
            status_ptr.write_volatile(0xFF);
        }

        let desc_base = self.ring.virt;
        let avail_base = self.ring.virt + 4096;
        let used_base = self.ring.virt + 8192;

        // Descriptor 0: request header (device-readable)
        wr64(desc_base, self.req.phys);
        wr32(desc_base + 8, 16);
        wr16(desc_base + 12, VRING_DESC_F_NEXT);
        wr16(desc_base + 14, 1);

        if req_type == VIRTIO_BLK_T_FLUSH {
            // 2-descriptor chain (header -> status) for FLUSH
            wr64(desc_base + 16, self.req.phys + STATUS_OFFSET as u64);
            wr32(desc_base + 24, 1);
            wr16(desc_base + 28, VRING_DESC_F_WRITE);
            wr16(desc_base + 30, 0);
        } else {
            // 3-descriptor chain (header -> data -> status) for IN / OUT
            let data_flags = VRING_DESC_F_NEXT
                | if req_type == VIRTIO_BLK_T_IN {
                    VRING_DESC_F_WRITE
                } else {
                    0
                };
            wr64(desc_base + 16, self.bounce.phys);
            wr32(desc_base + 24, data_len as u32);
            wr16(desc_base + 28, data_flags);
            wr16(desc_base + 30, 2);

            wr64(desc_base + 32, self.req.phys + STATUS_OFFSET as u64);
            wr32(desc_base + 40, 1);
            wr16(desc_base + 44, VRING_DESC_F_WRITE);
            wr16(desc_base + 46, 0);
        }

        let ring_slot = (self.avail_idx as usize) % self.size;
        wr16(avail_base + 4 + (ring_slot as u64) * 2, 0);
        fence(Ordering::Release);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        wr16(avail_base + 2, self.avail_idx);
        fence(Ordering::SeqCst);
        wr16(self.notify_addr, 0);

        let used_idx_addr = used_base + 2;
        let expected_old = self.last_used;
        let mut completed = false;

        for _ in 0..FAST_SPIN_ITERS {
            if rd16(used_idx_addr) != expected_old {
                completed = true;
                break;
            }
            core::hint::spin_loop();
        }

        if !completed {
            let started = crate::time::uptime_micros();
            let deadline = started.saturating_add(COMMAND_TIMEOUT_MICROS);
            let irq_armed = self.irq.kind != IrqKind::Poll;
            let mut spins = 0u32;

            loop {
                if rd16(used_idx_addr) != expected_old {
                    completed = true;
                    break;
                }
                let now = crate::time::uptime_micros();
                if now >= deadline {
                    break;
                }
                if irq_armed && crate::sched::current().is_some() && crate::arch::irqs_enabled() {
                    let slice_deadline = deadline.min(now.saturating_add(IRQ_WAIT_SLICE_MICROS));
                    let res = self
                        .irq
                        .wait
                        .wait_io(|| rd16(used_idx_addr) != expected_old, Some(slice_deadline));
                    if res == WaitResult::Ready {
                        completed = true;
                        break;
                    }
                } else {
                    spins = spins.saturating_add(1);
                    if spins > 2000
                        && crate::sched::current().is_some()
                        && crate::arch::irqs_enabled()
                    {
                        crate::sched::yield_now();
                    } else {
                        core::hint::spin_loop();
                    }
                }
            }
        }

        if !completed {
            return Err(BlockError::Timeout);
        }

        fence(Ordering::Acquire);
        self.last_used = self.last_used.wrapping_add(1);

        // SAFETY: status byte was written by the device before advancing `used.idx`.
        let status = unsafe { status_ptr.read_volatile() };
        match status {
            VIRTIO_BLK_S_OK => Ok(()),
            VIRTIO_BLK_S_UNSUPP => Err(BlockError::Unsupported),
            VIRTIO_BLK_S_IOERR | _ => Err(BlockError::IoError),
        }
    }
}

pub struct VirtioBlkDevice {
    info: BlockDeviceInfo,
    sectors_per_block: u64,
    max_chunk_blocks: usize,
    supports_flush: bool,
    queue: Mutex<VirtioBlkQueue>,
}

impl VirtioBlkDevice {
    /// Move whole frames through the bounce buffer, as many per request as fit.
    fn transfer_frames(&self, lba: u64, frames: &[u64], kind: u32) -> Result<(), BlockError> {
        let blocks = 4096 / self.info.block_size;
        let end = lba
            .checked_add((frames.len() * blocks) as u64)
            .ok_or(BlockError::OutOfRange)?;
        if end > self.info.total_blocks {
            return Err(BlockError::OutOfRange);
        }
        let batch = self.max_chunk_blocks / blocks;
        if batch == 0 {
            // The device takes less than a frame per request.
            for (index, &frame) in frames.iter().enumerate() {
                let lba = lba + (index * blocks) as u64;
                // SAFETY: the caller lends the frame.
                let page = unsafe { crate::mm::page_cache::frame_slice(frame) };
                if kind == VIRTIO_BLK_T_IN {
                    self.read_blocks(lba, blocks, page)?;
                } else {
                    self.write_blocks(lba, blocks, page)?;
                }
            }
            return Ok(());
        }
        let mut queue = self.queue.lock();
        for (index, frames) in frames.chunks(batch).enumerate() {
            let sector = (lba + (index * batch * blocks) as u64) * self.sectors_per_block;
            let copy = |queue: &VirtioBlkQueue| {
                for (page, &frame) in frames.iter().enumerate() {
                    let bounce = (queue.bounce.virt as usize + page * 4096) as *mut u8;
                    let frame = pmm::phys_to_virt(frame) as *mut u8;
                    // SAFETY: at most `BOUNCE_PAGES` pages of the locked bounce
                    // buffer; the caller lends the frames.
                    unsafe {
                        if kind == VIRTIO_BLK_T_IN {
                            core::ptr::copy_nonoverlapping(bounce, frame, 4096);
                        } else {
                            core::ptr::copy_nonoverlapping(frame, bounce, 4096);
                        }
                    }
                }
            };
            if kind == VIRTIO_BLK_T_OUT {
                copy(&queue);
            }
            queue.submit_sync(kind, sector, frames.len() * 4096)?;
            if kind == VIRTIO_BLK_T_IN {
                copy(&queue);
            }
        }
        Ok(())
    }
}

impl BlockDevice for VirtioBlkDevice {
    fn info(&self) -> BlockDeviceInfo {
        self.info.clone()
    }

    fn geometry(&self) -> Geometry {
        self.info.geometry()
    }

    fn read_blocks(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        let block_size = self.info.block_size;
        let needed = count
            .checked_mul(block_size)
            .ok_or(BlockError::InvalidBuffer)?;
        if buf.len() < needed {
            return Err(BlockError::InvalidBuffer);
        }
        let end = lba
            .checked_add(count as u64)
            .ok_or(BlockError::OutOfRange)?;
        if end > self.info.total_blocks {
            return Err(BlockError::OutOfRange);
        }
        if count == 0 {
            return Ok(());
        }

        let mut q = self.queue.lock();
        let mut done = 0usize;
        while done < count {
            let batch = (count - done).min(self.max_chunk_blocks);
            let bytes = batch * block_size;
            let sector = (lba + done as u64)
                .checked_mul(self.sectors_per_block)
                .ok_or(BlockError::OutOfRange)?;

            q.submit_sync(VIRTIO_BLK_T_IN, sector, bytes)?;

            let off = done * block_size;
            // SAFETY: `q.bounce` covers `BOUNCE_BYTES >= bytes` and is locked exclusively.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    q.bounce.virt as *const u8,
                    buf[off..off + bytes].as_mut_ptr(),
                    bytes,
                );
            }
            done += batch;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        if self.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        let block_size = self.info.block_size;
        let needed = count
            .checked_mul(block_size)
            .ok_or(BlockError::InvalidBuffer)?;
        if buf.len() < needed {
            return Err(BlockError::InvalidBuffer);
        }
        let end = lba
            .checked_add(count as u64)
            .ok_or(BlockError::OutOfRange)?;
        if end > self.info.total_blocks {
            return Err(BlockError::OutOfRange);
        }
        if count == 0 {
            return Ok(());
        }

        let mut q = self.queue.lock();
        let mut done = 0usize;
        while done < count {
            let batch = (count - done).min(self.max_chunk_blocks);
            let bytes = batch * block_size;
            let sector = (lba + done as u64)
                .checked_mul(self.sectors_per_block)
                .ok_or(BlockError::OutOfRange)?;
            let off = done * block_size;

            // SAFETY: `q.bounce` covers `BOUNCE_BYTES >= bytes` and is locked exclusively.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buf[off..off + bytes].as_ptr(),
                    q.bounce.virt as *mut u8,
                    bytes,
                );
            }

            q.submit_sync(VIRTIO_BLK_T_OUT, sector, bytes)?;
            done += batch;
        }
        Ok(())
    }

    fn read_frames(&self, lba: u64, frames: &[u64]) -> Result<(), BlockError> {
        self.transfer_frames(lba, frames, VIRTIO_BLK_T_IN)
    }

    fn write_frames(&self, lba: u64, frames: &[u64]) -> Result<(), BlockError> {
        if self.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        self.transfer_frames(lba, frames, VIRTIO_BLK_T_OUT)
    }

    fn flush(&self) -> Result<(), BlockError> {
        if !self.supports_flush {
            return Ok(());
        }
        let mut q = self.queue.lock();
        q.submit_sync(VIRTIO_BLK_T_FLUSH, 0, 0)
    }
}

fn bar_span(
    cfg: &mut pci::ConfigSpace<'_>,
    device: &DeviceInfo,
    index: usize,
) -> Option<(u64, u64)> {
    let (base, is_64) = match device.bars.get(index).copied().flatten() {
        Some(Bar::Memory32 { base, .. }) if base != 0 => (u64::from(base), false),
        Some(Bar::Memory64 { base, .. }) if base != 0 => (base, true),
        _ => return None,
    };
    let offset = 0x10 + (index as u16) * 4;
    let orig_low = cfg.read_u32(offset).ok()?;
    let cmd = cfg.read_u16(0x04).ok()?;
    cfg.write_u16(0x04, cmd & !0x2).ok()?;
    cfg.write_u32(offset, 0xFFFF_FFFF).ok()?;
    let mask_low = cfg.read_u32(offset).ok()?;
    cfg.write_u32(offset, orig_low).ok()?;
    let size = if is_64 {
        let orig_high = cfg.read_u32(offset + 4).ok()?;
        cfg.write_u32(offset + 4, 0xFFFF_FFFF).ok()?;
        let mask_high = cfg.read_u32(offset + 4).ok()?;
        cfg.write_u32(offset + 4, orig_high).ok()?;
        let full_mask = (u64::from(mask_high) << 32) | (u64::from(mask_low) & !0xFu64);
        (!full_mask).wrapping_add(1)
    } else {
        let full_mask = u64::from(mask_low) & !0xFu64;
        (!full_mask & 0xFFFF_FFFF).wrapping_add(1)
    };
    cfg.write_u16(0x04, cmd).ok()?;
    if size == 0 {
        return None;
    }
    Some((base, size))
}

struct VirtioWindows {
    common: u64,
    notify: u64,
    notify_mult: u32,
    isr: u64,
    config: u64,
    config_size: u64,
}

fn map_windows(device: &DeviceInfo, caps: &[pci::Capability]) -> Option<VirtioWindows> {
    let mut common = 0u64;
    let mut notify = 0u64;
    let mut notify_mult = 0u32;
    let mut isr = 0u64;
    let mut config = 0u64;
    let mut config_size = 0u64;

    for cap in caps {
        if cap.id != PCI_CAP_ID_VENDOR {
            continue;
        }
        let mut cfg = pci::config_for(device.address).ok()?;
        let o = u16::from(cap.offset);
        let length = cfg.read_u8(o + 2).ok()?;
        if length < 16 || usize::from(o) + usize::from(length) > 256 {
            continue;
        }
        let kind = cfg.read_u8(o + 3).ok()?;
        if !matches!(
            kind,
            VIRTIO_PCI_CAP_COMMON_CFG
                | VIRTIO_PCI_CAP_NOTIFY_CFG
                | VIRTIO_PCI_CAP_ISR_CFG
                | VIRTIO_PCI_CAP_DEVICE_CFG
        ) {
            continue;
        }
        let bar_idx = cfg.read_u8(o + 4).ok()? as usize;
        let (bar_base, bar_size) = bar_span(&mut cfg, device, bar_idx)?;
        let offset = u64::from(cfg.read_u32(o + 8).ok()?);
        let size = u64::from(cfg.read_u32(o + 12).ok()?);
        if size == 0
            || size > 1024 * 1024
            || offset.checked_add(size).is_none_or(|end| end > bar_size)
        {
            continue;
        }
        let phys = bar_base.checked_add(offset)?;
        let mapped = vmm::map_device_range(phys, size as usize).ok()?;
        match kind {
            VIRTIO_PCI_CAP_COMMON_CFG if size >= 56 => common = mapped,
            VIRTIO_PCI_CAP_NOTIFY_CFG if length >= 20 => {
                notify = mapped;
                notify_mult = cfg.read_u32(o + 16).ok()?;
            }
            VIRTIO_PCI_CAP_ISR_CFG => isr = mapped,
            VIRTIO_PCI_CAP_DEVICE_CFG if size >= 8 => {
                config = mapped;
                config_size = size;
            }
            _ => {}
        }
    }

    if common == 0 || notify == 0 || isr == 0 || config == 0 {
        return None;
    }
    Some(VirtioWindows {
        common,
        notify,
        notify_mult,
        isr,
        config,
        config_size,
    })
}

fn configure_irq(device: &DeviceInfo, caps: &[pci::Capability], isr: u64) -> Arc<IrqState> {
    #[cfg(target_arch = "x86_64")]
    {
        if let Some(cap) = caps.iter().find(|c| c.id == PCI_CAP_ID_MSIX) {
            let cap_off = u16::from(cap.offset);
            let setup = (|| -> Option<u32> {
                let mut cfg = pci::config_for(device.address).ok()?;
                let control = cfg.read_u16(cap_off + 2).ok()?;
                let table_reg = cfg.read_u32(cap_off + 4).ok()?;
                let (bar_base, bar_size) = bar_span(&mut cfg, device, (table_reg & 7) as usize)?;
                let table_offset = u64::from(table_reg & !7);
                if table_offset
                    .checked_add(16)
                    .is_none_or(|end| end > bar_size)
                {
                    return None;
                }
                let table_phys = bar_base.checked_add(table_offset)?;
                let table = vmm::map_device_range(table_phys, 16).ok()?;
                let msg = crate::arch::apic::request_msi(virtio_blk_irq).ok()?;
                if let Ok(cmd) = cfg.read_u16(0x04) {
                    let _ = cfg.write_u16(0x04, cmd | 0x0406);
                }
                cfg.write_u16(cap_off + 2, control | 0xC000).ok()?;
                wr32(table + 12, 1);
                wr64(table, msg.address);
                wr32(table + 8, msg.data);
                fence(Ordering::SeqCst);
                wr32(table + 12, 0);
                cfg.write_u16(cap_off + 2, (control | 0x8000) & !0x4000)
                    .ok()?;
                crate::device::pci_irq(device.address, Some(u32::from(msg.vector)));
                Some(u32::from(msg.vector))
            })();
            if let Some(vector) = setup {
                let state = Arc::new(IrqState {
                    isr,
                    irq_line: vector,
                    kind: IrqKind::Msix,
                    wait: WaitQueueHead::new(),
                    irq_count: AtomicU32::new(0),
                });
                IRQ_DEVICES.lock().push(state.clone());
                return state;
            }
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = caps;
        if let Ok(resolved) = pci::resolve_irq(device) {
            let token = 0x7662_6C6B_0000_0000usize
                | (usize::from(device.address.bus()) << 16)
                | (usize::from(device.address.device()) << 8)
                | usize::from(device.address.function());
            let state = Arc::new(IrqState {
                isr,
                irq_line: resolved.irq,
                kind: IrqKind::Intx,
                wait: WaitQueueHead::new(),
                irq_count: AtomicU32::new(0),
            });
            IRQ_DEVICES.lock().push(state.clone());

            #[cfg(target_arch = "aarch64")]
            let ok = crate::arch::gic::request_shared(
                resolved.irq,
                virtio_blk_irq,
                token,
                resolved.edge,
            )
            .and_then(|()| crate::arch::gic::set_mask(resolved.irq, false))
            .is_ok();

            #[cfg(target_arch = "riscv64")]
            let ok = crate::arch::plic::request_shared(resolved.irq, virtio_blk_irq, token)
                .and_then(|()| crate::arch::plic::set_mask(resolved.irq, false))
                .is_ok();

            if ok {
                return state;
            }
            IRQ_DEVICES.lock().retain(|e| !Arc::ptr_eq(e, &state));
        }
    }

    Arc::new(IrqState {
        isr,
        irq_line: 0,
        kind: IrqKind::Poll,
        wait: WaitQueueHead::new(),
        irq_count: AtomicU32::new(0),
    })
}

fn read_device_config(windows: &VirtioWindows, features: u64) -> (u64, u32, u32) {
    loop {
        let gen0 = rd8(windows.common + 21);
        let cap_lo = rd32(windows.config);
        let cap_hi = rd32(windows.config + 4);
        let capacity_sectors = u64::from(cap_lo) | (u64::from(cap_hi) << 32);
        let size_max = if (features & VIRTIO_BLK_F_SIZE_MAX) != 0 && windows.config_size >= 12 {
            rd32(windows.config + 8)
        } else {
            0
        };
        let blk_size = if (features & VIRTIO_BLK_F_BLK_SIZE) != 0 && windows.config_size >= 24 {
            rd32(windows.config + 20)
        } else {
            512
        };
        fence(Ordering::Acquire);
        if gen0 == rd8(windows.common + 21) {
            return (capacity_sectors, size_max, blk_size);
        }
    }
}

fn probe_device(device: &DeviceInfo) -> Option<Arc<dyn BlockDevice>> {
    let caps = pci::standard_capabilities(device.address).ok()?;
    let windows = map_windows(device, &caps)?;

    // Enable PCI Memory Space (bit 1), Bus Master (bit 2), and clear INTx disable (bit 10).
    {
        let mut cfg = pci::config_for(device.address).ok()?;
        let cmd = cfg.read_u16(0x04).ok()?;
        cfg.write_u16(0x04, (cmd | 0x0006) & !0x0400).ok()?;
    }

    let common = windows.common;
    // Reset device and wait for acknowledgement.
    wr8(common + 20, 0);
    let reset_deadline = crate::time::uptime_micros().saturating_add(1_000_000);
    while rd8(common + 20) != 0 {
        if crate::time::uptime_micros() > reset_deadline {
            kwarn!("virtio-blk: reset timeout on {}", device.address);
            return None;
        }
        core::hint::spin_loop();
    }

    // ACKNOWLEDGE | DRIVER
    wr8(
        common + 20,
        VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER,
    );

    // Feature negotiation
    wr32(common, 0);
    let feat_lo = rd32(common + 4);
    wr32(common, 1);
    let feat_hi = rd32(common + 4);
    let device_features = u64::from(feat_lo) | (u64::from(feat_hi) << 32);
    if (device_features & VIRTIO_F_VERSION_1) == 0 {
        kwarn!("virtio-blk: {} lacks VIRTIO_F_VERSION_1", device.address);
        return None;
    }

    let wanted = VIRTIO_F_VERSION_1
        | VIRTIO_BLK_F_SIZE_MAX
        | VIRTIO_BLK_F_BLK_SIZE
        | VIRTIO_BLK_F_FLUSH
        | VIRTIO_BLK_F_RO;
    let features = device_features & wanted;

    wr32(common + 8, 0);
    wr32(common + 12, features as u32);
    wr32(common + 8, 1);
    wr32(common + 12, (features >> 32) as u32);

    wr8(
        common + 20,
        VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER | VIRTIO_STATUS_FEATURES_OK,
    );
    if (rd8(common + 20) & VIRTIO_STATUS_FEATURES_OK) == 0 {
        kwarn!("virtio-blk: {} rejected features", device.address);
        return None;
    }

    let (capacity_sectors, size_max, raw_blk_size) = read_device_config(&windows, features);
    if capacity_sectors == 0 {
        kwarn!("virtio-blk: {} reported zero capacity", device.address);
        return None;
    }
    let block_size = if raw_blk_size.is_power_of_two() && (512..=4096).contains(&raw_blk_size) {
        raw_blk_size as usize
    } else {
        512
    };
    let sectors_per_block = (block_size / 512) as u64;
    let total_blocks = capacity_sectors / sectors_per_block;
    if total_blocks == 0 {
        return None;
    }

    let max_chunk_bytes = if size_max >= block_size as u32 {
        BOUNCE_BYTES.min(size_max as usize)
    } else {
        BOUNCE_BYTES
    };
    let max_chunk_blocks = (max_chunk_bytes / block_size).max(1);

    let irq = configure_irq(device, &caps, windows.isr);
    let msix = irq.kind == IrqKind::Msix;
    wr16(common + 16, if msix { 0 } else { 0xFFFF });

    // Configure Virtqueue 0 (requestq)
    wr16(common + 22, 0);
    let queue_max = rd16(common + 24) as usize;
    if queue_max < 4 {
        kwarn!(
            "virtio-blk: {} queue too small ({})",
            device.address,
            queue_max
        );
        return None;
    }
    let queue_size = if queue_max >= MAX_QUEUE_SIZE {
        MAX_QUEUE_SIZE
    } else {
        1usize << queue_max.ilog2()
    };

    let ring = DmaBuf::alloc_zeroed(3)?;
    let req = DmaBuf::alloc_zeroed(1)?;
    let bounce = DmaBuf::alloc_zeroed(BOUNCE_PAGES)?;

    wr16(common + 24, queue_size as u16);
    wr16(common + 26, if msix { 0 } else { 0xFFFF });
    if msix && rd16(common + 26) == 0xFFFF {
        kwarn!("virtio-blk: {} rejected MSI-X queue vector", device.address);
        return None;
    }
    wr64(common + 32, ring.phys);
    wr64(common + 40, ring.phys + 4096);
    wr64(common + 48, ring.phys + 8192);

    let notify_off = u64::from(rd16(common + 30)).checked_mul(u64::from(windows.notify_mult))?;
    let notify_addr = windows.notify.checked_add(notify_off)?;
    wr16(common + 28, 1); // queue_enable

    // Mark device live (DRIVER_OK)
    wr8(
        common + 20,
        VIRTIO_STATUS_ACKNOWLEDGE
            | VIRTIO_STATUS_DRIVER
            | VIRTIO_STATUS_FEATURES_OK
            | VIRTIO_STATUS_DRIVER_OK,
    );

    let name = super::allocate_name("vd")?;
    let read_only = (features & VIRTIO_BLK_F_RO) != 0;
    let supports_flush = (features & VIRTIO_BLK_F_FLUSH) != 0;

    kinfo!(
        "virtio-blk: {} {} {:04x}:{:04x} ({} MiB, {} blocks @ {} B, qsize={}, ro={}, flush={}, irq={})",
        name,
        device.address,
        device.vendor_id,
        device.device_id,
        (total_blocks.saturating_mul(block_size as u64)) / (1024 * 1024),
        total_blocks,
        block_size,
        queue_size,
        read_only,
        supports_flush,
        irq.kind.as_str()
    );

    let dev: Arc<dyn BlockDevice> = Arc::new(VirtioBlkDevice {
        info: BlockDeviceInfo {
            name,
            model: String::from("VirtIO Block Device"),
            serial: format!("virtio-{}", device.address),
            kind: BlockDeviceKind::Virtio,
            block_size,
            total_blocks,
            read_only,
            removable: false,
        },
        sectors_per_block,
        max_chunk_blocks,
        supports_flush,
        queue: Mutex::new(VirtioBlkQueue {
            ring,
            req,
            bounce,
            size: queue_size,
            avail_idx: 0,
            last_used: 0,
            notify_addr,
            irq,
        }),
    });

    Some(dev)
}

/// Discover, initialize, and register all VirtIO PCI block devices (`vda`, `vdb`, ...).
pub fn init() {
    for dev in pci::devices() {
        if dev.vendor_id != VIRTIO_VENDOR_ID {
            continue;
        }
        if dev.device_id != VIRTIO_BLK_DEV_MODERN && dev.device_id != VIRTIO_BLK_DEV_TRANSITIONAL {
            continue;
        }
        if let Some(blk) = probe_device(dev) {
            crate::device::pci_bind(dev.address, "virtio-pci");
            super::register_device(blk);
            DEVICE_COUNT.fetch_add(1, Ordering::Release);
        }
    }
}

/// Number of VirtIO PCI block devices registered by this driver.
pub fn device_count() -> usize {
    DEVICE_COUNT.load(Ordering::Acquire)
}

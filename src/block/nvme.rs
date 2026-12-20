/*
 *
 *       src/block/nvme.rs
 *       PCIe NVMe 1.4 multi-queue controller driver with MSI-X IRQ completion and PRP DMA
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Industrial-grade NVMe (Non-Volatile Memory Express) driver.
//!
//! Implements Admin & Multi-I/O Submission/Completion Queue Pairs (up to 8 per-CPU
//! queues with per-queue locks and DMA pages), MSI-X interrupt-driven completion
//! with automatic early-boot/fallback polling, Phase Tag tracking, Doorbell
//! strides, Identify Controller/Namespace, and PRP1 DMA transfers.

use super::{BlockDevice, BlockDeviceInfo, BlockDeviceKind, BlockError};
#[cfg(target_arch = "x86_64")]
use crate::sync::SpinLock;
use crate::{
    boot, kinfo, kwarn,
    mm::{pmm, vmm},
    pci,
    sched::WaitQueueHead,
    sync::Mutex,
};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering, fence};

// NVMe Controller Register Offsets (BAR0)
const NVME_REG_CAP: usize = 0x00; // 64-bit Controller Capabilities
const NVME_REG_VS: usize = 0x08; // 32-bit Version
const NVME_REG_INTMS: usize = 0x0C; // 32-bit Interrupt Mask Set
const NVME_REG_INTMC: usize = 0x10; // 32-bit Interrupt Mask Clear
const NVME_REG_CC: usize = 0x14; // 32-bit Controller Configuration
const NVME_REG_CSTS: usize = 0x1C; // 32-bit Controller Status
const NVME_REG_AQA: usize = 0x24; // 32-bit Admin Queue Attributes
const NVME_REG_ASQ: usize = 0x28; // 64-bit Admin Submission Queue Base Address
const NVME_REG_ACQ: usize = 0x30; // 64-bit Admin Completion Queue Base Address
const NVME_REG_DBS: usize = 0x1000; // Doorbell Registers Start

const BAR0_MAP_SIZE: usize = 0x4000;

// Controller Configuration (CC) & Status (CSTS) bits
const NVME_CC_EN: u32 = 1 << 0;
const NVME_CC_IOSQES_64: u32 = 6 << 16; // 2^6 = 64 bytes
const NVME_CC_IOCQES_16: u32 = 4 << 20; // 2^4 = 16 bytes
const NVME_CSTS_RDY: u32 = 1 << 0;
const NVME_CSTS_CFS: u32 = 1 << 1;

// Admin Opcodes
const NVME_ADMIN_CREATE_SQ: u8 = 0x01;
const NVME_ADMIN_CREATE_CQ: u8 = 0x05;
const NVME_ADMIN_IDENTIFY: u8 = 0x06;
const NVME_ADMIN_SET_FEATURES: u8 = 0x09;

// Feature Identifiers
const NVME_FEAT_NUM_QUEUES: u32 = 0x07;

// NVM I/O Opcodes
const NVME_IO_FLUSH: u8 = 0x00;
const NVME_IO_WRITE: u8 = 0x01;
const NVME_IO_READ: u8 = 0x02;

const COMMAND_TIMEOUT_MICROS: u64 = 30_000_000;
const FAST_SPIN_ITERS: u32 = 64;
const IRQ_WAIT_SLICE_MICROS: u64 = 50_000;
const QUEUE_DEPTH: usize = 64; // 64 entries: SQ = 4096 B (1 page), CQ = 1024 B (1 page)
const MAX_IO_QUEUES: usize = 8;

#[cfg(target_arch = "x86_64")]
const PCI_CAP_ID_MSIX: u8 = 0x11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IrqMode {
    Msix { vectors: usize },
    Poll,
}

impl IrqMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Msix { .. } => "msix",
            Self::Poll => "poll",
        }
    }
}

#[cfg(target_arch = "x86_64")]
struct MsixRoute {
    vector: u32,
    wait_queue: Arc<WaitQueueHead>,
    irq_epoch: Arc<AtomicU32>,
}

#[cfg(target_arch = "x86_64")]
static MSIX_ROUTES: SpinLock<Vec<MsixRoute>> = SpinLock::new(Vec::new());

#[cfg(target_arch = "x86_64")]
fn nvme_msix_irq(vector: u32) {
    let routes = MSIX_ROUTES.lock();
    for route in routes.iter() {
        if route.vector == vector {
            route.irq_epoch.fetch_add(1, Ordering::Release);
            route.wait_queue.wake_all();
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn register_msix_route(vector: u8, wait_queue: Arc<WaitQueueHead>, irq_epoch: Arc<AtomicU32>) {
    MSIX_ROUTES.lock().push(MsixRoute {
        vector: u32::from(vector),
        wait_queue,
        irq_epoch,
    });
}

/// 64-byte NVMe Submission Queue Entry (SQE).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmeCommand {
    cdw0: u32, // [7:0] Opcode, [15:8] Flags, [31:16] Command ID
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    mptr: u64,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
}

/// 16-byte NVMe Completion Queue Entry (CQE).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmeCompletion {
    result: u32,
    rsvd: u32,
    sq_head: u16,
    sq_id: u16,
    cid: u16,
    status: u16, // bit 0 = Phase Tag (P), bits 1..15 = Status Field
}

struct QueuePair {
    qid: u16,
    depth: u16,
    sq_phys: u64,
    sq_virt: usize,
    cq_phys: u64,
    cq_virt: usize,
    sq_tail: u16,
    cq_head: u16,
    phase: u16,
    next_cid: u16,
    wait_queue: Arc<WaitQueueHead>,
    irq_epoch: Arc<AtomicU32>,
    irq_enabled: bool,
    /// A command that timed out but still belongs to the controller.
    abandoned: Option<u16>,
}

impl Drop for QueuePair {
    fn drop(&mut self) {
        pmm::unpin(self.sq_phys, 1);
        pmm::unpin(self.cq_phys, 1);
        let _ = pmm::free(self.sq_phys, 1);
        let _ = pmm::free(self.cq_phys, 1);
    }
}

impl QueuePair {
    fn allocate(qid: u16, depth: u16) -> Option<Self> {
        let sq_phys = pmm::alloc(1)?;
        let Some(cq_phys) = pmm::alloc(1) else {
            let _ = pmm::free(sq_phys, 1);
            return None;
        };
        let sq_virt = pmm::phys_to_virt(sq_phys);
        let cq_virt = pmm::phys_to_virt(cq_phys);
        // SAFETY: freshly allocated, exclusively owned 4 KiB DMA pages.
        unsafe {
            core::ptr::write_bytes(sq_virt as *mut u8, 0, 4096);
            core::ptr::write_bytes(cq_virt as *mut u8, 0, 4096);
        }
        // The controller DMAs into these for as long as the queue exists.
        pmm::pin(sq_phys, 1);
        pmm::pin(cq_phys, 1);
        Some(Self {
            qid,
            depth,
            sq_phys,
            sq_virt,
            cq_phys,
            cq_virt,
            sq_tail: 0,
            cq_head: 0,
            phase: 1,
            next_cid: 1,
            wait_queue: Arc::new(WaitQueueHead::new()),
            irq_epoch: Arc::new(AtomicU32::new(0)),
            irq_enabled: false,
            abandoned: None,
        })
    }

    /// Whether the entry at the CQ head carries the current phase tag.
    fn cqe_pending(&self) -> bool {
        let cq_ptr = self.cq_virt as *const NvmeCompletion;
        // SAFETY: `cq_head < self.depth <= 64`, within the 1-page CQ buffer.
        let status = unsafe {
            core::ptr::addr_of!((*cq_ptr.add(self.cq_head as usize)).status).read_volatile()
        };
        (status & 1) == self.phase
    }

    /// Wait until the CQ head holds a new entry and return a copy of it, or
    /// `None` at `deadline`. Spins briefly for sub-10us NVMe latency before
    /// sleeping on the MSI-X wait queue or polling during early boot.
    fn wait_cqe(&self, deadline: u64) -> Option<NvmeCompletion> {
        let mut pending = (0..FAST_SPIN_ITERS).any(|_| {
            let ready = self.cqe_pending();
            if !ready {
                core::hint::spin_loop();
            }
            ready
        });
        let mut spins = 0u32;
        while !pending {
            let now = crate::time::uptime_micros();
            if now >= deadline {
                return None;
            }
            if self.irq_enabled && crate::sched::current().is_some() && crate::arch::irqs_enabled()
            {
                let slice_deadline = deadline.min(now.saturating_add(IRQ_WAIT_SLICE_MICROS));
                let _ =
                    self.wait_queue
                        .wait_event(|| self.cqe_pending(), false, Some(slice_deadline));
            } else {
                spins = spins.saturating_add(1);
                // Interrupts off means a spin lock is held somewhere up the stack;
                // whoever needs that lock could stop this CPU from scheduling back.
                if spins > 2000 && crate::sched::current().is_some() && crate::arch::irqs_enabled()
                {
                    crate::sched::yield_now();
                } else {
                    core::hint::spin_loop();
                }
            }
            pending = self.cqe_pending();
        }
        // The phase tag is read before the rest of the entry and before any
        // DMA payload it completes (Linux: dma_rmb() in nvme_poll_cq()).
        fence(Ordering::Acquire);
        let cq_ptr = self.cq_virt as *const NvmeCompletion;
        // SAFETY: as in `cqe_pending`.
        Some(unsafe { cq_ptr.add(self.cq_head as usize).read_volatile() })
    }

    /// Advance the CQ head past the entry `wait_cqe` returned, flipping the
    /// phase on wrap, and tell the controller the slot is free.
    fn consume_cqe(&mut self, mmio_base: usize, db_stride: usize) {
        self.cq_head += 1;
        if self.cq_head >= self.depth {
            self.cq_head = 0;
            self.phase ^= 1;
        }
        let cq_db_offset = NVME_REG_DBS + (2 * usize::from(self.qid) + 1) * db_stride;
        // SAFETY: doorbell offset fits within the mapped BAR0 region.
        unsafe {
            ((mmio_base + cq_db_offset) as *mut u32).write_volatile(u32::from(self.cq_head));
        }
    }

    fn submit_and_wait(
        &mut self,
        mmio_base: usize,
        db_stride: usize,
        mut cmd: NvmeCommand,
    ) -> Result<u32, BlockError> {
        let mut cid = self.next_cid;
        if self.abandoned == Some(cid) {
            cid = cid.wrapping_add(1).max(1);
        }
        self.next_cid = cid.wrapping_add(1).max(1);
        cmd.cdw0 = (cmd.cdw0 & 0xFFFF) | (u32::from(cid) << 16);

        let sq_ptr = self.sq_virt as *mut NvmeCommand;

        // SAFETY: `sq_tail < self.depth <= 64`, within the 1-page SQ buffer.
        unsafe {
            sq_ptr.add(self.sq_tail as usize).write_volatile(cmd);
        }
        fence(Ordering::SeqCst);

        self.sq_tail = (self.sq_tail + 1) % self.depth;
        let sq_db_offset = NVME_REG_DBS + (2 * usize::from(self.qid)) * db_stride;
        // SAFETY: doorbell offset was verified to fit within the mapped BAR0 region.
        unsafe {
            ((mmio_base + sq_db_offset) as *mut u32).write_volatile(u32::from(self.sq_tail));
        }

        // Reap completions in order until ours arrives. As in Linux's
        // nvme_poll_cq()/nvme_handle_cqe(), every entry is matched by its
        // command identifier, and an identifier we did not issue is reported
        // and consumed instead of being taken as this command's result.
        let deadline = crate::time::uptime_micros().saturating_add(COMMAND_TIMEOUT_MICROS);
        let cqe = loop {
            let Some(cqe) = self.wait_cqe(deadline) else {
                // The command is still owned by the controller and may yet
                // complete; remember it so its late completion is recognised.
                self.abandoned = Some(cid);
                return Err(BlockError::Timeout);
            };
            self.consume_cqe(mmio_base, db_stride);
            if cqe.cid == cid {
                break cqe;
            }
            if self.abandoned == Some(cqe.cid) {
                self.abandoned = None;
                continue;
            }
            kwarn!(
                "NVMe: invalid id {} completed on queue {} (waiting for {})",
                cqe.cid,
                self.qid,
                cid
            );
        };

        let status_code = cqe.status >> 1;
        if status_code != 0 {
            kwarn!(
                "NVMe: q{} command {:#x} failed: status={:#x} cid={} sq_head={} cdw10={:#x} cdw12={:#x}",
                self.qid,
                cmd.cdw0 & 0xFF,
                status_code,
                cid,
                cqe.sq_head,
                cmd.cdw10,
                cmd.cdw12
            );
            return Err(BlockError::IoError);
        }

        Ok(cqe.result)
    }
}

struct IoQueue {
    qp: QueuePair,
    dma_page_phys: u64,
    dma_page_virt: usize,
    /// No safe bounce page is left after a timeout; the queue refuses I/O.
    broken: bool,
}

impl IoQueue {
    fn allocate(qid: u16, depth: u16) -> Option<Self> {
        let qp = QueuePair::allocate(qid, depth)?;
        let dma_page_phys = pmm::alloc(1)?;
        let dma_page_virt = pmm::phys_to_virt(dma_page_phys);
        // SAFETY: freshly allocated, exclusively owned 4 KiB DMA page.
        unsafe {
            core::ptr::write_bytes(dma_page_virt as *mut u8, 0, 4096);
        }
        pmm::pin(dma_page_phys, 1);
        Some(Self {
            qp,
            dma_page_phys,
            dma_page_virt,
            broken: false,
        })
    }
}

impl IoQueue {
    /// Submit an I/O command that transfers through the bounce page. When it
    /// times out the controller may still write that page, so it is retired
    /// (left allocated and pinned, never reused) and a fresh one takes over,
    /// as Linux keeps a timed-out request's pages until the controller is
    /// reset.
    fn submit_dma(
        &mut self,
        mmio: usize,
        stride: usize,
        cmd: NvmeCommand,
    ) -> Result<u32, BlockError> {
        if self.broken {
            return Err(BlockError::IoError);
        }
        let result = self.qp.submit_and_wait(mmio, stride, cmd);
        if matches!(result, Err(BlockError::Timeout)) {
            kwarn!(
                "NVMe: q{} retiring bounce page {:#x} after a timeout",
                self.qp.qid,
                self.dma_page_phys
            );
            if let Some(phys) = pmm::alloc(1) {
                pmm::pin(phys, 1);
                self.dma_page_phys = phys;
                self.dma_page_virt = pmm::phys_to_virt(phys);
            } else {
                self.broken = true;
            }
        }
        result
    }
}

impl Drop for IoQueue {
    fn drop(&mut self) {
        pmm::unpin(self.dma_page_phys, 1);
        let _ = pmm::free(self.dma_page_phys, 1);
    }
}

struct NvmeController {
    mmio_base: usize,
    db_stride: usize,
    _admin_qp: Mutex<QueuePair>,
    io_queues: Vec<Mutex<IoQueue>>,
    _irq_mode: IrqMode,
}

impl NvmeController {
    #[inline]
    fn queue_for_current_cpu(&self) -> &Mutex<IoQueue> {
        let cpu = crate::arch::current_cpu_index().unwrap_or(0);
        &self.io_queues[cpu % self.io_queues.len()]
    }
}

pub struct NvmeNamespace {
    info: BlockDeviceInfo,
    ctrl: Arc<NvmeController>,
    nsid: u32,
    lba_shift: u8,
}

impl BlockDevice for NvmeNamespace {
    fn info(&self) -> BlockDeviceInfo {
        self.info.clone()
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

        let mut ioq = self.ctrl.queue_for_current_cpu().lock();
        let max_blocks_per_page = (4096 / block_size).max(1);
        let mmio = self.ctrl.mmio_base;
        let stride = self.ctrl.db_stride;
        let mut done = 0usize;

        while done < count {
            let batch = (count - done).min(max_blocks_per_page);
            let bytes = batch * block_size;
            let cur_lba = lba + done as u64;
            let (dma_phys, dma_virt) = (ioq.dma_page_phys, ioq.dma_page_virt);

            let cmd = NvmeCommand {
                cdw0: u32::from(NVME_IO_READ),
                nsid: self.nsid,
                prp1: dma_phys,
                cdw10: cur_lba as u32,
                cdw11: (cur_lba >> 32) as u32,
                cdw12: (batch as u32) - 1, // 0-based NLB
                ..NvmeCommand::default()
            };

            ioq.submit_dma(mmio, stride, cmd)?;

            let off = done * block_size;
            // SAFETY: `dma_virt` is exclusively owned under `ioq` and `bytes <= 4096`.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    dma_virt as *const u8,
                    buf[off..off + bytes].as_mut_ptr(),
                    bytes,
                );
            }
            done += batch;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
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

        let mut ioq = self.ctrl.queue_for_current_cpu().lock();
        let max_blocks_per_page = (4096 / block_size).max(1);
        let mmio = self.ctrl.mmio_base;
        let stride = self.ctrl.db_stride;
        let mut done = 0usize;

        while done < count {
            let batch = (count - done).min(max_blocks_per_page);
            let bytes = batch * block_size;
            let cur_lba = lba + done as u64;
            let off = done * block_size;
            let (dma_phys, dma_virt) = (ioq.dma_page_phys, ioq.dma_page_virt);

            // SAFETY: `dma_virt` is exclusively owned under `ioq` and `bytes <= 4096`.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buf[off..off + bytes].as_ptr(),
                    dma_virt as *mut u8,
                    bytes,
                );
            }

            let cmd = NvmeCommand {
                cdw0: u32::from(NVME_IO_WRITE),
                nsid: self.nsid,
                prp1: dma_phys,
                cdw10: cur_lba as u32,
                cdw11: (cur_lba >> 32) as u32,
                cdw12: (batch as u32) - 1,
                ..NvmeCommand::default()
            };

            ioq.submit_dma(mmio, stride, cmd)?;
            done += batch;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        let mut ioq = self.ctrl.queue_for_current_cpu().lock();
        let cmd = NvmeCommand {
            cdw0: u32::from(NVME_IO_FLUSH),
            nsid: self.nsid,
            ..NvmeCommand::default()
        };
        let mmio = self.ctrl.mmio_base;
        let stride = self.ctrl.db_stride;
        ioq.submit_dma(mmio, stride, cmd)?;
        Ok(())
    }
}

#[inline]
unsafe fn read_u32(mmio: usize, offset: usize) -> u32 {
    unsafe { ((mmio + offset) as *const u32).read_volatile() }
}

#[inline]
unsafe fn write_u32(mmio: usize, offset: usize, val: u32) {
    unsafe { ((mmio + offset) as *mut u32).write_volatile(val) }
}

#[inline]
unsafe fn read_u64(mmio: usize, offset: usize) -> u64 {
    unsafe {
        let lo = read_u32(mmio, offset) as u64;
        let hi = read_u32(mmio, offset + 4) as u64;
        lo | (hi << 32)
    }
}

#[inline]
unsafe fn write_u64(mmio: usize, offset: usize, val: u64) {
    unsafe {
        write_u32(mmio, offset, val as u32);
        write_u32(mmio, offset + 4, (val >> 32) as u32);
    }
}

/// Probe and enable PCI MSI-X on `x86_64`, programming up to `desired_vectors`
/// table entries (vector 0 for Admin CQ, vectors `1..` for I/O CQs).
/// Returns the APIC vector numbers programmed into MSI-X entries `0..N`.
#[cfg(target_arch = "x86_64")]
fn setup_msix(dev: &pci::DeviceInfo, desired_vectors: usize) -> Option<Vec<u8>> {
    let caps = pci::standard_capabilities(dev.address).ok()?;
    let cap = caps.iter().find(|c| c.id == PCI_CAP_ID_MSIX)?;
    let cap_off = u16::from(cap.offset);

    let (control, table_reg) = {
        let cfg = pci::config_for(dev.address).ok()?;
        (
            cfg.read_u16(cap_off + 2).ok()?,
            cfg.read_u32(cap_off + 4).ok()?,
        )
    };

    let table_size = usize::from(control & 0x07FF) + 1;
    let want = desired_vectors.min(table_size);
    if want == 0 {
        return None;
    }

    let bir = (table_reg & 0x7) as usize;
    let table_offset = u64::from(table_reg & !0x7);
    let bar_base = match dev.bars.get(bir).copied().flatten() {
        Some(pci::Bar::Memory64 { base, .. }) if base != 0 => base,
        Some(pci::Bar::Memory32 { base, .. }) if base != 0 => u64::from(base),
        _ => return None,
    };

    let table_phys = bar_base.checked_add(table_offset)?;
    let table_bytes = want.checked_mul(16)?;
    let table_virt = vmm::map_device_range(table_phys, table_bytes).ok()? as usize;

    let mut messages = Vec::with_capacity(want);
    for _ in 0..want {
        match crate::arch::apic::request_msi(nvme_msix_irq) {
            Ok(msg) => messages.push(msg),
            Err(_) => break,
        }
    }
    if messages.is_empty() {
        return None;
    }

    let mut cfg = pci::config_for(dev.address).ok()?;
    // Disable legacy INTx while MSI-X is active (PCI Command bit 10).
    if let Ok(cmd) = cfg.read_u16(0x04) {
        let _ = cfg.write_u16(0x04, cmd | 0x0406);
    }
    // Enable MSI-X with Function Mask set while programming entries.
    if cfg.write_u16(cap_off + 2, control | 0xC000).is_err() {
        for msg in messages {
            let _ = crate::arch::apic::release_msi(msg);
        }
        return None;
    }

    for (index, msg) in messages.iter().enumerate() {
        let entry = index * 16;
        // SAFETY: `table_virt` covers `want * 16` bytes of the device MSI-X table.
        unsafe {
            write_u32(table_virt, entry + 12, 1); // mask vector
            write_u64(table_virt, entry, msg.address);
            write_u32(table_virt, entry + 8, msg.data);
            fence(Ordering::SeqCst);
            write_u32(table_virt, entry + 12, 0); // unmask vector
        }
    }

    // Clear Function Mask and leave MSI-X enabled.
    if cfg
        .write_u16(cap_off + 2, (control | 0x8000) & !0x4000)
        .is_err()
    {
        for msg in messages {
            let _ = crate::arch::apic::release_msi(msg);
        }
        return None;
    }

    Some(messages.into_iter().map(|m| m.vector).collect())
}

#[cfg(not(target_arch = "x86_64"))]
fn setup_msix(_dev: &pci::DeviceInfo, _desired_vectors: usize) -> Option<Vec<u8>> {
    None
}

fn init_controller(dev: &pci::DeviceInfo, ctrl_index: usize) -> Option<Vec<Arc<dyn BlockDevice>>> {
    // Enable PCI Memory Space (bit 1) and Bus Master (bit 2).
    if let Ok(mut cfg) = pci::config_for(dev.address)
        && let Ok(cmd) = cfg.read_u16(0x04)
    {
        let _ = cfg.write_u16(0x04, cmd | 0x0006);
    }

    let bar0_phys = match dev.bars[0] {
        Some(pci::Bar::Memory64 { base, .. }) => base,
        Some(pci::Bar::Memory32 { base, .. }) => u64::from(base),
        _ => return None,
    };
    if bar0_phys == 0 {
        return None;
    }

    let Ok(mmio_u64) = vmm::map_device_range(bar0_phys, BAR0_MAP_SIZE) else {
        kwarn!("NVMe: failed to map BAR0 at {:#x}", bar0_phys);
        return None;
    };
    let mmio = mmio_u64 as usize;

    unsafe {
        let cap = read_u64(mmio, NVME_REG_CAP);
        let vs = read_u32(mmio, NVME_REG_VS);
        let dstrd = ((cap >> 32) & 0x0F) as usize;
        let db_stride = 4usize << dstrd;
        let mpsmin = ((cap >> 48) & 0x0F) as u32;
        if mpsmin > 0 {
            kwarn!("NVMe: controller requires minimum page size > 4 KiB");
            return None;
        }
        let mqes = ((cap & 0xFFFF) as usize).saturating_add(1);
        let queue_depth = QUEUE_DEPTH.min(mqes).max(2) as u16;

        // Mask all interrupts during controller reset and early admin bring-up.
        write_u32(mmio, NVME_REG_INTMS, u32::MAX);

        // Disable controller if currently enabled.
        let cc = read_u32(mmio, NVME_REG_CC);
        if (cc & NVME_CC_EN) != 0 {
            write_u32(mmio, NVME_REG_CC, cc & !NVME_CC_EN);
        }
        let mut disabled = false;
        for _ in 0..1_000_000 {
            if (read_u32(mmio, NVME_REG_CSTS) & NVME_CSTS_RDY) == 0 {
                disabled = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !disabled {
            kwarn!("NVMe: timeout waiting for CSTS.RDY == 0");
            return None;
        }

        let mut admin_qp = QueuePair::allocate(0, queue_depth)?;
        let admin_dma_phys = pmm::alloc(1)?;
        let admin_dma_virt = pmm::phys_to_virt(admin_dma_phys);
        core::ptr::write_bytes(admin_dma_virt as *mut u8, 0, 4096);

        struct AdminDmaGuard(u64);
        impl Drop for AdminDmaGuard {
            fn drop(&mut self) {
                let _ = pmm::free(self.0, 1);
            }
        }
        let _admin_dma_guard = AdminDmaGuard(admin_dma_phys);

        // Program Admin Queue Attributes (AQA) and Base Addresses (ASQ, ACQ).
        let q_attr = ((u32::from(queue_depth) - 1) << 16) | (u32::from(queue_depth) - 1);
        write_u32(mmio, NVME_REG_AQA, q_attr);
        write_u64(mmio, NVME_REG_ASQ, admin_qp.sq_phys);
        write_u64(mmio, NVME_REG_ACQ, admin_qp.cq_phys);

        // Enable controller with 64B IOSQES and 16B IOCQES.
        let new_cc = NVME_CC_EN | NVME_CC_IOSQES_64 | NVME_CC_IOCQES_16;
        write_u32(mmio, NVME_REG_CC, new_cc);

        let mut ready = false;
        for _ in 0..1_000_000 {
            let csts = read_u32(mmio, NVME_REG_CSTS);
            if (csts & NVME_CSTS_CFS) != 0 {
                kwarn!("NVMe: controller fatal status (CSTS.CFS) during enable");
                return None;
            }
            if (csts & NVME_CSTS_RDY) != 0 {
                ready = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !ready {
            kwarn!("NVMe: timeout waiting for CSTS.RDY == 1");
            return None;
        }

        // 1. Admin Identify Controller (CNS = 0x01).
        let id_ctrl_cmd = NvmeCommand {
            cdw0: u32::from(NVME_ADMIN_IDENTIFY),
            nsid: 0,
            prp1: admin_dma_phys,
            cdw10: 1, // CNS = 0x01 (Identify Controller)
            ..NvmeCommand::default()
        };
        if admin_qp
            .submit_and_wait(mmio, db_stride, id_ctrl_cmd)
            .is_err()
        {
            kwarn!("NVMe: Identify Controller command failed");
            return None;
        }

        let id_data = core::slice::from_raw_parts(admin_dma_virt as *const u8, 4096);
        let serial = String::from(core::str::from_utf8(&id_data[4..24]).unwrap_or("").trim());
        let model = {
            let s = core::str::from_utf8(&id_data[24..64]).unwrap_or("").trim();
            if s.is_empty() {
                String::from("NVMe SSD")
            } else {
                String::from(s)
            }
        };
        let nn = u32::from_le_bytes(id_data[516..520].try_into().unwrap());

        // 2. Request Multi-I/O Queue count via Set Features (FID = 0x07, Number of Queues).
        let max_db_queues = ((BAR0_MAP_SIZE - NVME_REG_DBS) / (2 * db_stride)).saturating_sub(1);
        let desired_queues = boot::cpu_count()
            .clamp(1, MAX_IO_QUEUES)
            .min(max_db_queues.max(1));
        let req_zero_based = (desired_queues - 1) as u32;
        let set_queues_cmd = NvmeCommand {
            cdw0: u32::from(NVME_ADMIN_SET_FEATURES),
            cdw10: NVME_FEAT_NUM_QUEUES,
            cdw11: (req_zero_based << 16) | req_zero_based,
            ..NvmeCommand::default()
        };
        let num_queues = match admin_qp.submit_and_wait(mmio, db_stride, set_queues_cmd) {
            Ok(result) => {
                let alloc_sq = (result & 0xFFFF) as usize + 1;
                let alloc_cq = ((result >> 16) & 0xFFFF) as usize + 1;
                desired_queues
                    .min(alloc_sq)
                    .min(alloc_cq)
                    .clamp(1, MAX_IO_QUEUES)
            }
            Err(_) => 1,
        };

        // 3. Configure MSI-X interrupt vectors (1 for Admin CQ + 1 per I/O CQ,
        //    sharing vector 0 when fewer vectors are available).
        let msix_vectors = setup_msix(dev, 1 + num_queues);
        let irq_mode = if let Some(ref vectors) = msix_vectors {
            #[cfg(target_arch = "x86_64")]
            register_msix_route(
                vectors[0],
                admin_qp.wait_queue.clone(),
                admin_qp.irq_epoch.clone(),
            );
            admin_qp.irq_enabled = true;
            // Unmask controller interrupts (INTMC = 0x0010).
            write_u32(mmio, NVME_REG_INTMC, u32::MAX);
            IrqMode::Msix {
                vectors: vectors.len(),
            }
        } else {
            IrqMode::Poll
        };

        // 4. Create 1..=num_queues I/O Completion/Submission Queue pairs.
        let mut io_queues: Vec<Mutex<IoQueue>> = Vec::with_capacity(num_queues);
        for qid in 1..=num_queues {
            let Some(mut ioq) = IoQueue::allocate(qid as u16, queue_depth) else {
                if qid == 1 {
                    return None;
                }
                break;
            };

            let cq_cdw11 = if let Some(ref vectors) = msix_vectors {
                let iv = if qid < vectors.len() { qid } else { 0 };
                #[cfg(target_arch = "x86_64")]
                register_msix_route(
                    vectors[iv],
                    ioq.qp.wait_queue.clone(),
                    ioq.qp.irq_epoch.clone(),
                );
                ioq.qp.irq_enabled = true;
                // [31:16] IV, bit 1 = IEN (Interrupts Enabled), bit 0 = PC (Physically Contiguous).
                ((iv as u32) << 16) | (1 << 1) | 1
            } else {
                1 // PC = 1
            };

            let create_cq_cmd = NvmeCommand {
                cdw0: u32::from(NVME_ADMIN_CREATE_CQ),
                prp1: ioq.qp.cq_phys,
                cdw10: ((u32::from(queue_depth) - 1) << 16) | (qid as u32),
                cdw11: cq_cdw11,
                ..NvmeCommand::default()
            };
            if admin_qp
                .submit_and_wait(mmio, db_stride, create_cq_cmd)
                .is_err()
            {
                kwarn!("NVMe: Create I/O Completion Queue qid={} failed", qid);
                if qid == 1 {
                    return None;
                }
                break;
            }

            let create_sq_cmd = NvmeCommand {
                cdw0: u32::from(NVME_ADMIN_CREATE_SQ),
                prp1: ioq.qp.sq_phys,
                cdw10: ((u32::from(queue_depth) - 1) << 16) | (qid as u32),
                cdw11: ((qid as u32) << 16) | 1, // CQID = qid | PC = 1
                ..NvmeCommand::default()
            };
            if admin_qp
                .submit_and_wait(mmio, db_stride, create_sq_cmd)
                .is_err()
            {
                kwarn!("NVMe: Create I/O Submission Queue qid={} failed", qid);
                if qid == 1 {
                    return None;
                }
                break;
            }

            io_queues.push(Mutex::new(ioq));
        }

        if io_queues.is_empty() {
            return None;
        }

        kinfo!(
            "NVMe: nvme{} {} {:04x}:{:04x} '{}' serial='{}' version={}.{}.{} namespaces={} queues={} irq={}",
            ctrl_index,
            dev.address,
            dev.vendor_id,
            dev.device_id,
            model,
            serial,
            vs >> 16,
            (vs >> 8) & 0xFF,
            vs & 0xFF,
            nn,
            io_queues.len(),
            irq_mode.as_str()
        );

        let ctrl = Arc::new(NvmeController {
            mmio_base: mmio,
            db_stride,
            _admin_qp: Mutex::new(admin_qp),
            io_queues,
            _irq_mode: irq_mode,
        });

        let mut namespaces: Vec<Arc<dyn BlockDevice>> = Vec::new();
        let max_ns = nn.min(16);
        for nsid in 1..=max_ns {
            core::ptr::write_bytes(admin_dma_virt as *mut u8, 0, 4096);
            let id_ns_cmd = NvmeCommand {
                cdw0: u32::from(NVME_ADMIN_IDENTIFY),
                nsid,
                prp1: admin_dma_phys,
                cdw10: 0, // CNS = 0x00 (Identify Namespace)
                ..NvmeCommand::default()
            };
            {
                let mut admin = ctrl._admin_qp.lock();
                if admin.submit_and_wait(mmio, db_stride, id_ns_cmd).is_err() {
                    continue;
                }
            }
            let ns_data = core::slice::from_raw_parts(admin_dma_virt as *const u8, 4096);
            let nsze = u64::from_le_bytes(ns_data[0..8].try_into().unwrap());
            if nsze == 0 {
                continue;
            }
            let flbas = (ns_data[26] & 0x0F) as usize;
            let lbaf_offset = 128 + flbas * 4;
            let lbads = ns_data[lbaf_offset + 2];
            let lba_shift = if (9..=12).contains(&lbads) { lbads } else { 9 };
            let block_size = 1usize << lba_shift;

            let name = format!("nvme{}n{}", ctrl_index, nsid);
            kinfo!(
                "NVMe: namespace {} ({} MiB, {} blocks @ {} B)",
                name,
                (nsze * block_size as u64) / (1024 * 1024),
                nsze,
                block_size
            );

            let ns_dev: Arc<dyn BlockDevice> = Arc::new(NvmeNamespace {
                info: BlockDeviceInfo {
                    name,
                    model: model.clone(),
                    serial: serial.clone(),
                    kind: BlockDeviceKind::Nvme,
                    block_size,
                    total_blocks: nsze,
                    read_only: false,
                    removable: false,
                },
                ctrl: ctrl.clone(),
                nsid,
                lba_shift,
            });
            namespaces.push(ns_dev);
        }

        Some(namespaces)
    }
}

/// Discover and initialize all PCIe NVMe controllers and active namespaces.
pub fn init() -> Vec<Arc<dyn BlockDevice>> {
    let mut found: Vec<Arc<dyn BlockDevice>> = Vec::new();
    let mut ctrl_index = 0usize;

    for dev in pci::devices() {
        if dev.class != 0x01 || dev.subclass != 0x08 || dev.programming_interface != 0x02 {
            continue;
        }
        if let Some(mut namespaces) = init_controller(&dev, ctrl_index) {
            ctrl_index += 1;
            found.append(&mut namespaces);
        }
    }

    found
}

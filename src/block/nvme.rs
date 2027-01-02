/*
 *
 *       src/block/nvme.rs
 *       PCIe NVMe multi-queue driver with zero-copy PRP transfers
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! NVMe driver with one I/O queue pair per CPU, up to eight.
//!
//! Commands carry a tag, as in Linux's blk-mq: a queue takes commands from any
//! number of tasks at once and completes them in any order. Its lock is held
//! only to write commands and to collect completions, never while waiting. A
//! large transfer is split into commands that are all in flight together.
//!
//! Data moves directly between the device and the caller's memory. Every tag
//! has room for a list of physical pages (PRP list) set aside, so submitting
//! needs no memory. Buffers outside the direct map, such as kernel stacks, or
//! with odd alignment go through a bounce buffer.
//!
//! The device keeps access to the memory of a command until it completes. A
//! command that times out is therefore only given up by resetting the
//! controller; commands of other tasks that were in flight are sent again.

use super::{BlockDevice, BlockDeviceInfo, BlockDeviceKind, BlockError, Geometry, poll_until};
#[cfg(target_arch = "x86_64")]
use crate::sync::RwLock;
use crate::{
    boot, kinfo, kwarn,
    mm::{pmm, vmm},
    pci,
    sched::{self, WaitQueueHead},
    sync::{Mutex, SpinLock},
};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};

// Controller registers (BAR0).
const REG_CAP: usize = 0x00;
const REG_VS: usize = 0x08;
const REG_INTMS: usize = 0x0C;
const REG_CC: usize = 0x14;
const REG_CSTS: usize = 0x1C;
const REG_AQA: usize = 0x24;
const REG_ASQ: usize = 0x28;
const REG_ACQ: usize = 0x30;
const REG_DOORBELLS: usize = 0x1000;

const BAR0_MAP_SIZE: usize = 0x4000;

const CC_ENABLE: u32 = 1 << 0;
/// 64-byte submission and 16-byte completion entries.
const CC_ENTRY_SIZES: u32 = 6 << 16 | 4 << 20;
const CSTS_READY: u32 = 1 << 0;
const CSTS_FATAL: u32 = 1 << 1;

const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
const ADMIN_SET_FEATURES: u8 = 0x09;
const FEATURE_NUM_QUEUES: u32 = 0x07;

const IO_FLUSH: u8 = 0x00;
const IO_WRITE: u8 = 0x01;
const IO_READ: u8 = 0x02;

/// Status bit "do not retry".
const STATUS_DNR: u16 = 0x4000;
/// Linux's `nvme_max_retries`.
const MAX_RETRIES: u32 = 5;

const COMMAND_TIMEOUT_MICROS: u64 = 30_000_000;
const FAST_SPIN_ITERS: u32 = 64;
const IRQ_WAIT_SLICE_MICROS: u64 = 50_000;

const PAGE: usize = 4096;
/// The submission queue fills one page.
const QUEUE_DEPTH: usize = 64;
const MAX_IO_QUEUES: usize = 8;
/// Pages of the largest command.
const MAX_COMMAND_PAGES: usize = 32;
const BOUNCE_BYTES: usize = MAX_COMMAND_PAGES * PAGE;
/// Bytes of a tag's PRP list. The first page of a command is not in it, which
/// leaves room for the extra page of an unaligned buffer.
const LIST_BYTES: usize = MAX_COMMAND_PAGES * 8;
const LIST_PAGES: usize = QUEUE_DEPTH * LIST_BYTES / PAGE;
/// Commands one transfer may have in flight, so that it leaves tags to others.
const COMMANDS_PER_TRANSFER: u32 = 32;

#[cfg(target_arch = "x86_64")]
const PCI_CAP_ID_MSIX: u8 = 0x11;

/// Queues to wake, by interrupt vector.
#[cfg(target_arch = "x86_64")]
static ROUTES: RwLock<Vec<(u32, Arc<WaitQueueHead>)>> = RwLock::new(Vec::new());

#[cfg(target_arch = "x86_64")]
fn nvme_msix_irq(vector: u32) {
    for (route, queue) in ROUTES.read().iter() {
        if *route == vector {
            queue.wake_all();
        }
    }
}

/// Submission queue entry.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Command {
    /// Opcode in bits 0..8, command identifier in bits 16..32.
    cdw0: u32,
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

/// Completion queue entry.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Completion {
    result: u32,
    reserved: u32,
    sq_head: u16,
    sq_id: u16,
    cid: u16,
    /// Bit 0 is the phase tag, the rest the status.
    status: u16,
}

const _: () = assert!(size_of::<Command>() == 64 && size_of::<Completion>() == 16);

/// Contiguous zeroed frames that the device may access at any time.
struct DmaPages {
    phys: u64,
    pages: usize,
}

impl DmaPages {
    fn new(pages: usize) -> Option<Self> {
        let phys = pmm::alloc(pages)?;
        // SAFETY: freshly allocated frames.
        unsafe { core::ptr::write_bytes(pmm::phys_to_virt(phys) as *mut u8, 0, pages * PAGE) };
        pmm::pin(phys, pages);
        Some(Self { phys, pages })
    }

    fn virt(&self) -> usize {
        pmm::phys_to_virt(self.phys)
    }
}

impl Drop for DmaPages {
    fn drop(&mut self) {
        pmm::unpin(self.phys, self.pages);
        let _ = pmm::free(self.phys, self.pages);
    }
}

#[derive(Clone, Copy)]
struct Registers {
    base: usize,
    doorbell_stride: usize,
}

impl Registers {
    fn read(&self, offset: usize) -> u32 {
        // SAFETY: a register within the mapped BAR.
        unsafe { read_u32(self.base, offset) }
    }

    fn write(&self, offset: usize, value: u32) {
        // SAFETY: a register within the mapped BAR.
        unsafe { write_u32(self.base, offset, value) }
    }

    fn ring_submissions(&self, qid: u16, tail: u16) {
        self.write(
            REG_DOORBELLS + 2 * usize::from(qid) * self.doorbell_stride,
            u32::from(tail),
        );
    }

    fn ring_completions(&self, qid: u16, head: u16) {
        self.write(
            REG_DOORBELLS + (2 * usize::from(qid) + 1) * self.doorbell_stride,
            u32::from(head),
        );
    }
}

/// State of a queue pair, under its lock. Tags are bits in the masks.
struct Ring {
    /// Controller generation; commands of an older one are void.
    epoch: u32,
    depth: u16,
    sq_tail: u16,
    cq_head: u16,
    phase: u16,
    free: u64,
    /// Completed, but not yet collected by the submitter.
    done: u64,
    status: [u16; QUEUE_DEPTH],
    result: [u32; QUEUE_DEPTH],
    /// Upper bits of the last command identifier per tag, so that a stray
    /// completion is not taken for one of the next command.
    serial: [u16; QUEUE_DEPTH],
}

impl Ring {
    fn new(depth: u16, epoch: u32) -> Self {
        Self {
            epoch,
            depth,
            sq_tail: 0,
            cq_head: 0,
            phase: 1,
            // A queue holds one entry less than its size.
            free: (1 << (depth - 1)) - 1,
            done: 0,
            status: [0; QUEUE_DEPTH],
            result: [0; QUEUE_DEPTH],
            serial: [0; QUEUE_DEPTH],
        }
    }
}

struct Queue {
    qid: u16,
    submissions: DmaPages,
    completions: DmaPages,
    lists: DmaPages,
    ring: SpinLock<Ring>,
    wait: Arc<WaitQueueHead>,
    /// Entry in the MSI-X table, if completions interrupt.
    vector: Option<u16>,
    bounce: Mutex<DmaPages>,
}

/// Where the PRP list of a command goes.
struct List {
    entries: *mut u64,
    phys: u64,
}

impl List {
    /// Describe memory that starts at `first`, possibly inside a page, and
    /// goes on in the pages `rest`. Returns the PRP1 and PRP2 fields.
    fn describe(&self, first: u64, mut rest: impl ExactSizeIterator<Item = u64>) -> (u64, u64) {
        match rest.len() {
            0 => (first, 0),
            1 => (first, rest.next().unwrap_or(0)),
            count => {
                assert!(count <= MAX_COMMAND_PAGES);
                for (index, page) in rest.enumerate() {
                    // SAFETY: the list has room for that many entries and
                    // belongs to the tag being submitted.
                    unsafe { self.entries.add(index).write_volatile(page.to_le()) };
                }
                (first, self.phys)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// The controller did not answer in time.
    Timeout,
    /// The controller was reset under the command.
    Reset,
    Status(u16),
}

impl Queue {
    fn new(qid: u16, depth: u16) -> Option<Self> {
        Some(Self {
            qid,
            submissions: DmaPages::new(1)?,
            completions: DmaPages::new(1)?,
            lists: DmaPages::new(LIST_PAGES)?,
            ring: SpinLock::new(Ring::new(depth, 0)),
            wait: Arc::new(WaitQueueHead::new()),
            vector: None,
            bounce: Mutex::new(DmaPages::new(if qid == 0 { 1 } else { MAX_COMMAND_PAGES })?),
        })
    }

    /// Start over with a controller that forgot the queue.
    fn restart(&self, epoch: u32) {
        let mut ring = self.ring.lock();
        for pages in [&self.submissions, &self.completions] {
            // SAFETY: the stopped controller does not access the queue.
            unsafe { core::ptr::write_bytes(pages.virt() as *mut u8, 0, PAGE) };
        }
        let depth = ring.depth;
        *ring = Ring::new(depth, epoch);
        drop(ring);
        self.wait.wake_all();
    }

    fn list(&self, tag: usize) -> List {
        let offset = tag * LIST_BYTES;
        List {
            entries: (self.lists.virt() + offset) as *mut u64,
            phys: self.lists.phys + offset as u64,
        }
    }

    /// Write a command into the queue; the doorbell is up to the caller.
    fn push(&self, ring: &mut Ring, tag: usize, mut command: Command) {
        ring.serial[tag] = ring.serial[tag].wrapping_add(1) & 0x3FF;
        let cid = ring.serial[tag] << 6 | tag as u16;
        command.cdw0 = command.cdw0 & 0xFFFF | u32::from(cid) << 16;
        // SAFETY: the tail stays below the depth, and there are fewer tags than
        // entries, so the controller is done with this one.
        unsafe {
            (self.submissions.virt() as *mut Command)
                .add(usize::from(ring.sq_tail))
                .write_volatile(command)
        };
        ring.sq_tail = (ring.sq_tail + 1) % ring.depth;
    }

    /// Take in new completions. Returns their tags.
    fn reap(&self, ring: &mut Ring, registers: &Registers) -> u64 {
        let mut fresh = 0;
        let mut any = false;
        loop {
            let entry = (self.completions.virt() as *const Completion)
                .wrapping_add(usize::from(ring.cq_head));
            // SAFETY: the head stays below the depth, inside the queue's page.
            let status = unsafe { (&raw const (*entry).status).read_volatile() };
            if status & 1 != ring.phase {
                break;
            }
            // The rest of the entry, and the data, come after the phase tag.
            fence(Ordering::Acquire);
            // SAFETY: as above.
            let completion = unsafe { entry.read_volatile() };
            any = true;
            ring.cq_head += 1;
            if ring.cq_head == ring.depth {
                ring.cq_head = 0;
                ring.phase ^= 1;
            }
            let tag = usize::from(completion.cid & 0x3F);
            let bit = 1u64 << tag;
            let expected = tag < usize::from(ring.depth) - 1
                && (ring.free | ring.done) & bit == 0
                && completion.cid >> 6 == ring.serial[tag];
            if !expected {
                kwarn!(
                    "nvme: invalid id {:#x} completed on queue {}",
                    completion.cid,
                    self.qid
                );
                continue;
            }
            ring.status[tag] = completion.status >> 1;
            ring.result[tag] = completion.result;
            ring.done |= bit;
            fresh |= bit;
        }
        if any {
            registers.ring_completions(self.qid, ring.cq_head);
        }
        fresh
    }

    /// Wait until `ready`, collecting completions. `mine` are the tags that
    /// nobody else waits for.
    fn wait(
        &self,
        registers: &Registers,
        epoch: u32,
        deadline: u64,
        mine: u64,
        ready: impl Fn(&Ring) -> bool,
    ) -> Result<(), Failure> {
        let check = || {
            let mut ring = self.ring.lock();
            if ring.epoch != epoch {
                return Some(Err(Failure::Reset));
            }
            let fresh = self.reap(&mut ring, registers);
            let ready = ready(&ring);
            drop(ring);
            if fresh & !mine != 0 {
                self.wait.wake_all();
            }
            ready.then_some(Ok(()))
        };
        for _ in 0..FAST_SPIN_ITERS {
            if let Some(result) = check() {
                return result;
            }
            core::hint::spin_loop();
        }
        let mut polls = 0u32;
        loop {
            let now = crate::time::uptime_micros();
            if now >= deadline {
                return Err(Failure::Timeout);
            }
            // With interrupts off a spin lock is held somewhere up the stack.
            let may_sleep = sched::current().is_some() && crate::arch::irqs_enabled();
            let mut result = None;
            if may_sleep && self.vector.is_some() {
                // Look again now and then, should an interrupt get lost.
                let slice = deadline.min(now + IRQ_WAIT_SLICE_MICROS);
                self.wait.wait_io(
                    || {
                        result = check();
                        result.is_some()
                    },
                    Some(slice),
                );
            } else {
                result = check();
                polls += 1;
                if may_sleep && polls > 2000 {
                    sched::yield_now();
                } else {
                    core::hint::spin_loop();
                }
            }
            if let Some(result) = result {
                return result;
            }
        }
    }

    /// Execute commands `0..count`, as made by `build`, and wait for all of
    /// them. Returns the result word of the last one to complete.
    fn execute(
        &self,
        registers: &Registers,
        epoch: u32,
        count: usize,
        build: &dyn Fn(usize, List) -> Command,
    ) -> Result<u32, Failure> {
        let mut next = 0;
        let mut flying = 0u64;
        let mut failure = None;
        let mut result = 0;
        loop {
            let deadline = crate::time::uptime_micros() + COMMAND_TIMEOUT_MICROS;
            {
                let mut ring = self.ring.lock();
                if ring.epoch != epoch {
                    return Err(Failure::Reset);
                }
                let before = next;
                while next < count
                    && failure.is_none()
                    && ring.free != 0
                    && flying.count_ones() < COMMANDS_PER_TRANSFER
                {
                    let tag = ring.free.trailing_zeros() as usize;
                    ring.free &= ring.free - 1;
                    flying |= 1 << tag;
                    let command = build(next, self.list(tag));
                    self.push(&mut ring, tag, command);
                    next += 1;
                }
                if next != before {
                    // Commands and lists must be in memory before the doorbell.
                    fence(Ordering::SeqCst);
                    registers.ring_submissions(self.qid, ring.sq_tail);
                }
            }
            if flying == 0 {
                if next == count || failure.is_some() {
                    return failure.map_or(Ok(result), Err);
                }
                self.wait(registers, epoch, deadline, 0, |ring| ring.free != 0)?;
                continue;
            }
            self.wait(registers, epoch, deadline, flying, |ring| {
                ring.done & flying != 0
            })?;
            let starved = {
                let mut ring = self.ring.lock();
                if ring.epoch != epoch {
                    return Err(Failure::Reset);
                }
                let finished = ring.done & flying;
                for tag in (0..QUEUE_DEPTH).filter(|tag| finished >> tag & 1 != 0) {
                    result = ring.result[tag];
                    if ring.status[tag] != 0 {
                        failure = Some(Failure::Status(ring.status[tag]));
                    }
                }
                let starved = ring.free == 0;
                ring.done &= !finished;
                ring.free |= finished;
                flying &= !finished;
                starved
            };
            if starved {
                self.wait.wake_all();
            }
        }
    }
}

struct Controller {
    address: pci::Address,
    registers: Registers,
    /// How long the controller may take to start or stop.
    ready_timeout_micros: u64,
    depth: u16,
    admin: Queue,
    queues: Vec<Queue>,
    max_command_bytes: usize,
    /// Whether written data can be lost without a flush.
    volatile_cache: bool,
    /// Counts resets. Changes with `reset` held.
    epoch: AtomicU32,
    resetting: AtomicBool,
    dead: AtomicBool,
    reset: Mutex<()>,
}

impl Controller {
    fn wait_ready(&self, ready: bool) -> Result<(), BlockError> {
        poll_until(self.ready_timeout_micros, 1_000_000, || {
            let status = self.registers.read(REG_CSTS);
            if ready && status & CSTS_FATAL != 0 {
                return Err(BlockError::DeviceFault);
            }
            Ok(((status & CSTS_READY != 0) == ready).then_some(()))
        })
    }

    /// Stop the controller. Afterwards it does not access memory.
    fn stop(&self) -> Result<(), BlockError> {
        let configuration = self.registers.read(REG_CC);
        if configuration & CC_ENABLE != 0 {
            self.registers.write(REG_CC, configuration & !CC_ENABLE);
        }
        self.wait_ready(false)
    }

    /// Start the stopped controller with its admin queue.
    fn start(&self) -> Result<(), BlockError> {
        let size = u32::from(self.depth) - 1;
        self.registers.write(REG_AQA, size << 16 | size);
        // SAFETY: registers within the mapped BAR.
        unsafe {
            write_u64(self.registers.base, REG_ASQ, self.admin.submissions.phys);
            write_u64(self.registers.base, REG_ACQ, self.admin.completions.phys);
        }
        self.registers.write(REG_CC, CC_ENABLE | CC_ENTRY_SIZES);
        self.wait_ready(true)
    }

    fn admin(&self, epoch: u32, command: Command) -> Result<u32, BlockError> {
        self.admin
            .execute(&self.registers, epoch, 1, &|_, _| command)
            .map_err(|failure| {
                kwarn!(
                    "nvme: admin command {:#x} failed: {:?}",
                    command.cdw0 & 0xFF,
                    failure
                );
                BlockError::IoError
            })
    }

    fn identify(&self, nsid: u32, what: u32) -> Result<Vec<u8>, BlockError> {
        let page = self.admin.bounce.lock();
        self.admin(
            self.epoch.load(Ordering::Acquire),
            Command {
                cdw0: u32::from(ADMIN_IDENTIFY),
                nsid,
                prp1: page.phys,
                cdw10: what,
                ..Command::default()
            },
        )?;
        // SAFETY: the page is locked, and the controller is done with it.
        Ok(unsafe { core::slice::from_raw_parts(page.virt() as *const u8, PAGE) }.to_vec())
    }

    /// Ask for `count` I/O queues; returns how many there are.
    fn request_queues(&self, epoch: u32, count: usize) -> Result<usize, BlockError> {
        let wanted = count as u32 - 1;
        let granted = self.admin(
            epoch,
            Command {
                cdw0: u32::from(ADMIN_SET_FEATURES),
                cdw10: FEATURE_NUM_QUEUES,
                cdw11: wanted << 16 | wanted,
                ..Command::default()
            },
        )?;
        Ok(count
            .min((granted & 0xFFFF) as usize + 1)
            .min((granted >> 16) as usize + 1))
    }

    fn create_queue(&self, epoch: u32, queue: &Queue) -> Result<(), BlockError> {
        let qid = u32::from(queue.qid);
        let size = (u32::from(self.depth) - 1) << 16 | qid;
        // Physically contiguous; with a vector, interrupts enabled.
        let flags = queue
            .vector
            .map_or(1, |vector| u32::from(vector) << 16 | 0b11);
        self.admin(
            epoch,
            Command {
                cdw0: u32::from(ADMIN_CREATE_CQ),
                prp1: queue.completions.phys,
                cdw10: size,
                cdw11: flags,
                ..Command::default()
            },
        )?;
        self.admin(
            epoch,
            Command {
                cdw0: u32::from(ADMIN_CREATE_SQ),
                prp1: queue.submissions.phys,
                cdw10: size,
                cdw11: qid << 16 | 1,
                ..Command::default()
            },
        )?;
        Ok(())
    }

    /// Reset the controller because a command of generation `epoch` timed out.
    /// When this returns, the device no longer accesses memory of commands of
    /// that generation.
    fn recover(&self, epoch: u32) {
        let _reset = self.reset.lock();
        if self.epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        kwarn!("nvme: {} timed out, resetting", self.address);
        self.resetting.store(true, Ordering::Release);
        let stopped = self.stop().is_ok();
        if !stopped && let Ok(mut config) = pci::config_for(self.address) {
            // Cut off its access to memory: clear Bus Master Enable.
            if let Ok(command) = config.read_u16(0x04) {
                let _ = config.write_u16(0x04, command & !0x0004);
            }
        }
        let next = epoch.wrapping_add(1);
        self.admin.restart(next);
        self.queues.iter().for_each(|queue| queue.restart(next));
        let restart = || {
            self.start()?;
            if self.request_queues(next, self.queues.len())? < self.queues.len() {
                return Err(BlockError::DeviceFault);
            }
            self.queues
                .iter()
                .try_for_each(|queue| self.create_queue(next, queue))
        };
        if !stopped || restart().is_err() {
            kwarn!("nvme: {} is dead", self.address);
            self.dead.store(true, Ordering::Release);
        }
        self.epoch.store(next, Ordering::Release);
        self.resetting.store(false, Ordering::Release);
    }

    fn queue(&self) -> &Queue {
        let cpu = crate::arch::current_cpu_index().unwrap_or(0);
        &self.queues[cpu % self.queues.len()]
    }

    /// Execute I/O commands; see `Queue::execute`. Repeats them after a reset
    /// and after errors that may be temporary.
    fn submit(
        &self,
        queue: &Queue,
        count: usize,
        build: &dyn Fn(usize, List) -> Command,
    ) -> Result<(), BlockError> {
        let mut retries = 0;
        loop {
            if self.resetting.load(Ordering::Acquire) {
                drop(self.reset.lock());
            }
            let epoch = self.epoch.load(Ordering::Acquire);
            if self.dead.load(Ordering::Acquire) {
                return Err(BlockError::DeviceFault);
            }
            let error = match queue.execute(&self.registers, epoch, count, build) {
                Ok(_) => return Ok(()),
                Err(Failure::Timeout) => {
                    self.recover(epoch);
                    BlockError::Timeout
                }
                Err(Failure::Reset) => {
                    // Whoever noticed the timeout may still be stopping it.
                    drop(self.reset.lock());
                    BlockError::Timeout
                }
                Err(Failure::Status(status)) => {
                    kwarn!(
                        "nvme: {} queue {} status {:#x}",
                        self.address,
                        queue.qid,
                        status
                    );
                    if status & STATUS_DNR != 0 {
                        return Err(BlockError::IoError);
                    }
                    BlockError::IoError
                }
            };
            retries += 1;
            if retries > MAX_RETRIES {
                return Err(error);
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // The queues' memory is freed next.
        let _ = self.stop();
    }
}

pub struct NvmeNamespace {
    info: BlockDeviceInfo,
    controller: Arc<Controller>,
    nsid: u32,
}

/// Memory of a transfer.
#[derive(Clone, Copy)]
enum Memory<'a> {
    /// Physically contiguous, at any multiple of four bytes.
    Contiguous(u64),
    Frames(&'a [u64]),
}

impl NvmeNamespace {
    fn check(&self, lba: u64, bytes: usize) -> Result<(), BlockError> {
        let blocks = (bytes / self.info.block_size) as u64;
        match lba.checked_add(blocks) {
            Some(end) if end <= self.info.total_blocks => Ok(()),
            _ => Err(BlockError::OutOfRange),
        }
    }

    fn check_buffer(&self, lba: u64, count: usize, length: usize) -> Result<usize, BlockError> {
        let bytes = count
            .checked_mul(self.info.block_size)
            .filter(|&bytes| bytes <= length)
            .ok_or(BlockError::InvalidBuffer)?;
        self.check(lba, bytes)?;
        Ok(bytes)
    }

    fn transfer(
        &self,
        queue: &Queue,
        opcode: u8,
        lba: u64,
        memory: Memory<'_>,
        bytes: usize,
    ) -> Result<(), BlockError> {
        let step = self.controller.max_command_bytes;
        self.controller
            .submit(queue, bytes.div_ceil(step), &|index, list| {
                let offset = index * step;
                let length = step.min(bytes - offset);
                let (prp1, prp2) = match memory {
                    Memory::Contiguous(base) => {
                        let start = base + offset as u64;
                        let second = (start / PAGE as u64 + 1) * PAGE as u64;
                        let end = start + length as u64;
                        let pages = end.saturating_sub(second).div_ceil(PAGE as u64) as usize;
                        list.describe(start, (0..pages).map(|page| second + (page * PAGE) as u64))
                    }
                    Memory::Frames(frames) => {
                        let first = offset / PAGE;
                        let frames = &frames[first..first + length / PAGE];
                        list.describe(frames[0], frames[1..].iter().copied())
                    }
                };
                let lba = lba + (offset / self.info.block_size) as u64;
                Command {
                    cdw0: u32::from(opcode),
                    nsid: self.nsid,
                    prp1,
                    prp2,
                    cdw10: lba as u32,
                    cdw11: (lba >> 32) as u32,
                    cdw12: (length / self.info.block_size) as u32 - 1,
                    ..Command::default()
                }
            })
    }
}

/// Physical address of a buffer that the device can access by itself.
fn direct(buffer: *const u8, length: usize) -> Option<u64> {
    let phys = (buffer as u64).checked_sub(pmm::hhdm())?;
    let end = phys.checked_add(length as u64)?;
    let ram = pmm::stats().frames as u64 * PAGE as u64;
    (phys.is_multiple_of(4) && end <= ram).then_some(phys)
}

impl BlockDevice for NvmeNamespace {
    fn info(&self) -> BlockDeviceInfo {
        self.info.clone()
    }

    fn geometry(&self) -> Geometry {
        self.info.geometry()
    }

    fn read_blocks(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        let bytes = self.check_buffer(lba, count, buf.len())?;
        if bytes == 0 {
            return Ok(());
        }
        let queue = self.controller.queue();
        if let Some(phys) = direct(buf.as_mut_ptr(), bytes) {
            return self.transfer(queue, IO_READ, lba, Memory::Contiguous(phys), bytes);
        }
        let bounce = queue.bounce.lock();
        for (index, part) in buf[..bytes].chunks_mut(BOUNCE_BYTES).enumerate() {
            let lba = lba + (index * BOUNCE_BYTES / self.info.block_size) as u64;
            let memory = Memory::Contiguous(bounce.phys);
            self.transfer(queue, IO_READ, lba, memory, part.len())?;
            // SAFETY: the locked bounce buffer is at least that large, and the
            // device is done with it.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    bounce.virt() as *const u8,
                    part.as_mut_ptr(),
                    part.len(),
                )
            };
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        let bytes = self.check_buffer(lba, count, buf.len())?;
        if bytes == 0 {
            return Ok(());
        }
        let queue = self.controller.queue();
        if let Some(phys) = direct(buf.as_ptr(), bytes) {
            return self.transfer(queue, IO_WRITE, lba, Memory::Contiguous(phys), bytes);
        }
        let bounce = queue.bounce.lock();
        for (index, part) in buf[..bytes].chunks(BOUNCE_BYTES).enumerate() {
            // SAFETY: the locked bounce buffer is at least that large, and the
            // device does not use it now.
            unsafe {
                core::ptr::copy_nonoverlapping(part.as_ptr(), bounce.virt() as *mut u8, part.len())
            };
            let lba = lba + (index * BOUNCE_BYTES / self.info.block_size) as u64;
            let memory = Memory::Contiguous(bounce.phys);
            self.transfer(queue, IO_WRITE, lba, memory, part.len())?;
        }
        Ok(())
    }

    fn read_frames(&self, lba: u64, frames: &[u64]) -> Result<(), BlockError> {
        let bytes = frames.len() * PAGE;
        self.check(lba, bytes)?;
        let queue = self.controller.queue();
        self.transfer(queue, IO_READ, lba, Memory::Frames(frames), bytes)
    }

    fn write_frames(&self, lba: u64, frames: &[u64]) -> Result<(), BlockError> {
        let bytes = frames.len() * PAGE;
        self.check(lba, bytes)?;
        let queue = self.controller.queue();
        self.transfer(queue, IO_WRITE, lba, Memory::Frames(frames), bytes)
    }

    fn flush(&self) -> Result<(), BlockError> {
        if !self.controller.volatile_cache {
            return Ok(());
        }
        self.controller
            .submit(self.controller.queue(), 1, &|_, _| Command {
                cdw0: u32::from(IO_FLUSH),
                nsid: self.nsid,
                ..Command::default()
            })
    }
}

/// # Safety
/// `offset` lies in the register block mapped at `mmio`.
#[inline]
unsafe fn read_u32(mmio: usize, offset: usize) -> u32 {
    // SAFETY: the caller's contract.
    unsafe { ((mmio + offset) as *const u32).read_volatile() }
}

/// # Safety
/// `offset` lies in the register block mapped at `mmio`.
#[inline]
unsafe fn write_u32(mmio: usize, offset: usize, val: u32) {
    // SAFETY: the caller's contract.
    unsafe { ((mmio + offset) as *mut u32).write_volatile(val) }
}

/// # Safety
/// `offset` lies in the register block mapped at `mmio`.
#[inline]
unsafe fn write_u64(mmio: usize, offset: usize, val: u64) {
    // SAFETY: the caller's contract.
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

    crate::device::pci_irq(dev.address, messages.first().map(|m| u32::from(m.vector)));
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
    let Ok(mmio) = vmm::map_device_range(bar0_phys, BAR0_MAP_SIZE) else {
        kwarn!("nvme: failed to map BAR0 at {:#x}", bar0_phys);
        return None;
    };
    let mut registers = Registers {
        base: mmio as usize,
        doorbell_stride: 4,
    };

    let cap = u64::from(registers.read(REG_CAP)) | u64::from(registers.read(REG_CAP + 4)) << 32;
    registers.doorbell_stride = 4 << (cap >> 32 & 0xF);
    if cap >> 48 & 0xF != 0 {
        kwarn!("nvme: controller requires minimum page size > 4 KiB");
        return None;
    }
    let depth = QUEUE_DEPTH.min((cap & 0xFFFF) as usize + 1).max(2) as u16;
    let max_queues =
        ((BAR0_MAP_SIZE - REG_DOORBELLS) / (2 * registers.doorbell_stride)).saturating_sub(1);
    let version = registers.read(REG_VS);

    let mut controller = Controller {
        address: dev.address,
        registers,
        ready_timeout_micros: (cap >> 24 & 0xFF).max(1) * 500_000,
        depth,
        admin: Queue::new(0, depth)?,
        queues: Vec::new(),
        max_command_bytes: PAGE,
        volatile_cache: true,
        epoch: AtomicU32::new(0),
        resetting: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        reset: Mutex::new(()),
    };
    // No pin interrupts: completions are polled until MSI-X is set up.
    registers.write(REG_INTMS, u32::MAX);
    if let Err(error) = controller.stop().and_then(|()| controller.start()) {
        kwarn!("nvme: {} does not start: {:?}", dev.address, error);
        return None;
    }

    let identity = controller.identify(0, 1).ok()?;
    let text = |range: core::ops::Range<usize>| {
        String::from(core::str::from_utf8(&identity[range]).unwrap_or("").trim())
    };
    let serial = text(4..24);
    let model = Some(text(24..64))
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| String::from("NVMe SSD"));
    let limit = match identity[77] {
        0 => usize::MAX,
        shift => PAGE.checked_shl(u32::from(shift)).unwrap_or(usize::MAX),
    };
    controller.max_command_bytes = limit.min(MAX_COMMAND_PAGES * PAGE);
    controller.volatile_cache = identity[525] & 1 != 0;
    let namespace_count = u32::from_le_bytes(identity[516..520].try_into().ok()?);

    let wanted = boot::cpu_count().min(MAX_IO_QUEUES).min(max_queues).max(1);
    let count = controller.request_queues(0, wanted).unwrap_or(1);

    // Vector 0 belongs to the admin queue, which is polled this early; queues
    // without a vector of their own share it.
    let vectors = setup_msix(dev, 1 + count);
    for qid in 1..=count {
        let mut queue = Queue::new(qid as u16, depth)?;
        if let Some(vectors) = &vectors {
            let entry = if qid < vectors.len() { qid } else { 0 };
            #[cfg(target_arch = "x86_64")]
            ROUTES
                .write()
                .push((u32::from(vectors[entry]), queue.wait.clone()));
            queue.vector = Some(entry as u16);
        }
        if controller.create_queue(0, &queue).is_err() {
            break;
        }
        controller.queues.push(queue);
    }
    if controller.queues.is_empty() {
        return None;
    }

    kinfo!(
        "nvme: nvme{} {} {:04x}:{:04x} '{}' serial='{}' version={}.{}.{} namespaces={} queues={} irq={}",
        ctrl_index,
        dev.address,
        dev.vendor_id,
        dev.device_id,
        model,
        serial,
        version >> 16,
        (version >> 8) & 0xFF,
        version & 0xFF,
        namespace_count,
        controller.queues.len(),
        if vectors.is_some() { "msix" } else { "poll" }
    );

    let controller = Arc::new(controller);
    let mut namespaces: Vec<Arc<dyn BlockDevice>> = Vec::new();
    for nsid in 1..=namespace_count.min(16) {
        let Ok(identity) = controller.identify(nsid, 0) else {
            continue;
        };
        let total_blocks = u64::from_le_bytes(identity[0..8].try_into().ok()?);
        if total_blocks == 0 {
            continue;
        }
        let format = usize::from(identity[26] & 0x0F);
        let shift = identity[128 + format * 4 + 2];
        if !(9..=12).contains(&shift) {
            kwarn!("nvme: namespace {} has unsupported block size", nsid);
            continue;
        }
        let block_size = 1usize << shift;
        let name = format!("nvme{}n{}", ctrl_index, nsid);
        kinfo!(
            "nvme: namespace {} ({} MiB, {} blocks @ {} B)",
            name,
            (total_blocks * block_size as u64) / (1024 * 1024),
            total_blocks,
            block_size
        );
        namespaces.push(Arc::new(NvmeNamespace {
            info: BlockDeviceInfo {
                name,
                model: model.clone(),
                serial: serial.clone(),
                kind: BlockDeviceKind::Nvme,
                block_size,
                total_blocks,
                read_only: false,
                removable: false,
            },
            controller: controller.clone(),
            nsid,
        }));
    }
    Some(namespaces)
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
            crate::device::pci_bind(dev.address, "nvme");
            ctrl_index += 1;
            found.append(&mut namespaces);
        }
    }

    found
}

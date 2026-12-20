/*
 *
 *       src/ipc/io_uring.rs
 *       Linux ABI io_uring asynchronous I/O ring subsystem
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux ABI `io_uring` implementation (`io_uring_setup`, `io_uring_enter`,
//! `io_uring_register`), modeled on `include/uapi/linux/io_uring.h` and
//! `io_uring/io_uring.c`.
//!
//! Features:
//! - Contiguous PMM-backed shared SQ/CQ ring (`IORING_FEAT_SINGLE_MMAP`) and
//!   SQE array exposed to userspace via `Inode::mmap` / `Inode::mmap_page`.
//! - `IORING_FEAT_NODROP` CQ overflow queue so completions are never lost.
//! - Synchronous & asynchronous opcodes: `NOP`, `READV`, `WRITEV`, `FSYNC`,
//!   `POLL_ADD`, `POLL_REMOVE`, `TIMEOUT`, `ACCEPT`, `CONNECT`, `OPENAT`,
//!   `CLOSE`, `READ`, `WRITE`, `SEND`, `RECV`.
//! - `IOSQE_IO_LINK` / `IOSQE_IO_HARDLINK` chaining, `IOSQE_FIXED_FILE`,
//!   registered files/buffers/eventfd, and `IORING_REGISTER_PROBE`.

use crate::{
    ipc::{
        EventFd,
        pollwait::{PollSources, PollWait},
        unix,
    },
    mm::pmm,
    net::{
        ipv4::raw::RawSocket, ipv6::raw::Raw6Socket, socket::InetSocket, tcp::TcpSocket,
        udp::UdpSocket,
    },
    sched::WaitQueue,
    sync::SpinLock,
    user::{UserAddressSpace, uaccess},
    vfs::{self, FdEntry, Inode, InodeKind, OpenFile, Stat, VfsError, abi},
};
use alloc::{
    collections::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

// ---- Linux UAPI constants (include/uapi/linux/io_uring.h) -----------------

/// `mmap(2)` magic offsets for mapping rings and SQEs.
pub const IORING_OFF_SQ_RING: u64 = 0;
pub const IORING_OFF_CQ_RING: u64 = 0x0800_0000;
pub const IORING_OFF_SQES: u64 = 0x1000_0000;

/// Setup flags (`io_uring_params.flags`).
pub const IORING_SETUP_IOPOLL: u32 = 1 << 0;
pub const IORING_SETUP_SQPOLL: u32 = 1 << 1;
pub const IORING_SETUP_SQ_AFF: u32 = 1 << 2;
pub const IORING_SETUP_CQSIZE: u32 = 1 << 3;
pub const IORING_SETUP_CLAMP: u32 = 1 << 4;
pub const IORING_SETUP_ATTACH_WQ: u32 = 1 << 5;
pub const IORING_SETUP_R_DISABLED: u32 = 1 << 6;
pub const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;

/// Feature flags (`io_uring_params.features`).
pub const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;
pub const IORING_FEAT_NODROP: u32 = 1 << 1;
pub const IORING_FEAT_SUBMIT_STABLE: u32 = 1 << 2;
pub const IORING_FEAT_RW_CUR_POS: u32 = 1 << 3;
pub const IORING_FEAT_CUR_PERSONALITY: u32 = 1 << 4;
pub const IORING_FEAT_FAST_POLL: u32 = 1 << 5;
pub const IORING_FEAT_POLL_32BITS: u32 = 1 << 6;

/// `io_uring_enter` flags.
pub const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
pub const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;
pub const IORING_ENTER_SQ_WAIT: u32 = 1 << 2;
pub const IORING_ENTER_EXT_ARG: u32 = 1 << 3;

/// SQ ring flags.
pub const IORING_SQ_NEED_WAKEUP: u32 = 1 << 0;
pub const IORING_SQ_CQ_OVERFLOW: u32 = 1 << 1;

/// SQE flags (`io_uring_sqe.flags`).
pub const IOSQE_FIXED_FILE: u8 = 1 << 0;
pub const IOSQE_IO_DRAIN: u8 = 1 << 1;
pub const IOSQE_IO_LINK: u8 = 1 << 2;
pub const IOSQE_IO_HARDLINK: u8 = 1 << 3;
pub const IOSQE_ASYNC: u8 = 1 << 4;

/// CQE flags (`io_uring_cqe.flags`).
pub const IORING_CQE_F_MORE: u32 = 1 << 1;

/// `IORING_OP_TIMEOUT` flags.
pub const IORING_TIMEOUT_ABS: u32 = 1 << 0;
pub const IORING_TIMEOUT_BOOTTIME: u32 = 1 << 2;
pub const IORING_TIMEOUT_REALTIME: u32 = 1 << 3;

/// `IORING_OP_POLL_ADD` flags (in `sqe.len`).
pub const IORING_POLL_ADD_MULTI: u32 = 1 << 0;

/// `IORING_OP_FSYNC` flags.
pub const IORING_FSYNC_DATASYNC: u32 = 1 << 0;

/// Supported `io_uring` SQE opcodes.
pub const IORING_OP_NOP: u8 = 0;
pub const IORING_OP_READV: u8 = 1;
pub const IORING_OP_WRITEV: u8 = 2;
pub const IORING_OP_FSYNC: u8 = 3;
pub const IORING_OP_POLL_ADD: u8 = 6;
pub const IORING_OP_POLL_REMOVE: u8 = 7;
pub const IORING_OP_TIMEOUT: u8 = 11;
pub const IORING_OP_ACCEPT: u8 = 13;
pub const IORING_OP_CONNECT: u8 = 16;
pub const IORING_OP_OPENAT: u8 = 18;
pub const IORING_OP_CLOSE: u8 = 19;
pub const IORING_OP_READ: u8 = 22;
pub const IORING_OP_WRITE: u8 = 23;
pub const IORING_OP_SEND: u8 = 26;
pub const IORING_OP_RECV: u8 = 27;
pub const IORING_OP_LAST: u8 = 28;

/// `io_uring_register` opcodes.
pub const IORING_REGISTER_BUFFERS: u32 = 0;
pub const IORING_UNREGISTER_BUFFERS: u32 = 1;
pub const IORING_REGISTER_FILES: u32 = 2;
pub const IORING_UNREGISTER_FILES: u32 = 3;
pub const IORING_REGISTER_EVENTFD: u32 = 4;
pub const IORING_UNREGISTER_EVENTFD: u32 = 5;
pub const IORING_REGISTER_PROBE: u32 = 8;

pub const IO_URING_OP_SUPPORTED: u16 = 1 << 0;

// Linux errno values not exported by `vfs::abi`.
const ETIME: i64 = 62;
const ECANCELED: i64 = 125;

const MAX_SQ_ENTRIES: u32 = 4096;
const MAX_CQ_ENTRIES: u32 = 8192;
const MAX_IO_BYTES: usize = 1024 * 1024;
const MAX_IOV_COUNT: usize = 1024;
const MAX_REGISTERED_FILES: usize = 4096;
const MAX_REGISTERED_BUFFERS: usize = 1024;

// Shared ring header byte offsets inside `rings_phys`.
const RING_OFF_SQ_HEAD: usize = 0;
const RING_OFF_SQ_TAIL: usize = 4;
const RING_OFF_SQ_MASK: usize = 8;
const RING_OFF_SQ_ENTRIES: usize = 12;
const RING_OFF_SQ_FLAGS: usize = 16;
const RING_OFF_SQ_DROPPED: usize = 20;
const RING_OFF_CQ_HEAD: usize = 24;
const RING_OFF_CQ_TAIL: usize = 28;
const RING_OFF_CQ_MASK: usize = 32;
const RING_OFF_CQ_ENTRIES: usize = 36;
const RING_OFF_CQ_OVERFLOW: usize = 40;
const RING_OFF_CQ_FLAGS: usize = 44;
const RING_OFF_CQES: usize = 64;

/// Tracks total PMM pages currently held by live `IoUringInode` instances.
static ACTIVE_RING_PAGES: AtomicUsize = AtomicUsize::new(0);

// ---- Linux UAPI structures ------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoSqringOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub flags: u32,
    pub dropped: u32,
    pub array: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoCqringOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub overflow: u32,
    pub cqes: u32,
    pub flags: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoUringParams {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: IoSqringOffsets,
    pub cq_off: IoCqringOffsets,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoUringSqe {
    pub opcode: u8,
    pub flags: u8,
    pub ioprio: u16,
    pub fd: i32,
    pub off: u64,
    pub addr: u64,
    pub len: u32,
    pub op_flags: u32,
    pub user_data: u64,
    pub buf_index: u16,
    pub personality: u16,
    pub splice_fd_in: i32,
    pub addr3: u64,
    pub __pad2: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoUringCqe {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoUringProbeHeader {
    pub last_op: u8,
    pub ops_len: u8,
    pub resv: u16,
    pub resv2: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IoUringProbeOp {
    pub op: u8,
    pub resv: u8,
    pub flags: u16,
    pub resv2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct KernelTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct IoUringGeteventsArg {
    sigmask: u64,
    sigmask_sz: u32,
    pad: u32,
    ts: u64,
}

// Compile-time Linux ABI layout assertions
const _: () = assert!(core::mem::size_of::<IoSqringOffsets>() == 40);
const _: () = assert!(core::mem::size_of::<IoCqringOffsets>() == 40);
const _: () = assert!(core::mem::size_of::<IoUringParams>() == 120);
const _: () = assert!(core::mem::size_of::<IoUringSqe>() == 64);
const _: () = assert!(core::mem::size_of::<IoUringCqe>() == 16);
const _: () = assert!(core::mem::size_of::<IoUringProbeHeader>() == 16);
const _: () = assert!(core::mem::size_of::<IoUringProbeOp>() == 8);
const _: () = assert!(core::mem::size_of::<KernelTimespec>() == 16);
const _: () = assert!(core::mem::size_of::<IoUringGeteventsArg>() == 24);

// SAFETY: all fields in each struct are primitive integers with zero uninitialized padding.
unsafe impl uaccess::UserPod for IoSqringOffsets {}
unsafe impl uaccess::UserPod for IoCqringOffsets {}
unsafe impl uaccess::UserPod for IoUringParams {}
unsafe impl uaccess::UserPod for IoUringProbeHeader {}
unsafe impl uaccess::UserPod for IoUringProbeOp {}
unsafe impl uaccess::UserPod for KernelTimespec {}
unsafe impl uaccess::UserPod for IoUringGeteventsArg {}

fn is_op_supported(op: u8) -> bool {
    matches!(
        op,
        IORING_OP_NOP
            | IORING_OP_READV
            | IORING_OP_WRITEV
            | IORING_OP_FSYNC
            | IORING_OP_POLL_ADD
            | IORING_OP_POLL_REMOVE
            | IORING_OP_TIMEOUT
            | IORING_OP_ACCEPT
            | IORING_OP_CONNECT
            | IORING_OP_OPENAT
            | IORING_OP_CLOSE
            | IORING_OP_READ
            | IORING_OP_WRITE
            | IORING_OP_SEND
            | IORING_OP_RECV
    )
}

// ---- Core `IoUringInode` ring & async request state -----------------------

struct PendingPoll {
    user_data: u64,
    file: Arc<OpenFile>,
    events: u32,
    multishot: bool,
}

struct PendingTimeout {
    user_data: u64,
    deadline_us: u64,
    target_completions: Option<u64>,
}

struct RingResources {
    registered_files: Option<Vec<Option<Arc<OpenFile>>>>,
    registered_buffers: Option<Vec<abi::IoVec>>,
    eventfd: Option<Arc<OpenFile>>,
}

struct AsyncState {
    polls: Vec<PendingPoll>,
    timeouts: Vec<PendingTimeout>,
}

pub struct IoUringInode {
    ino: u64,
    sq_entries: u32,
    cq_entries: u32,
    sq_mask: u32,
    cq_mask: u32,
    sq_array_offset: usize,
    rings_phys: u64,
    rings_virt: usize,
    rings_pages: usize,
    sqes_phys: u64,
    sqes_virt: usize,
    sqes_pages: usize,
    self_ref: SpinLock<Weak<IoUringInode>>,
    sq_lock: SpinLock<()>,
    cq_lock: SpinLock<VecDeque<IoUringCqe>>,
    total_completions: AtomicU64,
    cq_wait: WaitQueue,
    resources: SpinLock<RingResources>,
    async_ops: SpinLock<AsyncState>,
}

// SAFETY: `rings_virt` and `sqes_virt` are permanent HHDM mappings of PMM pages
// owned by `IoUringInode` until `Drop`; shared ring mutations use atomics/locks.
unsafe impl Send for IoUringInode {}
unsafe impl Sync for IoUringInode {}

impl Drop for IoUringInode {
    fn drop(&mut self) {
        let _ = pmm::free(self.rings_phys, self.rings_pages);
        let _ = pmm::free(self.sqes_phys, self.sqes_pages);
        ACTIVE_RING_PAGES.fetch_sub(self.rings_pages + self.sqes_pages, Ordering::AcqRel);
    }
}

impl IoUringInode {
    fn create(sq_entries: u32, cq_entries: u32) -> Result<Arc<Self>, VfsError> {
        let sq_array_offset =
            RING_OFF_CQES + (cq_entries as usize) * core::mem::size_of::<IoUringCqe>();
        let rings_bytes = sq_array_offset + (sq_entries as usize) * core::mem::size_of::<u32>();
        let rings_pages = rings_bytes.div_ceil(4096);
        let sqes_bytes = (sq_entries as usize) * core::mem::size_of::<IoUringSqe>();
        let sqes_pages = sqes_bytes.div_ceil(4096);

        let rings_phys = pmm::alloc(rings_pages).ok_or(VfsError::NoMemory)?;
        let Some(sqes_phys) = pmm::alloc(sqes_pages) else {
            let _ = pmm::free(rings_phys, rings_pages);
            return Err(VfsError::NoMemory);
        };
        let rings_virt = pmm::phys_to_virt(rings_phys);
        let sqes_virt = pmm::phys_to_virt(sqes_phys);

        // SAFETY: freshly allocated, exclusively owned PMM pages.
        unsafe {
            core::ptr::write_bytes(rings_virt as *mut u8, 0, rings_pages * 4096);
            core::ptr::write_bytes(sqes_virt as *mut u8, 0, sqes_pages * 4096);
            ((rings_virt + RING_OFF_SQ_MASK) as *mut u32).write_volatile(sq_entries - 1);
            ((rings_virt + RING_OFF_SQ_ENTRIES) as *mut u32).write_volatile(sq_entries);
            ((rings_virt + RING_OFF_CQ_MASK) as *mut u32).write_volatile(cq_entries - 1);
            ((rings_virt + RING_OFF_CQ_ENTRIES) as *mut u32).write_volatile(cq_entries);
        }

        ACTIVE_RING_PAGES.fetch_add(rings_pages + sqes_pages, Ordering::AcqRel);

        let inode = Arc::new(Self {
            ino: vfs::tree::ino(),
            sq_entries,
            cq_entries,
            sq_mask: sq_entries - 1,
            cq_mask: cq_entries - 1,
            sq_array_offset,
            rings_phys,
            rings_virt,
            rings_pages,
            sqes_phys,
            sqes_virt,
            sqes_pages,
            self_ref: SpinLock::new(Weak::new()),
            sq_lock: SpinLock::new(()),
            cq_lock: SpinLock::new(VecDeque::new()),
            total_completions: AtomicU64::new(0),
            cq_wait: WaitQueue::new(),
            resources: SpinLock::new(RingResources {
                registered_files: None,
                registered_buffers: None,
                eventfd: None,
            }),
            async_ops: SpinLock::new(AsyncState {
                polls: Vec::new(),
                timeouts: Vec::new(),
            }),
        });
        *inode.self_ref.lock() = Arc::downgrade(&inode);
        Ok(inode)
    }

    #[inline]
    fn ring_atomic_u32(&self, offset: usize) -> &AtomicU32 {
        // SAFETY: `offset` is 4-byte aligned inside the owned `rings_virt` header page.
        unsafe { &*((self.rings_virt + offset) as *const AtomicU32) }
    }

    #[inline]
    fn read_sq_array(&self, idx: u32) -> u32 {
        let slot = (idx & self.sq_mask) as usize;
        // SAFETY: `slot < self.sq_entries`, within allocated `rings_virt`.
        unsafe {
            ((self.rings_virt + self.sq_array_offset) as *const u32)
                .add(slot)
                .read_volatile()
        }
    }

    #[inline]
    fn read_sqe(&self, sqe_idx: u32) -> Option<IoUringSqe> {
        if sqe_idx >= self.sq_entries {
            return None;
        }
        // SAFETY: `sqe_idx < self.sq_entries`, within allocated `sqes_virt`.
        Some(unsafe {
            (self.sqes_virt as *const IoUringSqe)
                .add(sqe_idx as usize)
                .read_volatile()
        })
    }

    #[inline]
    fn write_cqe_slot(&self, tail: u32, cqe: IoUringCqe) {
        let slot = (tail & self.cq_mask) as usize;
        // SAFETY: `slot < self.cq_entries`, within allocated `rings_virt`.
        unsafe {
            ((self.rings_virt + RING_OFF_CQES) as *mut IoUringCqe)
                .add(slot)
                .write_volatile(cqe);
        }
    }

    fn flush_overflow_locked(&self, overflow: &mut VecDeque<IoUringCqe>) {
        let cq_head = self
            .ring_atomic_u32(RING_OFF_CQ_HEAD)
            .load(Ordering::Acquire);
        let mut cq_tail = self
            .ring_atomic_u32(RING_OFF_CQ_TAIL)
            .load(Ordering::Relaxed);
        while let Some(cqe) = overflow.front().copied() {
            if cq_tail.wrapping_sub(cq_head) >= self.cq_entries {
                break;
            }
            overflow.pop_front();
            self.write_cqe_slot(cq_tail, cqe);
            cq_tail = cq_tail.wrapping_add(1);
        }
        self.ring_atomic_u32(RING_OFF_CQ_TAIL)
            .store(cq_tail, Ordering::Release);
        if overflow.is_empty() {
            self.ring_atomic_u32(RING_OFF_SQ_FLAGS)
                .fetch_and(!IORING_SQ_CQ_OVERFLOW, Ordering::Release);
        }
    }

    fn flush_overflow(&self) {
        let mut overflow = self.cq_lock.lock();
        if !overflow.is_empty() {
            self.flush_overflow_locked(&mut overflow);
        }
    }

    fn post_cqe(&self, user_data: u64, res: i32, flags: u32) {
        let cqe = IoUringCqe {
            user_data,
            res,
            flags,
        };
        {
            let mut overflow = self.cq_lock.lock();
            if !overflow.is_empty() {
                self.flush_overflow_locked(&mut overflow);
            }
            let cq_head = self
                .ring_atomic_u32(RING_OFF_CQ_HEAD)
                .load(Ordering::Acquire);
            let cq_tail = self
                .ring_atomic_u32(RING_OFF_CQ_TAIL)
                .load(Ordering::Relaxed);
            if overflow.is_empty() && cq_tail.wrapping_sub(cq_head) < self.cq_entries {
                self.write_cqe_slot(cq_tail, cqe);
                self.ring_atomic_u32(RING_OFF_CQ_TAIL)
                    .store(cq_tail.wrapping_add(1), Ordering::Release);
            } else {
                overflow.push_back(cqe);
                self.ring_atomic_u32(RING_OFF_CQ_OVERFLOW)
                    .fetch_add(1, Ordering::Relaxed);
                self.ring_atomic_u32(RING_OFF_SQ_FLAGS)
                    .fetch_or(IORING_SQ_CQ_OVERFLOW, Ordering::Release);
            }
        }
        self.total_completions.fetch_add(1, Ordering::Release);
        self.cq_wait.wake_all();
        crate::ipc::wake_object(self as *const Self);

        let efd = self.resources.lock().eventfd.clone();
        if let Some(efd) = efd
            && (efd.inode.poll() & unix::POLLOUT) != 0
        {
            let _ = efd.inode.write_at(0, &1u64.to_le_bytes());
        }
    }

    /// Number of unconsumed CQEs currently visible in the CQ ring.
    pub fn cq_ready(&self) -> u32 {
        self.flush_overflow();
        let head = self
            .ring_atomic_u32(RING_OFF_CQ_HEAD)
            .load(Ordering::Acquire);
        let tail = self
            .ring_atomic_u32(RING_OFF_CQ_TAIL)
            .load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    fn sq_has_space(&self) -> bool {
        let head = self
            .ring_atomic_u32(RING_OFF_SQ_HEAD)
            .load(Ordering::Acquire);
        let tail = self
            .ring_atomic_u32(RING_OFF_SQ_TAIL)
            .load(Ordering::Acquire);
        tail.wrapping_sub(head) < self.sq_entries
    }

    /// Resolve a physical frame for a ring or SQE `mmap` offset.
    pub fn phys_for_offset(&self, offset: u64, page_idx: usize) -> Option<u64> {
        let byte_off = offset.checked_add((page_idx as u64).checked_mul(4096)?)?;
        if byte_off >= IORING_OFF_SQES {
            let rel = byte_off - IORING_OFF_SQES;
            let idx = (rel / 4096) as usize;
            if rel & 4095 == 0 && idx < self.sqes_pages {
                return Some(self.sqes_phys + (idx as u64) * 4096);
            }
            None
        } else if byte_off >= IORING_OFF_CQ_RING {
            let rel = byte_off - IORING_OFF_CQ_RING;
            let idx = (rel / 4096) as usize;
            if rel & 4095 == 0 && idx < self.rings_pages {
                return Some(self.rings_phys + (idx as u64) * 4096);
            }
            None
        } else {
            let idx = (byte_off / 4096) as usize;
            if byte_off & 4095 == 0 && idx < self.rings_pages {
                return Some(self.rings_phys + (idx as u64) * 4096);
            }
            None
        }
    }

    /// Check all armed asynchronous `POLL_ADD` and `TIMEOUT` operations and post
    /// CQEs for any that have become ready or expired.
    fn poll_pending(&self) -> usize {
        let mut completed: Vec<(u64, i32, u32)> = Vec::new();
        {
            let mut async_ops = self.async_ops.lock();
            let mut idx = 0usize;
            while idx < async_ops.polls.len() {
                let mask = async_ops.polls[idx].events | unix::POLLERR | unix::POLLHUP;
                let revents = async_ops.polls[idx].file.inode.poll() & mask;
                if revents != 0 {
                    let user_data = async_ops.polls[idx].user_data;
                    let multishot = async_ops.polls[idx].multishot;
                    let flags = if multishot { IORING_CQE_F_MORE } else { 0 };
                    completed.push((user_data, revents as i32, flags));
                    if !multishot {
                        async_ops.polls.remove(idx);
                        continue;
                    }
                }
                idx += 1;
            }
        }
        for (user_data, res, flags) in &completed {
            self.post_cqe(*user_data, *res, *flags);
        }

        let mut timeout_done: Vec<(u64, i32)> = Vec::new();
        {
            let now = crate::time::uptime_micros();
            let done_total = self.total_completions.load(Ordering::Acquire);
            let mut async_ops = self.async_ops.lock();
            let mut idx = 0usize;
            while idx < async_ops.timeouts.len() {
                let t = &async_ops.timeouts[idx];
                if t.target_completions
                    .is_some_and(|target| done_total >= target)
                {
                    timeout_done.push((t.user_data, 0));
                    async_ops.timeouts.remove(idx);
                } else if now >= t.deadline_us {
                    timeout_done.push((t.user_data, -(ETIME as i32)));
                    async_ops.timeouts.remove(idx);
                } else {
                    idx += 1;
                }
            }
        }
        for (user_data, res) in &timeout_done {
            self.post_cqe(*user_data, *res, 0);
        }

        completed.len() + timeout_done.len()
    }

    fn gather_poll_sources(&self, sources: &mut PollSources) {
        sources.object(self as *const Self);
        let async_ops = self.async_ops.lock();
        for poll in &async_ops.polls {
            poll.file.inode.poll_sources(sources);
        }
        for timeout in &async_ops.timeouts {
            sources.expire_at(timeout.deadline_us);
        }
    }

    fn has_pending_timers(&self) -> bool {
        !self.async_ops.lock().timeouts.is_empty()
    }

    /// Compute poll readiness mask for this `io_uring` fd.
    pub fn poll_readiness(&self) -> u32 {
        self.poll_pending();
        let mut events = 0u32;
        if self.cq_ready() > 0 {
            events |= unix::POLLIN;
        }
        if self.sq_has_space() {
            events |= unix::POLLOUT;
        }
        events
    }

    fn resolve_file(&self, fd: i32, fixed: bool) -> Result<Arc<OpenFile>, VfsError> {
        if fd < 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        if fixed {
            let res = self.resources.lock();
            let files = res
                .registered_files
                .as_ref()
                .ok_or(VfsError::BadFileDescriptor)?;
            files
                .get(fd as usize)
                .and_then(|slot| slot.clone())
                .ok_or(VfsError::BadFileDescriptor)
        } else {
            vfs::current_fd_table()
                .lock()
                .get(fd as usize)
                .map(|entry| entry.file)
                .ok_or(VfsError::BadFileDescriptor)
        }
    }

    fn execute_read_one(
        file: &OpenFile,
        user_buf: u64,
        count: usize,
        off: u64,
    ) -> Result<usize, VfsError> {
        if count == 0 {
            return Ok(0);
        }
        if user_buf == 0 {
            return Err(VfsError::Fault);
        }
        let meta = file.inode.metadata()?;
        let non_seekable = matches!(
            meta.kind,
            InodeKind::Fifo | InodeKind::Socket | InodeKind::CharDevice
        );
        if non_seekable && off != 0 && off != u64::MAX {
            return Err(VfsError::IllegalSeek);
        }

        let want = count.min(MAX_IO_BYTES);
        uaccess::check(user_buf, want, true)?;
        let mut kbuf = vec![0u8; want];
        let n = if non_seekable || off == u64::MAX {
            file.read(&mut kbuf)?
        } else {
            file.pread(off, &mut kbuf)?
        };
        uaccess::write(user_buf, &kbuf[..n])?;
        Ok(n)
    }

    fn execute_write_one(
        file: &OpenFile,
        user_buf: u64,
        count: usize,
        off: u64,
    ) -> Result<usize, VfsError> {
        if count == 0 {
            return Ok(0);
        }
        if user_buf == 0 {
            return Err(VfsError::Fault);
        }
        let meta = file.inode.metadata()?;
        let non_seekable = matches!(
            meta.kind,
            InodeKind::Fifo | InodeKind::Socket | InodeKind::CharDevice
        );
        if non_seekable && off != 0 && off != u64::MAX {
            return Err(VfsError::IllegalSeek);
        }

        let want = count.min(MAX_IO_BYTES);
        let mut kbuf = vec![0u8; want];
        uaccess::read(user_buf, &mut kbuf)?;
        if non_seekable || off == u64::MAX {
            file.write(&kbuf)
        } else {
            file.pwrite(off, &kbuf)
        }
    }

    fn execute_readv(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        let file = match self.resolve_file(sqe.fd, fixed) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        let iovcnt = sqe.len as usize;
        if iovcnt > MAX_IOV_COUNT {
            return -(abi::EINVAL as i32);
        }
        if iovcnt == 0 {
            return 0;
        }
        if sqe.addr == 0 {
            return -(abi::EFAULT as i32);
        }
        let mut total = 0usize;
        let mut cur_off = sqe.off;
        for i in 0..iovcnt {
            let Some(iov_addr) = sqe
                .addr
                .checked_add((i * core::mem::size_of::<abi::IoVec>()) as u64)
            else {
                return if total > 0 {
                    total as i32
                } else {
                    -(abi::EFAULT as i32)
                };
            };
            let iov = match uaccess::read_value::<abi::IoVec>(iov_addr) {
                Ok(v) => v,
                Err(e) => {
                    return if total > 0 {
                        total as i32
                    } else {
                        e.to_errno() as i32
                    };
                }
            };
            if iov.iov_len == 0 {
                continue;
            }
            let len = (iov.iov_len as usize).min(MAX_IO_BYTES.saturating_sub(total));
            match Self::execute_read_one(&file, iov.iov_base, len, cur_off) {
                Ok(n) => {
                    total += n;
                    if cur_off != u64::MAX && cur_off != 0 {
                        cur_off = cur_off.saturating_add(n as u64);
                    } else if cur_off == 0
                        && file.inode.metadata().is_ok_and(|m| {
                            matches!(m.kind, InodeKind::Regular | InodeKind::BlockDevice)
                        })
                    {
                        cur_off = cur_off.saturating_add(n as u64);
                    }
                    if n < len {
                        break;
                    }
                }
                Err(e) => {
                    return if total > 0 {
                        total as i32
                    } else {
                        e.to_errno() as i32
                    };
                }
            }
        }
        total as i32
    }

    fn execute_writev(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        let file = match self.resolve_file(sqe.fd, fixed) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        let iovcnt = sqe.len as usize;
        if iovcnt > MAX_IOV_COUNT {
            return -(abi::EINVAL as i32);
        }
        if iovcnt == 0 {
            return 0;
        }
        if sqe.addr == 0 {
            return -(abi::EFAULT as i32);
        }
        let mut total = 0usize;
        let mut cur_off = sqe.off;
        for i in 0..iovcnt {
            let Some(iov_addr) = sqe
                .addr
                .checked_add((i * core::mem::size_of::<abi::IoVec>()) as u64)
            else {
                return if total > 0 {
                    total as i32
                } else {
                    -(abi::EFAULT as i32)
                };
            };
            let iov = match uaccess::read_value::<abi::IoVec>(iov_addr) {
                Ok(v) => v,
                Err(e) => {
                    return if total > 0 {
                        total as i32
                    } else {
                        e.to_errno() as i32
                    };
                }
            };
            if iov.iov_len == 0 {
                continue;
            }
            let len = (iov.iov_len as usize).min(MAX_IO_BYTES.saturating_sub(total));
            match Self::execute_write_one(&file, iov.iov_base, len, cur_off) {
                Ok(n) => {
                    total += n;
                    if cur_off != u64::MAX && cur_off != 0 {
                        cur_off = cur_off.saturating_add(n as u64);
                    } else if cur_off == 0
                        && file.inode.metadata().is_ok_and(|m| {
                            matches!(m.kind, InodeKind::Regular | InodeKind::BlockDevice)
                        })
                    {
                        cur_off = cur_off.saturating_add(n as u64);
                    }
                    if n < len {
                        break;
                    }
                }
                Err(e) => {
                    return if total > 0 {
                        total as i32
                    } else {
                        e.to_errno() as i32
                    };
                }
            }
        }
        total as i32
    }

    fn execute_openat(&self, sqe: &IoUringSqe) -> i32 {
        let path_str = match uaccess::string(sqe.addr, 512) {
            Ok(s) => s,
            Err(e) => return e.to_errno() as i32,
        };
        let flags = sqe.op_flags;
        let mode = sqe.len;
        let tbl = vfs::current_fd_table();
        let abs_path = {
            let guard = tbl.lock();
            match vfs::resolve_at_path(&guard, sqe.fd, &path_str) {
                Ok(p) => p,
                Err(e) => return e.to_errno() as i32,
            }
        };
        let file = match vfs::open_abs(&abs_path, flags, mode) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        let cloexec = (flags & abi::O_CLOEXEC) != 0;
        match tbl.lock().alloc_fd(0, FdEntry { file, cloexec }) {
            Ok(fd) => fd as i32,
            Err(e) => e.to_errno() as i32,
        }
    }

    fn execute_close(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        if sqe.fd < 0 {
            return -(abi::EBADF as i32);
        }
        if fixed {
            let mut res = self.resources.lock();
            let Some(files) = res.registered_files.as_mut() else {
                return -(abi::EBADF as i32);
            };
            let Some(slot) = files.get_mut(sqe.fd as usize) else {
                return -(abi::EBADF as i32);
            };
            if slot.take().is_none() {
                return -(abi::EBADF as i32);
            }
            return 0;
        }
        match vfs::current_fd_table().lock().close(sqe.fd as usize) {
            Ok(()) => 0,
            Err(e) => e.to_errno() as i32,
        }
    }

    fn downcast_inet(inode: &Arc<dyn Inode>) -> Option<InetSocket> {
        let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
        if let Ok(s) = any.clone().downcast::<TcpSocket>() {
            return Some(InetSocket::Tcp(s));
        }
        if let Ok(s) = any.clone().downcast::<UdpSocket>() {
            return Some(InetSocket::Udp(s));
        }
        if let Ok(s) = any.clone().downcast::<RawSocket>() {
            return Some(InetSocket::Raw(s));
        }
        any.downcast::<Raw6Socket>().ok().map(InetSocket::Raw6)
    }

    fn downcast_unix(inode: &Arc<dyn Inode>) -> Option<Arc<unix::UnixSocket>> {
        let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
        any.downcast::<unix::UnixSocket>().ok()
    }

    fn execute_accept(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        if !fixed {
            if sqe.fd < 0 {
                return -(abi::EBADF as i32);
            }
            return crate::ipc::accept4(sqe.fd as u64, sqe.addr, sqe.off, u64::from(sqe.op_flags))
                as i32;
        }
        let file = match self.resolve_file(sqe.fd, true) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        let flags = sqe.op_flags;
        if flags & !(unix::SOCK_CLOEXEC | unix::SOCK_NONBLOCK) != 0 {
            return -(abi::EINVAL as i32);
        }
        let nonblock = (flags & unix::SOCK_NONBLOCK) != 0;
        let cloexec = (flags & unix::SOCK_CLOEXEC) != 0;

        if let Some(inet) = Self::downcast_inet(&file.inode) {
            let (inode, peer) = match inet.accept(nonblock) {
                Ok(v) => v,
                Err(e) => return e.to_errno() as i32,
            };
            let accepted_file = crate::net::socket::socket_file(inode, "socket:inet", nonblock);
            let new_fd = match vfs::current_fd_table().lock().alloc_fd(
                0,
                FdEntry {
                    file: accepted_file,
                    cloexec,
                },
            ) {
                Ok(fd) => fd,
                Err(e) => return e.to_errno() as i32,
            };
            if let Some(peer) = peer
                && sqe.addr != 0
                && sqe.off != 0
            {
                let room = match uaccess::read_value::<u32>(sqe.off) {
                    Ok(r) => r as usize,
                    Err(e) => {
                        let _ = vfs::current_fd_table().lock().close(new_fd);
                        return e.to_errno() as i32;
                    }
                };
                if let Err(e) = uaccess::write(sqe.addr, &peer[..room.min(peer.len())])
                    .and_then(|()| uaccess::write_value(sqe.off, &(peer.len() as u32)))
                {
                    let _ = vfs::current_fd_table().lock().close(new_fd);
                    return e.to_errno() as i32;
                }
            }
            return new_fd as i32;
        }

        if let Some(sock) = Self::downcast_unix(&file.inode) {
            let accepted = match sock.accept(nonblock) {
                Ok(s) => s,
                Err(e) => return e.to_errno() as i32,
            };
            let peer = accepted.peer_address();
            let open_flags = abi::O_RDWR | if nonblock { abi::O_NONBLOCK } else { 0 };
            let new_fd = match vfs::current_fd_table().lock().alloc_fd(
                0,
                FdEntry {
                    file: unix::open_file(accepted, open_flags),
                    cloexec,
                },
            ) {
                Ok(fd) => fd,
                Err(e) => return e.to_errno() as i32,
            };
            if let Some(peer) = peer
                && sqe.addr != 0
                && sqe.off != 0
            {
                let encoded = peer.encode();
                if let Ok(room) = uaccess::read_value::<u32>(sqe.off) {
                    let copy = (room as usize).min(encoded.len());
                    if uaccess::write(sqe.addr, &encoded[..copy]).is_err()
                        || uaccess::write_value(sqe.off, &(encoded.len() as u32)).is_err()
                    {
                        let _ = vfs::current_fd_table().lock().close(new_fd);
                        return -(abi::EFAULT as i32);
                    }
                }
            }
            return new_fd as i32;
        }

        -(abi::ENOTSOCK as i32)
    }

    fn execute_connect(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        if !fixed {
            if sqe.fd < 0 {
                return -(abi::EBADF as i32);
            }
            return crate::ipc::connect(sqe.fd as u64, sqe.addr, sqe.off) as i32;
        }
        let file = match self.resolve_file(sqe.fd, true) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        if let Some(inet) = Self::downcast_inet(&file.inode) {
            let res = uaccess::read_vec(sqe.addr, sqe.off as usize, 128)
                .and_then(|raw| inet.connect(&raw, false));
            return match res {
                Ok(()) => 0,
                Err(e) => e.to_errno() as i32,
            };
        }
        if let Some(sock) = Self::downcast_unix(&file.inode) {
            let bytes = match uaccess::read_vec(sqe.addr, sqe.off as usize, 110) {
                Ok(b) => b,
                Err(e) => return e.to_errno() as i32,
            };
            let cwd = vfs::current_cwd();
            let addr = match unix::decode_sockaddr(&bytes, &cwd) {
                Ok(a) => a,
                Err(e) => return e.to_errno() as i32,
            };
            let target = match unix::lookup(&addr) {
                Ok(t) => t,
                Err(e) => return e.to_errno() as i32,
            };
            return match sock.connect(&target, addr) {
                Ok(()) => 0,
                Err(e) => e.to_errno() as i32,
            };
        }
        -(abi::ENOTSOCK as i32)
    }

    fn execute_send(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        if !fixed {
            if sqe.fd < 0 {
                return -(abi::EBADF as i32);
            }
            return crate::ipc::sendto(
                sqe.fd as u64,
                sqe.addr,
                u64::from(sqe.len),
                u64::from(sqe.op_flags),
                0,
                0,
            ) as i32;
        }
        let file = match self.resolve_file(sqe.fd, true) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        let payload = match uaccess::read_vec(sqe.addr, sqe.len as usize, 256 * 1024) {
            Ok(p) => p,
            Err(e) => return e.to_errno() as i32,
        };
        if let Some(inet) = Self::downcast_inet(&file.inode) {
            return match inet.send(&payload, None, u64::from(sqe.op_flags)) {
                Ok(n) => n as i32,
                Err(e) => e.to_errno() as i32,
            };
        }
        if let Some(sock) = Self::downcast_unix(&file.inode) {
            let dontwait = (u64::from(sqe.op_flags) & 0x40) != 0;
            return match sock.send(&payload, &[], None, dontwait) {
                Ok(n) => n as i32,
                Err(e) => e.to_errno() as i32,
            };
        }
        -(abi::ENOTSOCK as i32)
    }

    fn execute_recv(&self, sqe: &IoUringSqe, fixed: bool) -> i32 {
        if !fixed {
            if sqe.fd < 0 {
                return -(abi::EBADF as i32);
            }
            return crate::ipc::recvfrom(
                sqe.fd as u64,
                sqe.addr,
                u64::from(sqe.len),
                u64::from(sqe.op_flags),
                0,
                0,
            ) as i32;
        }
        let file = match self.resolve_file(sqe.fd, true) {
            Ok(f) => f,
            Err(e) => return e.to_errno() as i32,
        };
        let flags = u64::from(sqe.op_flags);
        if let Some(inet) = Self::downcast_inet(&file.inode) {
            let received = match inet.receive(sqe.len as usize, flags) {
                Ok(r) => r,
                Err(e) => return e.to_errno() as i32,
            };
            if let Err(e) = uaccess::write(sqe.addr, &received.data) {
                return e.to_errno() as i32;
            }
            return received.data.len() as i32;
        }
        if let Some(sock) = Self::downcast_unix(&file.inode) {
            let peek = (flags & 0x02) != 0;
            let dontwait = (flags & 0x40) != 0;
            let received = match sock.receive(sqe.len as usize, peek, dontwait) {
                Ok(r) => r,
                Err(e) => return e.to_errno() as i32,
            };
            if let Err(e) = uaccess::write(sqe.addr, &received.bytes) {
                return e.to_errno() as i32;
            }
            return received.bytes.len() as i32;
        }
        -(abi::ENOTSOCK as i32)
    }

    /// Execute one SQE. Returns `Some(res)` when completed synchronously (CQE
    /// already posted), or `None` when armed asynchronously (`POLL_ADD`/`TIMEOUT`).
    fn submit_sqe(&self, sqe: &IoUringSqe) -> Option<i32> {
        let fixed = (sqe.flags & IOSQE_FIXED_FILE) != 0;

        match sqe.opcode {
            IORING_OP_NOP => {
                self.post_cqe(sqe.user_data, 0, 0);
                Some(0)
            }
            IORING_OP_READ => {
                let res = match self.resolve_file(sqe.fd, fixed) {
                    Ok(file) => {
                        match Self::execute_read_one(&file, sqe.addr, sqe.len as usize, sqe.off) {
                            Ok(n) => n as i32,
                            Err(e) => e.to_errno() as i32,
                        }
                    }
                    Err(e) => e.to_errno() as i32,
                };
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_WRITE => {
                let res = match self.resolve_file(sqe.fd, fixed) {
                    Ok(file) => {
                        match Self::execute_write_one(&file, sqe.addr, sqe.len as usize, sqe.off) {
                            Ok(n) => n as i32,
                            Err(e) => e.to_errno() as i32,
                        }
                    }
                    Err(e) => e.to_errno() as i32,
                };
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_READV => {
                let res = self.execute_readv(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_WRITEV => {
                let res = self.execute_writev(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_FSYNC => {
                let res = if (sqe.op_flags & !IORING_FSYNC_DATASYNC) != 0 {
                    -(abi::EINVAL as i32)
                } else {
                    match self
                        .resolve_file(sqe.fd, fixed)
                        .and_then(|f| f.inode.sync())
                    {
                        Ok(()) => 0,
                        Err(e) => e.to_errno() as i32,
                    }
                };
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_POLL_ADD => {
                let file = match self.resolve_file(sqe.fd, fixed) {
                    Ok(f) => f,
                    Err(e) => {
                        let err = e.to_errno() as i32;
                        self.post_cqe(sqe.user_data, err, 0);
                        return Some(err);
                    }
                };
                let events = sqe.op_flags;
                let multishot = (sqe.len & IORING_POLL_ADD_MULTI) != 0;
                let revents = file.inode.poll() & (events | unix::POLLERR | unix::POLLHUP);
                if revents != 0 {
                    let cqe_flags = if multishot { IORING_CQE_F_MORE } else { 0 };
                    self.post_cqe(sqe.user_data, revents as i32, cqe_flags);
                    if multishot {
                        self.async_ops.lock().polls.push(PendingPoll {
                            user_data: sqe.user_data,
                            file,
                            events,
                            multishot: true,
                        });
                    }
                    return Some(revents as i32);
                }
                self.async_ops.lock().polls.push(PendingPoll {
                    user_data: sqe.user_data,
                    file,
                    events,
                    multishot,
                });
                None
            }
            IORING_OP_POLL_REMOVE => {
                let target_ud = sqe.addr;
                let removed = {
                    let mut async_ops = self.async_ops.lock();
                    if let Some(pos) = async_ops
                        .polls
                        .iter()
                        .position(|p| p.user_data == target_ud)
                    {
                        Some(async_ops.polls.remove(pos))
                    } else {
                        None
                    }
                };
                let res = if let Some(poll) = removed {
                    self.post_cqe(poll.user_data, -(ECANCELED as i32), 0);
                    0
                } else {
                    -(abi::ENOENT as i32)
                };
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_TIMEOUT => {
                if sqe.len != 1 || sqe.addr == 0 {
                    let err = -(abi::EINVAL as i32);
                    self.post_cqe(sqe.user_data, err, 0);
                    return Some(err);
                }
                let ts = match uaccess::read_value::<KernelTimespec>(sqe.addr) {
                    Ok(ts) => ts,
                    Err(e) => {
                        let err = e.to_errno() as i32;
                        self.post_cqe(sqe.user_data, err, 0);
                        return Some(err);
                    }
                };
                if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                    let err = -(abi::EINVAL as i32);
                    self.post_cqe(sqe.user_data, err, 0);
                    return Some(err);
                }
                let dur_us = (ts.tv_sec as u64)
                    .saturating_mul(1_000_000)
                    .saturating_add((ts.tv_nsec as u64).div_ceil(1_000));
                let now = crate::time::uptime_micros();
                let deadline_us = if (sqe.op_flags & IORING_TIMEOUT_ABS) != 0 {
                    if (sqe.op_flags & IORING_TIMEOUT_REALTIME) != 0 {
                        let rt = crate::time::realtime_micros();
                        now.saturating_add(dur_us.saturating_sub(rt))
                    } else {
                        dur_us
                    }
                } else {
                    now.saturating_add(dur_us)
                };
                let target_completions = if sqe.off > 0 {
                    Some(
                        self.total_completions
                            .load(Ordering::Acquire)
                            .saturating_add(sqe.off),
                    )
                } else {
                    None
                };

                if now >= deadline_us {
                    let res = -(ETIME as i32);
                    self.post_cqe(sqe.user_data, res, 0);
                    return Some(res);
                }

                self.async_ops.lock().timeouts.push(PendingTimeout {
                    user_data: sqe.user_data,
                    deadline_us,
                    target_completions,
                });
                None
            }
            IORING_OP_ACCEPT => {
                let res = self.execute_accept(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_CONNECT => {
                let res = self.execute_connect(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_OPENAT => {
                let res = self.execute_openat(sqe);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_CLOSE => {
                let res = self.execute_close(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_SEND => {
                let res = self.execute_send(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            IORING_OP_RECV => {
                let res = self.execute_recv(sqe, fixed);
                self.post_cqe(sqe.user_data, res, 0);
                Some(res)
            }
            _ => {
                let err = -(abi::EINVAL as i32);
                self.post_cqe(sqe.user_data, err, 0);
                Some(err)
            }
        }
    }
}

impl Inode for IoUringInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::CharDevice, 0o600, 0))
    }

    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<usize, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn poll(&self) -> u32 {
        self.poll_readiness()
    }

    fn poll_sources(&self, sources: &mut PollSources) {
        self.gather_poll_sources(sources);
    }

    fn mmap(
        &self,
        space: &mut UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        if offset & 4095 != 0 || length == 0 || length & 4095 != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let max_bytes = match offset {
            IORING_OFF_SQ_RING | IORING_OFF_CQ_RING => (self.rings_pages as u64) * 4096,
            IORING_OFF_SQES => (self.sqes_pages as u64) * 4096,
            _ => return Err(VfsError::InvalidArgument),
        };
        if length > max_bytes {
            return Err(VfsError::InvalidArgument);
        }
        let owner: Arc<dyn Inode> = self.self_ref.lock().upgrade().ok_or(VfsError::NoDevice)?;
        space.map_lazy(address, length, prot, 7, Some(owner), offset, true)
    }

    fn mmap_page(
        &self,
        space: &mut UserAddressSpace,
        page: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        let frame = self.phys_for_offset(offset, 0).ok_or(VfsError::Fault)?;
        let owner: Arc<dyn Inode> = self.self_ref.lock().upgrade().ok_or(VfsError::NoDevice)?;
        space
            .map_external(page, frame, prot, owner)
            .map_err(|_| VfsError::NoMemory)
    }
}

/// Resolve an `io_uring` file descriptor to its `IoUringInode`.
pub fn instance(fd: u32) -> Result<Arc<IoUringInode>, VfsError> {
    if fd > i32::MAX as u32 {
        return Err(VfsError::BadFileDescriptor);
    }
    let inode = vfs::current_fd_table()
        .lock()
        .get(fd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file
        .inode
        .clone();
    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    any.downcast::<IoUringInode>()
        .map_err(|_| VfsError::MessageNotSupported)
}

/// Helper to query the backing physical page for an `io_uring` `mmap` offset.
pub fn mmap_phys_for_offset(inode: &Arc<dyn Inode>, offset: u64, page_idx: usize) -> Option<u64> {
    let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
    let ring = any.downcast::<IoUringInode>().ok()?;
    ring.phys_for_offset(offset, page_idx)
}

// ---- Linux System Call Entry Points ---------------------------------------

/// `io_uring_setup(2)`: create an `io_uring` instance, populate `IoUringParams`,
/// and install an `O_CLOEXEC` file descriptor in the current task's fd table.
pub fn io_uring_setup(entries: u32, params_ptr: u64) -> i64 {
    if entries == 0 || params_ptr == 0 {
        return -abi::EINVAL;
    }
    let mut params = match uaccess::read_value::<IoUringParams>(params_ptr) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    if params.resv != [0, 0, 0] {
        return -abi::EINVAL;
    }
    let allowed_flags = IORING_SETUP_CQSIZE
        | IORING_SETUP_CLAMP
        | IORING_SETUP_R_DISABLED
        | IORING_SETUP_SUBMIT_ALL;
    if (params.flags & !allowed_flags) != 0 {
        return -abi::EINVAL;
    }

    let clamp = (params.flags & IORING_SETUP_CLAMP) != 0;
    let sq_entries = if entries > MAX_SQ_ENTRIES {
        if clamp {
            MAX_SQ_ENTRIES
        } else {
            return -abi::EINVAL;
        }
    } else {
        entries.next_power_of_two().min(MAX_SQ_ENTRIES)
    };

    let cq_entries = if (params.flags & IORING_SETUP_CQSIZE) != 0 {
        if params.cq_entries == 0 {
            return -abi::EINVAL;
        }
        let rounded = params.cq_entries.next_power_of_two();
        if rounded < sq_entries {
            return -abi::EINVAL;
        }
        if rounded > MAX_CQ_ENTRIES {
            if clamp {
                MAX_CQ_ENTRIES
            } else {
                return -abi::EINVAL;
            }
        } else {
            rounded
        }
    } else {
        (sq_entries.saturating_mul(2)).min(MAX_CQ_ENTRIES)
    };

    let inode = match IoUringInode::create(sq_entries, cq_entries) {
        Ok(i) => i,
        Err(e) => return e.to_errno(),
    };

    params.sq_entries = sq_entries;
    params.cq_entries = cq_entries;
    params.features = IORING_FEAT_SINGLE_MMAP
        | IORING_FEAT_NODROP
        | IORING_FEAT_SUBMIT_STABLE
        | IORING_FEAT_RW_CUR_POS
        | IORING_FEAT_FAST_POLL
        | IORING_FEAT_POLL_32BITS;
    params.sq_off = IoSqringOffsets {
        head: RING_OFF_SQ_HEAD as u32,
        tail: RING_OFF_SQ_TAIL as u32,
        ring_mask: RING_OFF_SQ_MASK as u32,
        ring_entries: RING_OFF_SQ_ENTRIES as u32,
        flags: RING_OFF_SQ_FLAGS as u32,
        dropped: RING_OFF_SQ_DROPPED as u32,
        array: inode.sq_array_offset as u32,
        resv1: 0,
        user_addr: 0,
    };
    params.cq_off = IoCqringOffsets {
        head: RING_OFF_CQ_HEAD as u32,
        tail: RING_OFF_CQ_TAIL as u32,
        ring_mask: RING_OFF_CQ_MASK as u32,
        ring_entries: RING_OFF_CQ_ENTRIES as u32,
        overflow: RING_OFF_CQ_OVERFLOW as u32,
        cqes: RING_OFF_CQES as u32,
        flags: RING_OFF_CQ_FLAGS as u32,
        resv1: 0,
        user_addr: 0,
    };

    if let Err(e) = uaccess::write_value(params_ptr, &params) {
        return e.to_errno();
    }

    let file = Arc::new(OpenFile::new(
        inode,
        String::from("anon_inode:[io_uring]"),
        abi::O_RDWR,
    ));
    match vfs::current_fd_table().lock().alloc_fd(
        0,
        FdEntry {
            file,
            cloexec: true,
        },
    ) {
        Ok(fd) => fd as i64,
        Err(e) => e.to_errno(),
    }
}

/// `io_uring_enter(2)`: submit up to `to_submit` SQEs and optionally wait until
/// at least `min_complete` CQEs are ready (`IORING_ENTER_GETEVENTS`).
pub fn io_uring_enter(
    fd: u32,
    to_submit: u32,
    min_complete: u32,
    flags: u32,
    arg: u64,
    argsz: usize,
) -> i64 {
    let valid_flags = IORING_ENTER_GETEVENTS
        | IORING_ENTER_SQ_WAKEUP
        | IORING_ENTER_SQ_WAIT
        | IORING_ENTER_EXT_ARG;
    if (flags & !valid_flags) != 0 {
        return -abi::EINVAL;
    }

    let ring = match instance(fd) {
        Ok(r) => r,
        Err(e) => return e.to_errno(),
    };

    // Parse optional `IORING_ENTER_EXT_ARG` timeout deadline.
    let ext_deadline = if (flags & IORING_ENTER_EXT_ARG) != 0 {
        if arg == 0 || argsz != core::mem::size_of::<IoUringGeteventsArg>() {
            return -abi::EINVAL;
        }
        let ext = match uaccess::read_value::<IoUringGeteventsArg>(arg) {
            Ok(v) => v,
            Err(e) => return e.to_errno(),
        };
        if ext.pad != 0 {
            return -abi::EINVAL;
        }
        if ext.ts != 0 {
            let ts = match uaccess::read_value::<KernelTimespec>(ext.ts) {
                Ok(ts) => ts,
                Err(e) => return e.to_errno(),
            };
            if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                return -abi::EINVAL;
            }
            let dur_us = (ts.tv_sec as u64)
                .saturating_mul(1_000_000)
                .saturating_add((ts.tv_nsec as u64).div_ceil(1_000));
            Some(crate::time::uptime_micros().saturating_add(dur_us))
        } else {
            None
        }
    } else {
        None
    };

    // 1. Drain up to `to_submit` SQEs from the SQ ring under `sq_lock`.
    let mut batch: Vec<IoUringSqe> = Vec::new();
    let mut submitted = 0u32;
    if to_submit > 0 {
        let _sq_guard = ring.sq_lock.lock();
        let mut head = ring
            .ring_atomic_u32(RING_OFF_SQ_HEAD)
            .load(Ordering::Relaxed);
        let tail = ring
            .ring_atomic_u32(RING_OFF_SQ_TAIL)
            .load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head).min(ring.sq_entries);
        let count = to_submit.min(avail);
        batch.reserve(count as usize);

        for _ in 0..count {
            let sqe_idx = ring.read_sq_array(head);
            head = head.wrapping_add(1);
            if let Some(sqe) = ring.read_sqe(sqe_idx) {
                batch.push(sqe);
                submitted += 1;
            } else {
                ring.ring_atomic_u32(RING_OFF_SQ_DROPPED)
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        fence(Ordering::Release);
        ring.ring_atomic_u32(RING_OFF_SQ_HEAD)
            .store(head, Ordering::Release);
    }

    // 2. Execute each submitted SQE, honoring `IOSQE_IO_LINK` / `IOSQE_IO_HARDLINK`.
    let mut in_link = false;
    let mut link_failed = false;
    let mut hardlink = false;

    for sqe in &batch {
        let sqe_link = (sqe.flags & IOSQE_IO_LINK) != 0;
        let sqe_hardlink = (sqe.flags & IOSQE_IO_HARDLINK) != 0;

        if in_link && link_failed {
            ring.post_cqe(sqe.user_data, -(ECANCELED as i32), 0);
            if !sqe_link && !sqe_hardlink {
                in_link = false;
                link_failed = false;
                hardlink = false;
            }
            continue;
        }

        let res = ring.submit_sqe(sqe);
        if let Some(code) = res
            && code < 0
            && (sqe_link || sqe_hardlink || in_link)
            && !hardlink
            && !sqe_hardlink
        {
            link_failed = true;
        }

        if sqe_link || sqe_hardlink {
            in_link = true;
            hardlink = sqe_hardlink;
        } else {
            in_link = false;
            link_failed = false;
            hardlink = false;
        }
    }

    // Check any armed polls/timeouts after batch submission.
    ring.poll_pending();
    ring.flush_overflow();

    // 3. Optionally wait for `min_complete` CQEs (`IORING_ENTER_GETEVENTS`).
    if (flags & IORING_ENTER_GETEVENTS) != 0 {
        let target = min_complete.min(ring.cq_entries);
        let mut wait = PollWait::new();
        loop {
            ring.poll_pending();
            ring.flush_overflow();
            if ring.cq_ready() >= target {
                break;
            }
            if let Some(deadline) = ext_deadline
                && crate::time::uptime_micros() >= deadline
            {
                return if submitted > 0 {
                    submitted as i64
                } else {
                    -ETIME
                };
            }
            if crate::signal::pending_for_current() {
                return if submitted > 0 {
                    submitted as i64
                } else {
                    -abi::EINTR
                };
            }
            if crate::sched::current().is_some() {
                if wait.registered() {
                    let mut sources = PollSources::new();
                    ring.gather_poll_sources(&mut sources);
                    if let Some(deadline) = ext_deadline {
                        sources.expire_at(deadline);
                    }
                    wait.arm(&sources);
                    ring.poll_pending();
                    if ring.cq_ready() >= target {
                        break;
                    }
                }
                wait.sleep();
            } else {
                // Early-boot single-CPU fallback (no scheduler running).
                if !ring.has_pending_timers() && ext_deadline.is_none() {
                    break;
                }
                core::hint::spin_loop();
            }
        }
    }

    submitted as i64
}

/// `io_uring_register(2)`: register/unregister fixed buffers, fixed files,
/// eventfd completion notifier, or query supported opcodes via `PROBE`.
pub fn io_uring_register(fd: u32, opcode: u32, arg: u64, nr_args: u32) -> i64 {
    let ring = match instance(fd) {
        Ok(r) => r,
        Err(e) => return e.to_errno(),
    };

    match opcode {
        IORING_REGISTER_PROBE => {
            if arg == 0 || nr_args > 256 {
                return -abi::EINVAL;
            }
            let ops_len = (nr_args as usize).min(IORING_OP_LAST as usize) as u8;
            let header = IoUringProbeHeader {
                last_op: IORING_OP_LAST - 1,
                ops_len,
                resv: 0,
                resv2: [0; 3],
            };
            if let Err(e) = uaccess::write_value(arg, &header) {
                return e.to_errno();
            }
            let ops_base = arg + core::mem::size_of::<IoUringProbeHeader>() as u64;
            for op in 0..ops_len {
                let entry = IoUringProbeOp {
                    op,
                    resv: 0,
                    flags: if is_op_supported(op) {
                        IO_URING_OP_SUPPORTED
                    } else {
                        0
                    },
                    resv2: 0,
                };
                let Some(ptr) = ops_base
                    .checked_add((op as u64) * (core::mem::size_of::<IoUringProbeOp>() as u64))
                else {
                    return -abi::EFAULT;
                };
                if let Err(e) = uaccess::write_value(ptr, &entry) {
                    return e.to_errno();
                }
            }
            0
        }
        IORING_REGISTER_FILES => {
            if arg == 0 || nr_args == 0 || (nr_args as usize) > MAX_REGISTERED_FILES {
                return -abi::EINVAL;
            }
            let mut files = Vec::with_capacity(nr_args as usize);
            let tbl = vfs::current_fd_table();
            for i in 0..nr_args as usize {
                let Some(ptr) = arg.checked_add((i * 4) as u64) else {
                    return -abi::EFAULT;
                };
                let raw_fd = match uaccess::read_value::<i32>(ptr) {
                    Ok(v) => v,
                    Err(e) => return e.to_errno(),
                };
                if raw_fd == -1 {
                    files.push(None);
                } else if raw_fd < 0 {
                    return -abi::EBADF;
                } else {
                    let Some(entry) = tbl.lock().get(raw_fd as usize) else {
                        return -abi::EBADF;
                    };
                    files.push(Some(entry.file));
                }
            }
            let mut res = ring.resources.lock();
            if res.registered_files.is_some() {
                return -abi::EBUSY;
            }
            res.registered_files = Some(files);
            0
        }
        IORING_UNREGISTER_FILES => {
            if arg != 0 || nr_args != 0 {
                return -abi::EINVAL;
            }
            let mut res = ring.resources.lock();
            if res.registered_files.take().is_none() {
                return -abi::ENXIO;
            }
            0
        }
        IORING_REGISTER_EVENTFD => {
            if arg == 0 || nr_args != 1 {
                return -abi::EINVAL;
            }
            let raw_fd = match uaccess::read_value::<i32>(arg) {
                Ok(v) => v,
                Err(e) => return e.to_errno(),
            };
            if raw_fd < 0 {
                return -abi::EBADF;
            }
            let Some(entry) = vfs::current_fd_table().lock().get(raw_fd as usize) else {
                return -abi::EBADF;
            };
            let any: Arc<dyn core::any::Any + Send + Sync> = entry.file.inode.clone();
            if any.downcast::<EventFd>().is_err() {
                return -abi::EINVAL;
            }
            let mut res = ring.resources.lock();
            if res.eventfd.is_some() {
                return -abi::EBUSY;
            }
            res.eventfd = Some(entry.file);
            0
        }
        IORING_UNREGISTER_EVENTFD => {
            if arg != 0 || nr_args != 0 {
                return -abi::EINVAL;
            }
            let mut res = ring.resources.lock();
            if res.eventfd.take().is_none() {
                return -abi::ENXIO;
            }
            0
        }
        IORING_REGISTER_BUFFERS => {
            if arg == 0 || nr_args == 0 || (nr_args as usize) > MAX_REGISTERED_BUFFERS {
                return -abi::EINVAL;
            }
            let mut buffers = Vec::with_capacity(nr_args as usize);
            for i in 0..nr_args as usize {
                let Some(ptr) = arg.checked_add((i * core::mem::size_of::<abi::IoVec>()) as u64)
                else {
                    return -abi::EFAULT;
                };
                let iov = match uaccess::read_value::<abi::IoVec>(ptr) {
                    Ok(v) => v,
                    Err(e) => return e.to_errno(),
                };
                if iov.iov_len > MAX_IO_BYTES as u64 {
                    return -abi::EINVAL;
                }
                if iov.iov_len > 0
                    && let Err(e) = uaccess::check(iov.iov_base, iov.iov_len as usize, true)
                {
                    return e.to_errno();
                }
                buffers.push(iov);
            }
            let mut res = ring.resources.lock();
            if res.registered_buffers.is_some() {
                return -abi::EBUSY;
            }
            res.registered_buffers = Some(buffers);
            0
        }
        IORING_UNREGISTER_BUFFERS => {
            if arg != 0 || nr_args != 0 {
                return -abi::EINVAL;
            }
            let mut res = ring.resources.lock();
            if res.registered_buffers.take().is_none() {
                return -abi::ENXIO;
            }
            0
        }
        _ => -abi::EINVAL,
    }
}

// ---- Kernel Self-Test -----------------------------------------------------

/// Exercise `io_uring_setup`, ring mmap/direct access, `NOP`, `WRITE` + `READ`
/// on a pipe, `POLL_ADD`, `TIMEOUT`, `IOSQE_IO_LINK`, `REGISTER_PROBE`,
/// `REGISTER_FILES`, `REGISTER_EVENTFD`, and teardown with zero leaked PMM frames.
pub fn self_test() {
    let run_with_user_space = |space: Option<&Arc<crate::sync::Mutex<UserAddressSpace>>>,
                               base_ptr: u64| {
        let write_user = |addr: u64, bytes: &[u8]| {
            if let Some(sp) = space {
                sp.lock().write_bytes(addr, bytes).unwrap();
            } else {
                // SAFETY: caller holds `kernel_test_scope` over a live stack buffer.
                unsafe {
                    core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
                }
            }
        };
        let read_user = |addr: u64, dst: &mut [u8]| {
            if let Some(sp) = space {
                sp.lock().read_bytes(addr, dst).unwrap();
            } else {
                // SAFETY: caller holds `kernel_test_scope` over a live stack buffer.
                unsafe {
                    core::ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len());
                }
            }
        };

        let params_addr = base_ptr;
        let probe_addr = base_ptr + 0x100;
        let write_buf_addr = base_ptr + 0x400;
        let read_buf_addr = base_ptr + 0x500;
        let ts_addr = base_ptr + 0x600;
        let reg_fds_addr = base_ptr + 0x700;
        let reg_efd_addr = base_ptr + 0x740;

        // 1. Setup ring (entries = 8)
        let init_params = [0u8; core::mem::size_of::<IoUringParams>()];
        write_user(params_addr, &init_params);
        let ring_fd = io_uring_setup(8, params_addr);
        assert!(ring_fd >= 0, "io_uring_setup failed: {ring_fd}");
        let ring_fd_u32 = ring_fd as u32;

        let mut params_bytes = [0u8; core::mem::size_of::<IoUringParams>()];
        read_user(params_addr, &mut params_bytes);
        // SAFETY: `IoUringParams` is POD and 120 bytes long.
        let params: IoUringParams =
            unsafe { core::ptr::read_unaligned(params_bytes.as_ptr() as *const IoUringParams) };
        assert_eq!(params.sq_entries, 8);
        assert_eq!(params.cq_entries, 16);
        assert_ne!(params.features & IORING_FEAT_SINGLE_MMAP, 0);
        assert_ne!(params.features & IORING_FEAT_NODROP, 0);

        // Verify `mmap_phys_for_offset` and real `Inode::mmap` + `mmap_page` when in UserAddressSpace.
        let ring_inode = instance(ring_fd_u32).expect("io_uring instance lookup failed");
        let dyn_inode: Arc<dyn Inode> = ring_inode.clone();
        assert_eq!(
            mmap_phys_for_offset(&dyn_inode, IORING_OFF_SQ_RING, 0),
            Some(ring_inode.rings_phys)
        );
        assert_eq!(
            mmap_phys_for_offset(&dyn_inode, IORING_OFF_CQ_RING, 0),
            Some(ring_inode.rings_phys)
        );
        assert_eq!(
            mmap_phys_for_offset(&dyn_inode, IORING_OFF_SQES, 0),
            Some(ring_inode.sqes_phys)
        );
        if let Some(sp) = space {
            let mut locked = sp.lock();
            let ring_va = 0x2000_0000u64;
            let sqes_va = 0x2001_0000u64;
            let ring_len = (ring_inode.rings_pages as u64) * 4096;
            let sqes_len = (ring_inode.sqes_pages as u64) * 4096;
            dyn_inode
                .mmap(&mut locked, ring_va, ring_len, IORING_OFF_SQ_RING, 3)
                .expect("io_uring ring mmap failed");
            dyn_inode
                .mmap(&mut locked, sqes_va, sqes_len, IORING_OFF_SQES, 3)
                .expect("io_uring sqes mmap failed");
            dyn_inode
                .mmap_page(&mut locked, ring_va, IORING_OFF_SQ_RING, 3)
                .expect("io_uring ring mmap_page failed");
            dyn_inode
                .mmap_page(&mut locked, sqes_va, IORING_OFF_SQES, 3)
                .expect("io_uring sqes mmap_page failed");
            let mut mask_bytes = [0u8; 4];
            locked
                .read_bytes(
                    ring_va + u64::from(params.sq_off.ring_mask),
                    &mut mask_bytes,
                )
                .expect("read mapped sq_ring_mask");
            assert_eq!(u32::from_le_bytes(mask_bytes), 7);
            locked.unmap(ring_va, ring_len).expect("unmap ring");
            locked.unmap(sqes_va, sqes_len).expect("unmap sqes");
        }

        // Helpers to enqueue SQEs and pop CQEs directly through the shared ring memory.
        let push_sqe = |sqe: IoUringSqe| {
            let tail = ring_inode
                .ring_atomic_u32(RING_OFF_SQ_TAIL)
                .load(Ordering::Relaxed);
            let slot = tail & ring_inode.sq_mask;
            // SAFETY: exclusive test access to ring slot `slot < sq_entries`.
            unsafe {
                (ring_inode.sqes_virt as *mut IoUringSqe)
                    .add(slot as usize)
                    .write_volatile(sqe);
                ((ring_inode.rings_virt + ring_inode.sq_array_offset) as *mut u32)
                    .add(slot as usize)
                    .write_volatile(slot);
            }
            ring_inode
                .ring_atomic_u32(RING_OFF_SQ_TAIL)
                .store(tail.wrapping_add(1), Ordering::Release);
        };
        let pop_cqe = || -> Option<IoUringCqe> {
            let head = ring_inode
                .ring_atomic_u32(RING_OFF_CQ_HEAD)
                .load(Ordering::Relaxed);
            let tail = ring_inode
                .ring_atomic_u32(RING_OFF_CQ_TAIL)
                .load(Ordering::Acquire);
            if head == tail {
                return None;
            }
            let slot = (head & ring_inode.cq_mask) as usize;
            // SAFETY: `slot < cq_entries`.
            let cqe = unsafe {
                ((ring_inode.rings_virt + RING_OFF_CQES) as *const IoUringCqe)
                    .add(slot)
                    .read_volatile()
            };
            ring_inode
                .ring_atomic_u32(RING_OFF_CQ_HEAD)
                .store(head.wrapping_add(1), Ordering::Release);
            Some(cqe)
        };

        // 2. IORING_REGISTER_PROBE
        assert_eq!(
            io_uring_register(ring_fd_u32, IORING_REGISTER_PROBE, probe_addr, 32),
            0
        );
        let mut hdr_bytes = [0u8; core::mem::size_of::<IoUringProbeHeader>()];
        read_user(probe_addr, &mut hdr_bytes);
        let hdr: IoUringProbeHeader =
            unsafe { core::ptr::read_unaligned(hdr_bytes.as_ptr() as *const IoUringProbeHeader) };
        assert_eq!(hdr.last_op, IORING_OP_LAST - 1);
        assert_eq!(hdr.ops_len, IORING_OP_LAST);
        let check_op_supported = |op: u8| -> bool {
            let mut op_bytes = [0u8; core::mem::size_of::<IoUringProbeOp>()];
            read_user(
                probe_addr
                    + core::mem::size_of::<IoUringProbeHeader>() as u64
                    + u64::from(op) * core::mem::size_of::<IoUringProbeOp>() as u64,
                &mut op_bytes,
            );
            let entry: IoUringProbeOp =
                unsafe { core::ptr::read_unaligned(op_bytes.as_ptr() as *const IoUringProbeOp) };
            (entry.flags & IO_URING_OP_SUPPORTED) != 0
        };
        assert!(check_op_supported(IORING_OP_NOP));
        assert!(check_op_supported(IORING_OP_READ));
        assert!(check_op_supported(IORING_OP_WRITE));
        assert!(check_op_supported(IORING_OP_POLL_ADD));
        assert!(check_op_supported(IORING_OP_TIMEOUT));

        // 3. IORING_OP_NOP + eventfd registration
        let efd = crate::ipc::eventfd2(0, abi::O_NONBLOCK);
        assert!(efd >= 0);
        write_user(reg_efd_addr, &(efd as i32).to_le_bytes());
        assert_eq!(
            io_uring_register(ring_fd_u32, IORING_REGISTER_EVENTFD, reg_efd_addr, 1),
            0
        );

        push_sqe(IoUringSqe {
            opcode: IORING_OP_NOP,
            user_data: 0x1111,
            ..IoUringSqe::default()
        });
        assert_eq!(
            io_uring_enter(ring_fd_u32, 1, 1, IORING_ENTER_GETEVENTS, 0, 0),
            1
        );
        assert_ne!(ring_inode.poll_readiness() & unix::POLLIN, 0);
        let cqe = pop_cqe().expect("NOP CQE missing");
        assert_eq!(cqe.user_data, 0x1111);
        assert_eq!(cqe.res, 0);

        // Verify eventfd was signaled on completion.
        let efd_file = vfs::current_fd_table()
            .lock()
            .get(efd as usize)
            .unwrap()
            .file;
        let mut efd_val = [0u8; 8];
        assert_eq!(efd_file.read(&mut efd_val).unwrap(), 8);
        assert!(u64::from_le_bytes(efd_val) >= 1);
        assert_eq!(
            io_uring_register(ring_fd_u32, IORING_UNREGISTER_EVENTFD, 0, 0),
            0
        );
        let _ = vfs::current_fd_table().lock().close(efd as usize);

        // 4. WRITE + READ on a pipe (also exercising REGISTER_FILES + IOSQE_FIXED_FILE)
        let (pipe_r, pipe_w) = vfs::create_pipe_pair_with_flags(abi::O_NONBLOCK);
        let rfd = vfs::current_fd_table()
            .lock()
            .alloc_fd(
                0,
                FdEntry {
                    file: pipe_r,
                    cloexec: true,
                },
            )
            .unwrap() as i32;
        let wfd = vfs::current_fd_table()
            .lock()
            .alloc_fd(
                0,
                FdEntry {
                    file: pipe_w,
                    cloexec: true,
                },
            )
            .unwrap() as i32;

        let mut reg_fds = [0u8; 8];
        reg_fds[0..4].copy_from_slice(&rfd.to_le_bytes());
        reg_fds[4..8].copy_from_slice(&wfd.to_le_bytes());
        write_user(reg_fds_addr, &reg_fds);
        assert_eq!(
            io_uring_register(ring_fd_u32, IORING_REGISTER_FILES, reg_fds_addr, 2),
            0
        );

        let payload = b"io_uring-pipe-data";
        write_user(write_buf_addr, payload);
        push_sqe(IoUringSqe {
            opcode: IORING_OP_WRITE,
            flags: IOSQE_FIXED_FILE,
            fd: 1, // fixed slot 1 -> pipe write end
            addr: write_buf_addr,
            len: payload.len() as u32,
            off: u64::MAX,
            user_data: 0x2222,
            ..IoUringSqe::default()
        });
        push_sqe(IoUringSqe {
            opcode: IORING_OP_READ,
            flags: IOSQE_FIXED_FILE,
            fd: 0, // fixed slot 0 -> pipe read end
            addr: read_buf_addr,
            len: payload.len() as u32,
            off: u64::MAX,
            user_data: 0x3333,
            ..IoUringSqe::default()
        });
        assert_eq!(
            io_uring_enter(ring_fd_u32, 2, 2, IORING_ENTER_GETEVENTS, 0, 0),
            2
        );
        let cqe_w = pop_cqe().expect("WRITE CQE missing");
        let cqe_r = pop_cqe().expect("READ CQE missing");
        assert_eq!(cqe_w.user_data, 0x2222);
        assert_eq!(cqe_w.res, payload.len() as i32);
        assert_eq!(cqe_r.user_data, 0x3333);
        assert_eq!(cqe_r.res, payload.len() as i32);
        let mut got = [0u8; 18];
        read_user(read_buf_addr, &mut got);
        assert_eq!(&got, payload);

        // 5. POLL_ADD (armed while empty, completes once data arrives)
        push_sqe(IoUringSqe {
            opcode: IORING_OP_POLL_ADD,
            fd: rfd,
            op_flags: unix::POLLIN,
            user_data: 0x4444,
            ..IoUringSqe::default()
        });
        assert_eq!(io_uring_enter(ring_fd_u32, 1, 0, 0, 0, 0), 1);
        assert!(pop_cqe().is_none(), "POLL_ADD fired on empty pipe");

        // Write 1 byte to wake POLL_ADD.
        let wfile = vfs::current_fd_table()
            .lock()
            .get(wfd as usize)
            .unwrap()
            .file;
        assert_eq!(wfile.write(b"x").unwrap(), 1);
        assert_eq!(
            io_uring_enter(ring_fd_u32, 0, 1, IORING_ENTER_GETEVENTS, 0, 0),
            1 - 1
        );
        let cqe_p = pop_cqe().expect("POLL_ADD CQE missing");
        assert_eq!(cqe_p.user_data, 0x4444);
        assert_ne!((cqe_p.res as u32) & unix::POLLIN, 0);

        // 6. TIMEOUT (1 ms relative -> expires with -ETIME)
        let ts = KernelTimespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        let ts_bytes = unsafe {
            core::slice::from_raw_parts(
                &ts as *const KernelTimespec as *const u8,
                core::mem::size_of::<KernelTimespec>(),
            )
        };
        write_user(ts_addr, ts_bytes);
        push_sqe(IoUringSqe {
            opcode: IORING_OP_TIMEOUT,
            addr: ts_addr,
            len: 1,
            off: 0,
            user_data: 0x5555,
            ..IoUringSqe::default()
        });
        assert_eq!(
            io_uring_enter(ring_fd_u32, 1, 1, IORING_ENTER_GETEVENTS, 0, 0),
            1
        );
        let cqe_t = pop_cqe().expect("TIMEOUT CQE missing");
        assert_eq!(cqe_t.user_data, 0x5555);
        assert_eq!(cqe_t.res, -(ETIME as i32));

        // 7. IOSQE_IO_LINK error cancellation
        push_sqe(IoUringSqe {
            opcode: IORING_OP_READ,
            flags: IOSQE_IO_LINK,
            fd: -1,
            addr: read_buf_addr,
            len: 8,
            user_data: 0x6661,
            ..IoUringSqe::default()
        });
        push_sqe(IoUringSqe {
            opcode: IORING_OP_NOP,
            user_data: 0x6662,
            ..IoUringSqe::default()
        });
        assert_eq!(
            io_uring_enter(ring_fd_u32, 2, 2, IORING_ENTER_GETEVENTS, 0, 0),
            2
        );
        let cqe_l1 = pop_cqe().expect("LINK #1 CQE missing");
        let cqe_l2 = pop_cqe().expect("LINK #2 CQE missing");
        assert_eq!(cqe_l1.user_data, 0x6661);
        assert_eq!(cqe_l1.res, -(abi::EBADF as i32));
        assert_eq!(cqe_l2.user_data, 0x6662);
        assert_eq!(cqe_l2.res, -(ECANCELED as i32));

        // 8. Teardown
        assert_eq!(
            io_uring_register(ring_fd_u32, IORING_UNREGISTER_FILES, 0, 0),
            0
        );
        drop(dyn_inode);
        drop(ring_inode);
        let _ = vfs::current_fd_table().lock().close(rfd as usize);
        let _ = vfs::current_fd_table().lock().close(wfd as usize);
        let _ = vfs::current_fd_table().lock().close(ring_fd as usize);
    };

    let active_before = ACTIVE_RING_PAGES.load(Ordering::Acquire);

    if let Some(task) = crate::sched::current() {
        let old = task.address_space();
        let scratch = Arc::new(crate::sync::Mutex::new(
            UserAddressSpace::new().expect("io_uring self-test UserAddressSpace failed"),
        ));
        scratch
            .lock()
            .map_zeroed(0x10000, 0x4000, 3)
            .expect("io_uring self-test scratch map failed");
        task.lock().set_address_space(scratch.clone());
        scratch.lock().activate();

        run_with_user_space(Some(&scratch), 0x10000);

        task.lock().address_space = old.clone();
        if let Some(old) = old {
            old.lock().activate();
        } else {
            UserAddressSpace::deactivate();
        }
        drop(scratch);
    } else {
        #[cfg(feature = "boot-self-test")]
        {
            let mut stack_buf = [0u8; 4096];
            let base = stack_buf.as_mut_ptr() as u64;
            // SAFETY: single-CPU pre-scheduler self-test with live stack buffer.
            unsafe {
                uaccess::kernel_test_scope(|| {
                    run_with_user_space(None, base);
                });
            }
        }
        #[cfg(not(feature = "boot-self-test"))]
        {
            let ring = IoUringInode::create(8, 16).expect("io_uring direct create failed");
            ring.post_cqe(0xCAFE, 0, 0);
            assert_eq!(ring.cq_ready(), 1);
            drop(ring);
        }
    }

    assert_eq!(
        ACTIVE_RING_PAGES.load(Ordering::Acquire),
        active_before,
        "io_uring self-test leaked PMM ring pages"
    );

    crate::verbose::log(format_args!("io_uring Linux ABI self-test passed"));
}

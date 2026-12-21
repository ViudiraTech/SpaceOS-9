/*
 *
 *       src/vfs/fd.rs
 *       Open file descriptions, per-process file descriptor tables and pipes
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Open file descriptions (`OpenFile`), per-task `FileDescriptorTable`, console FDs, and pipes.

use super::{
    abi,
    inode::{DirEntry, Inode, InodeKind, Stat, VfsError},
};
use crate::{
    sync::{Mutex, SpinLock},
    tty::{self, ReadError, TtyDevice},
};
use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// `fs.nr_open`: the most descriptors a table may hold and the ceiling for
/// `RLIMIT_NOFILE` (Linux fs/file.c, default 1024 * 1024).
static NR_OPEN: AtomicUsize = AtomicUsize::new(1024 * 1024);
/// Bounds Linux enforces on writes to `fs.nr_open`: `BITS_PER_LONG` and
/// `sysctl_nr_open_max`, `min(INT_MAX, ~0 / sizeof(void *)) & -BITS_PER_LONG`.
const NR_OPEN_MIN: usize = 64;
const NR_OPEN_MAX: usize = i32::MAX as usize & !63;

pub fn nr_open() -> usize {
    NR_OPEN.load(Ordering::Relaxed)
}

pub fn set_nr_open(value: usize) -> Result<(), VfsError> {
    if !(NR_OPEN_MIN..=NR_OPEN_MAX).contains(&value) {
        return Err(VfsError::InvalidArgument);
    }
    NR_OPEN.store(value, Ordering::Relaxed);
    Ok(())
}

/// Descriptors the calling process may use: its `RLIMIT_NOFILE` soft limit.
fn fd_limit() -> usize {
    crate::syscall::current_nofile_limit().min(nr_open())
}

pub struct PidFdInode {
    target: crate::sched::TaskWeak,
    ino: u64,
}

impl PidFdInode {
    pub fn new(target: crate::sched::TaskWeak) -> Arc<Self> {
        // pidfs identifies the task, not an individual pidfd open. The
        // scheduler's monotonic task ID survives exec and is never a PID
        // namespace-relative identifier.
        Arc::new(Self {
            ino: target.tid(),
            target,
        })
    }

    pub fn target(&self) -> &crate::sched::TaskWeak {
        &self.target
    }

    pub fn target_tgid(&self) -> Option<u64> {
        self.target.upgrade().map(|t| t.stats().tgid)
    }
}

impl Inode for PidFdInode {
    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        // PIDFD_GET_INFO uses the ioctl size field for ABI versioning.
        if cmd & 0xc000_ffff != 0xc000_ff0b {
            return Err(VfsError::NotATty);
        }
        let size = ((cmd >> 16) & 0x3fff) as usize;
        if size < 64 {
            return Err(VfsError::InvalidArgument);
        }
        let request = crate::user::uaccess::read_value::<u64>(arg)?;
        let task = self.target.upgrade().ok_or(VfsError::NoSuchProcess)?;
        let stats = task.stats();
        let cred = task.credentials();
        let mut info = [0u8; 88];
        let mut mask = 3u64; // PID and CREDS
        if size >= 88 && request & 32 != 0 {
            mask |= 32;
            info[80..88].copy_from_slice(&mask.to_ne_bytes());
        }
        info[..8].copy_from_slice(&mask.to_ne_bytes());
        let fields = [
            stats.ltid as u32,
            stats.tgid as u32,
            stats.ppid as u32,
            cred.uid,
            cred.gid,
            cred.euid,
            cred.egid,
            cred.suid,
            cred.sgid,
            cred.fsuid,
            cred.fsgid,
        ];
        for (chunk, value) in info[16..60].chunks_exact_mut(4).zip(fields) {
            chunk.copy_from_slice(&value.to_ne_bytes());
        }
        crate::user::uaccess::write(arg, &info[..size.min(info.len())])?;
        Ok(0)
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }

    fn poll(&self) -> u32 {
        match self.target.upgrade() {
            None => 0x0001 | 0x0040, // POLLIN | POLLRDNORM
            Some(task) => match task.stats().state {
                crate::sched::TaskState::Zombie | crate::sched::TaskState::Dead => 0x0001 | 0x0040,
                _ => 0,
            },
        }
    }
}

/// Console character device inode backing `/dev/console` and default FDs 0, 1, 2.
pub struct ConsoleInode {
    nonblock: AtomicBool,
    ino: u64,
    vt: usize,
    rdev: u64,
}

pub(crate) fn console_device(rdev: u64, vt: usize) -> TtyDevice {
    if rdev == abi::makedev(4, 64) {
        return TtyDevice::Serial0;
    }
    if rdev == abi::makedev(5, 1) {
        let status = tty::status();
        let preferred = crate::boot::cmdline()
            .split_ascii_whitespace()
            .filter_map(|word| word.strip_prefix("console="))
            .last();
        if status.serial && (!status.framebuffer || preferred == Some("ttyS0")) {
            return TtyDevice::Serial0;
        }
    }
    if vt == 0 {
        TtyDevice::Foreground
    } else {
        TtyDevice::Virtual(vt)
    }
}

impl ConsoleInode {
    pub fn new() -> Self {
        Self::with_ino(15)
    }

    pub fn with_ino(ino: u64) -> Self {
        Self {
            nonblock: AtomicBool::new(false),
            ino,
            vt: 0,
            rdev: if ino == 18 {
                abi::makedev(4, 64)
            } else {
                abi::makedev(5, 1)
            },
        }
    }

    /// `/dev/ttyN` for `vt` in 1..=8, or `/dev/tty0` for the foreground VT.
    pub fn for_vt(ino: u64, vt: usize) -> Self {
        Self {
            nonblock: AtomicBool::new(false),
            ino,
            vt,
            rdev: (4 << 8) | vt as u64,
        }
    }
}

impl Default for ConsoleInode {
    fn default() -> Self {
        Self::new()
    }
}

/// `/dev/tty`: the opener's controlling terminal, a pty or the console.
pub struct ControllingTty;

impl Inode for ControllingTty {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(0x6FFF_FFF0, InodeKind::CharDevice, 0o666, 0);
        stat.rdev = 5 << 8;
        Ok(stat)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        if let Some(slave) = crate::tty::pty::open_controlling() {
            return Ok(Some(slave));
        }
        ConsoleInode::new().open(flags)
    }
}

impl Inode for ConsoleInode {
    fn console_vt(&self) -> Option<usize> {
        Some(self.vt)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        // Linux assigns the controlling terminal when a session leader opens
        // it for reading and no session owns it yet.
        if flags & abi::O_NOCTTY == 0
            && self.rdev != abi::makedev(5, 1)
            && let Some(task) = crate::sched::current()
        {
            let stats = task.stats();
            if stats.user
                && stats.sid != 0
                && stats.tgid == stats.sid
                && crate::tty::controlling_session() == 0
                && crate::tty::assign_session(stats.sid)
            {
                crate::tty::set_foreground_pgrp(stats.sid, stats.pgid);
            }
        }
        // O_NONBLOCK belongs to this open description, not the device.
        Ok(Some(Arc::new(Self {
            nonblock: AtomicBool::new(flags & abi::O_NONBLOCK != 0),
            ino: self.ino,
            vt: self.vt,
            rdev: self.rdev,
        })))
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(self.ino, InodeKind::CharDevice, 0o666, 0);
        s.rdev = self.rdev;
        Ok(s)
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(task) = crate::sched::current() {
            let stats = task.stats();
            let session = tty::controlling_session();
            if stats.user
                && session != 0
                && stats.sid == session
                && stats.pgid != tty::foreground_pgrp()
            {
                // POSIX: a blocked or ignored SIGTTIN turns the read into
                // EIO; an orphaned background group also gets EIO.
                if crate::signal::signal_ignored(&task, crate::signal::SIGTTIN)
                    || crate::signal::pgrp_orphaned(stats.pgid, stats.sid)
                {
                    return Err(VfsError::IoError);
                }
                let _ = crate::signal::send_to_pgrp(stats.pgid, crate::signal::SIGTTIN);
                return Err(VfsError::Interrupted);
            }
        }
        loop {
            tty::poll_serial();
            match tty::read(console_device(self.rdev, self.vt), buf) {
                Ok(n) => return Ok(n),
                Err(ReadError::WouldBlock) => {
                    if self.nonblock.load(Ordering::Acquire) {
                        return Err(VfsError::WouldBlock);
                    }
                    if crate::signal::pending_for_current() {
                        return Err(VfsError::Interrupted);
                    }
                    crate::sched::sleep_micros(1000);
                }
                Err(_) => return Err(VfsError::IoError),
            }
        }
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if self.rdev == abi::makedev(5, 1)
            && crate::sched::current().is_some_and(|task| task.stats().tgid == 1)
        {
            tty::write_boot_console(buf);
        } else {
            tty::write(console_device(self.rdev, self.vt), buf);
        }
        Ok(buf.len())
    }

    fn ioctl(&self, cmd: u64, _arg: u64) -> Result<u64, VfsError> {
        match cmd {
            abi::TCGETS | abi::TIOCGWINSZ => Ok(0),
            _ => Err(VfsError::InvalidArgument),
        }
    }

    fn poll(&self) -> u32 {
        tty::poll_serial();
        let mut events = 0x04; // POLLOUT
        if tty::readable(console_device(self.rdev, self.vt)) {
            events |= 0x01; // POLLIN
        }
        events
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.nonblock.store(nonblock, Ordering::Release);
        Ok(())
    }
}

pub(crate) struct PipeBuffer {
    pub(crate) queue: VecDeque<u8>,
    // Half-open packet ranges relative to the queue head. Gaps are
    // stream bytes, including writes made after clearing O_DIRECT.
    packets: VecDeque<(usize, usize)>,
    capacity: usize,
    // File I/O and user access may sleep. Keep the head stable and reserve
    // tail space until the exact number of transferred bytes is known.
    reading: bool,
    reserved: usize,
    pub(crate) readers: u32,
    pub(crate) writers: u32,
    /// Readers sleep here for data or for the last writer to close.
    readable: crate::sched::WaitQueue,
    /// Writers sleep here for space or for the last reader to close.
    writable: crate::sched::WaitQueue,
}

impl PipeBuffer {
    fn available_write(&self) -> usize {
        self.capacity - self.used()
    }

    fn used(&self) -> usize {
        self.queue.len()
            + self.reserved
            + self
                .packets
                .iter()
                .map(|&(a, b)| PIPE_BUF - (b - a))
                .sum::<usize>()
    }

    fn consume(&mut self, n: usize) {
        self.queue.drain(..n);
        while self.packets.front().is_some_and(|&(_, end)| end <= n) {
            self.packets.pop_front();
        }
        for (start, end) in &mut self.packets {
            *start = start.saturating_sub(n);
            *end -= n;
        }
    }

    fn readable_len(&self) -> usize {
        if self.reading { 0 } else { self.queue.len() }
    }

    fn peek(&self, buf: &mut [u8]) {
        let (front, back) = self.queue.as_slices();
        let first = buf.len().min(front.len());
        let (a, b) = buf.split_at_mut(first);
        a.copy_from_slice(&front[..first]);
        b.copy_from_slice(&back[..b.len()]);
    }

    pub(crate) fn new(readers: u32, writers: u32) -> Self {
        Self {
            queue: VecDeque::new(),
            packets: VecDeque::new(),
            capacity: 64 * 1024,
            reading: false,
            reserved: 0,
            readers,
            writers,
            readable: crate::sched::WaitQueue::new(),
            writable: crate::sched::WaitQueue::new(),
        }
    }
}

/// An endpoint opened or closed: blocked readers may now see EOF and blocked
/// writers EPIPE. Must be called without the pipe lock held.
pub(crate) fn pipe_ends_changed(shared: &SpinLock<PipeBuffer>) {
    let (readable, writable) = {
        let pipe = shared.lock();
        (pipe.readable.clone(), pipe.writable.clone())
    };
    readable.wake_all();
    writable.wake_all();
    crate::ipc::wake_object(shared as *const SpinLock<PipeBuffer>);
}

const PIPE_BUF: usize = 4096;
const PIPE_MAX_SIZE: usize = 1 << 20;

pub(crate) fn pipe_read(
    shared: &SpinLock<PipeBuffer>,
    nonblock: bool,
    buf: &mut [u8],
) -> Result<usize, VfsError> {
    if buf.is_empty() {
        return Ok(0);
    }
    loop {
        let mut pipe = shared.lock();
        if pipe.readable_len() != 0 {
            let mut count = buf.len().min(pipe.queue.len());
            let mut consumed = count;
            if let Some(&(start, end)) = pipe.packets.front()
                && count > start
            {
                count = count.min(end);
                consumed = end;
            }
            pipe.peek(&mut buf[..count]);
            pipe.consume(consumed);
            let writable = pipe.writable.clone();
            drop(pipe);
            writable.wake_all();
            crate::ipc::wake_object(shared as *const SpinLock<PipeBuffer>);
            return Ok(count);
        }
        if pipe.writers == 0 && pipe.queue.is_empty() {
            return Ok(0);
        }
        let readable = pipe.readable.clone();
        drop(pipe);
        if nonblock {
            return Err(VfsError::WouldBlock);
        }
        let result = readable.wait_interruptible(|| {
            let pipe = shared.lock();
            !pipe.reading && (!pipe.queue.is_empty() || pipe.writers == 0)
        });
        if result == crate::sched::WaitResult::Interrupted {
            return Err(VfsError::Interrupted);
        }
    }
}

pub(crate) fn pipe_write(
    shared: &SpinLock<PipeBuffer>,
    nonblock: bool,
    direct: bool,
    buf: &[u8],
) -> Result<usize, VfsError> {
    if buf.is_empty() {
        return Ok(0);
    }
    loop {
        let mut pipe = shared.lock();
        if pipe.readers == 0 {
            drop(pipe);
            crate::signal::raise_sigpipe();
            return Err(VfsError::BrokenPipe);
        }
        let available = pipe.available_write();
        let count = if direct {
            (available / PIPE_BUF * PIPE_BUF).min(buf.len())
        } else if buf.len() <= PIPE_BUF {
            if available >= buf.len() { buf.len() } else { 0 }
        } else {
            available.min(buf.len())
        };
        if count != 0 {
            let reserve = count + pipe.reserved;
            pipe.queue
                .try_reserve(reserve)
                .map_err(|_| VfsError::NoMemory)?;
            if direct {
                pipe.packets
                    .try_reserve(count.div_ceil(PIPE_BUF))
                    .map_err(|_| VfsError::NoMemory)?;
                let base = pipe.queue.len();
                for offset in (0..count).step_by(PIPE_BUF) {
                    pipe.packets
                        .push_back((base + offset, base + (offset + PIPE_BUF).min(count)));
                }
            }
            pipe.queue.extend(&buf[..count]);
            let readable = pipe.readable.clone();
            drop(pipe);
            readable.wake_all();
            crate::ipc::wake_object(shared as *const SpinLock<PipeBuffer>);
            return Ok(count);
        }
        let writable = pipe.writable.clone();
        drop(pipe);
        if nonblock {
            return Err(VfsError::WouldBlock);
        }
        // Wait for the space this write needs (atomic writes need it all).
        let needed = if direct {
            PIPE_BUF
        } else if buf.len() <= PIPE_BUF {
            buf.len()
        } else {
            1
        };
        let result = writable.wait_interruptible(|| {
            let pipe = shared.lock();
            pipe.readers == 0 || pipe.available_write() >= needed
        });
        if result == crate::sched::WaitResult::Interrupted {
            return Err(VfsError::Interrupted);
        }
    }
}

pub struct PipeEndInode {
    pub(super) shared: Arc<SpinLock<PipeBuffer>>,
    pub(super) can_read: bool,
    pub(super) can_write: bool,
    pub(super) direct: AtomicBool,
    pub(super) nonblock: AtomicBool,
    pub(super) ino: u64,
}

impl PipeEndInode {
    pub(crate) fn same_pipe(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub(crate) fn is_nonblock(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    pub(crate) fn capacity(&self) -> usize {
        self.shared.lock().capacity
    }

    pub(crate) fn resize(&self, requested: u32) -> Result<usize, VfsError> {
        if requested > 1 << 31 {
            return Err(VfsError::InvalidArgument);
        }
        let size = (requested as usize).max(PIPE_BUF).next_power_of_two();
        let privileged = size > PIPE_MAX_SIZE
            && crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_RESOURCE);
        let mut pipe = self.shared.lock();
        if size > PIPE_MAX_SIZE && size > pipe.capacity && !privileged {
            return Err(VfsError::NotPermitted);
        }
        if size < pipe.used() {
            return Err(VfsError::Busy);
        }
        pipe.capacity = size;
        drop(pipe);
        pipe_ends_changed(&self.shared);
        Ok(size)
    }

    fn wait_ready(&self, write: bool, nonblock: bool) -> Result<(), VfsError> {
        let ready = |p: &PipeBuffer| {
            if write {
                p.readers == 0 || p.available_write() != 0
            } else {
                !p.reading && (p.writers == 0 || !p.queue.is_empty())
            }
        };
        let p = self.shared.lock();
        if ready(&p) {
            return Ok(());
        }
        if nonblock {
            return Err(VfsError::WouldBlock);
        }
        let wait = if write {
            p.writable.clone()
        } else {
            p.readable.clone()
        };
        drop(p);
        if wait.wait_interruptible(|| ready(&self.shared.lock()))
            == crate::sched::WaitResult::Interrupted
        {
            return Err(VfsError::Interrupted);
        }
        Ok(())
    }

    /// Commit only bytes accepted by the other endpoint. In particular an
    /// EFAULT or short socket write must not discard the rest of the pipe.
    pub(crate) fn splice_with(
        &self,
        write: bool,
        len: usize,
        nonblock: bool,
        transfer: impl FnOnce(&mut [u8]) -> Result<usize, VfsError>,
    ) -> Result<usize, VfsError> {
        let mut buf = Vec::new();
        loop {
            self.wait_ready(write, nonblock)?;
            let mut p = self.shared.lock();
            if write && p.readers == 0 {
                drop(p);
                crate::signal::raise_sigpipe();
                return Err(VfsError::BrokenPipe);
            }
            if !write && p.queue.is_empty() && p.writers == 0 {
                return Ok(0);
            }
            let n = len.min(PIPE_MAX_SIZE).min(if write {
                p.available_write()
            } else {
                p.readable_len()
            });
            if n == 0 {
                continue;
            }
            buf.try_reserve_exact(n).map_err(|_| VfsError::NoMemory)?;
            buf.resize(n, 0);
            if write {
                let reserve = p.reserved + n;
                p.queue
                    .try_reserve(reserve)
                    .map_err(|_| VfsError::NoMemory)?;
                p.reserved = reserve;
            } else {
                p.reading = true;
                p.peek(&mut buf);
            }
            drop(p);
            let result = transfer(&mut buf);
            let done = result.unwrap_or(0);
            let mut p = self.shared.lock();
            if write {
                p.reserved -= n;
                p.queue.extend(&buf[..done]);
            } else {
                p.reading = false;
                p.consume(done);
            }
            drop(p);
            pipe_ends_changed(&self.shared);
            return result;
        }
    }

    pub(crate) fn transfer_to(
        &self,
        out: &Self,
        len: usize,
        nonblock: bool,
        consume: bool,
    ) -> Result<usize, VfsError> {
        if self.same_pipe(out) {
            return Err(VfsError::InvalidArgument);
        }
        let nonblock = nonblock || self.is_nonblock() || out.is_nonblock();
        loop {
            self.wait_ready(false, nonblock)?;
            {
                let p = self.shared.lock();
                if p.queue.is_empty() && p.writers == 0 {
                    return Ok(0);
                }
            }
            out.wait_ready(true, nonblock)?;
            // A concurrent splice in the opposite direction takes the same locks in the same order.
            let forward = Arc::as_ptr(&self.shared) < Arc::as_ptr(&out.shared);
            let (a, b) = if forward { (self, out) } else { (out, self) };
            // IRQ-saving guards must also be dropped in reverse order.
            let mut first = a.shared.lock();
            let mut second = b.shared.lock();
            let (src, dst) = if forward {
                (&mut first, &mut second)
            } else {
                (&mut second, &mut first)
            };
            if dst.readers == 0 {
                drop(second);
                drop(first);
                crate::signal::raise_sigpipe();
                return Err(VfsError::BrokenPipe);
            }
            let n = len
                .min(src.readable_len())
                .min(dst.available_write())
                .min(PIPE_MAX_SIZE);
            if n == 0 {
                continue;
            }
            // tee/splice preserve packet markers, including partial buffers.
            let mut n = n;
            let mut space = dst.available_write();
            let mut prev = 0;
            for &(a, b) in &src.packets {
                if a >= n {
                    break;
                }
                space -= a - prev;
                if space < PIPE_BUF {
                    n = a;
                    break;
                }
                space -= PIPE_BUF;
                prev = b;
                n = n.min(b + space);
            }
            if n == 0 {
                return Err(VfsError::WouldBlock);
            }
            dst.packets
                .try_reserve(src.packets.len())
                .map_err(|_| VfsError::NoMemory)?;
            let reserve = n + dst.reserved;
            dst.queue
                .try_reserve(reserve)
                .map_err(|_| VfsError::NoMemory)?;
            let base = dst.queue.len();
            for &(a, b) in &src.packets {
                if a >= n {
                    break;
                }
                dst.packets.push_back((base + a, base + b.min(n)));
            }
            let (a, b) = src.queue.as_slices();
            let split = n.min(a.len());
            dst.queue.extend(&a[..split]);
            dst.queue.extend(&b[..n - split]);
            if consume {
                src.consume(n);
            }
            drop(second);
            drop(first);
            if consume {
                pipe_ends_changed(&self.shared);
            }
            pipe_ends_changed(&out.shared);
            return Ok(n);
        }
    }
}

impl Inode for PipeEndInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let len = self.shared.lock().queue.len() as u64;
        Ok(Stat::simple(self.ino, InodeKind::Fifo, 0o600, len))
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if !self.can_read {
            return Err(VfsError::BadFileDescriptor);
        }
        pipe_read(&self.shared, self.nonblock.load(Ordering::Acquire), buf)
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if !self.can_write {
            return Err(VfsError::BadFileDescriptor);
        }
        let direct = self.direct.load(Ordering::Acquire);
        let nonblock = self.nonblock.load(Ordering::Acquire);
        let mut written = 0;
        loop {
            match pipe_write(&self.shared, nonblock, direct, &buf[written..]) {
                Ok(n) => written += n,
                Err(_) if written > 0 => return Ok(written),
                Err(e) => return Err(e),
            }
            // A blocking packet write can span more pages than the ring.
            if !direct || nonblock || written == buf.len() {
                return Ok(written);
            }
        }
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(Arc::as_ptr(&self.shared));
    }

    fn poll(&self) -> u32 {
        let pipe = self.shared.lock();
        let mut events = 0;
        if self.can_write {
            if pipe.readers == 0 {
                events |= 0x08; // POLLERR
            }
            let required = if self.direct.load(Ordering::Acquire) {
                PIPE_BUF
            } else {
                1
            };
            if pipe.available_write() >= required {
                events |= 0x04; // POLLOUT
            }
        }
        if self.can_read {
            if pipe.readable_len() != 0 {
                events |= 0x01; // POLLIN
            }
            if pipe.writers == 0 {
                events |= 0x10; // POLLHUP
            }
        }
        events
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.nonblock.store(nonblock, Ordering::Release);
        Ok(())
    }

    /// Linux `pipe_ioctl()`: `FIONREAD` on either end stores the bytes held in
    /// the pipe ring as an `int`; every other request is `ENOTTY`.
    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        const FIONREAD: u64 = 0x541B;
        if cmd != FIONREAD {
            return Err(VfsError::NotATty);
        }
        let count = self.shared.lock().queue.len();
        crate::user::uaccess::write_value(arg, &(count as i32))?;
        Ok(0)
    }
}

impl Drop for PipeEndInode {
    fn drop(&mut self) {
        let mut pipe = self.shared.lock();
        if self.can_write {
            pipe.writers = pipe.writers.saturating_sub(1);
        }
        if self.can_read {
            pipe.readers = pipe.readers.saturating_sub(1);
        }
        if pipe.readers == 0 && pipe.writers == 0 {
            pipe.queue = VecDeque::new();
            pipe.capacity = 64 * 1024;
        }
        drop(pipe);
        pipe_ends_changed(&self.shared);
    }
}

pub fn create_pipe_pair() -> (Arc<OpenFile>, Arc<OpenFile>) {
    create_pipe_pair_with_flags(0)
}

pub fn create_pipe_pair_with_flags(extra_flags: u32) -> (Arc<OpenFile>, Arc<OpenFile>) {
    let status_flags = extra_flags & abi::O_NONBLOCK;
    let shared = Arc::new(SpinLock::new(PipeBuffer::new(1, 1)));
    let r_ino = super::tree::ino();
    let w_ino = r_ino;
    let nonblock = status_flags & abi::O_NONBLOCK != 0;
    let read_inode: Arc<dyn Inode> = Arc::new(PipeEndInode {
        shared: shared.clone(),
        can_read: true,
        can_write: false,
        nonblock: AtomicBool::new(nonblock),
        direct: AtomicBool::new(false),
        ino: r_ino,
    });
    let write_inode: Arc<dyn Inode> = Arc::new(PipeEndInode {
        shared,
        can_read: false,
        can_write: true,
        nonblock: AtomicBool::new(nonblock),
        direct: AtomicBool::new(extra_flags & abi::O_DIRECT != 0),
        ino: w_ino,
    });
    let reader = Arc::new(OpenFile::new(
        read_inode,
        alloc::format!("pipe:[{}]", r_ino),
        abi::O_RDONLY | status_flags,
    ));
    let writer = Arc::new(OpenFile::new(
        write_inode,
        alloc::format!("pipe:[{}]", w_ino),
        abi::O_WRONLY | status_flags | (extra_flags & abi::O_DIRECT),
    ));
    (reader, writer)
}

/// Kernel open file description (`struct file` in Linux).
pub struct OpenFile {
    pub inode: Arc<dyn Inode>,
    pub abs_path: String,
    flags: SpinLock<u32>,
    /// Held across file I/O, which may sleep, to serialize the file position.
    offset: Mutex<u64>,
    /// `flock` key held by this description, released when it is destroyed.
    flock_key: SpinLock<Option<(u64, u64)>>,
    /// Whether an inotify watch could see this file's events, cached as
    /// `generation << 1 | watched` against the inotify watch-set generation.
    watched: AtomicU64,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        if let Some(key) = *self.flock_key.lock() {
            crate::syscall::flock_release(key, self as *const Self as u64);
        }
        // fsnotify_close(): FMODE_WRITE decides CLOSE_WRITE over CLOSE_NOWRITE.
        use crate::ipc::inotify::{IN_CLOSE_NOWRITE, IN_CLOSE_WRITE};
        let mask = if self.can_write() {
            IN_CLOSE_WRITE
        } else {
            IN_CLOSE_NOWRITE
        };
        self.fsnotify_inode(mask);
    }
}

impl OpenFile {
    pub(crate) fn pipe(&self) -> Option<&PipeEndInode> {
        (&*self.inode as &dyn core::any::Any).downcast_ref()
    }
    pub fn track_flock(&self, key: (u64, u64)) {
        *self.flock_key.lock() = Some(key);
    }

    pub fn new(inode: Arc<dyn Inode>, abs_path: String, flags: u32) -> Self {
        Self {
            inode,
            abs_path,
            flags: SpinLock::new(flags),
            offset: Mutex::new(0),
            flock_key: SpinLock::new(None),
            watched: AtomicU64::new(0),
        }
    }

    /// Whether a file event on this description reaches any inotify watch.
    /// `fsnotify_file()` never reports for `O_PATH` descriptors.
    fn fsnotify_wanted(&self) -> bool {
        use crate::ipc::inotify;
        if !self.abs_path.starts_with('/') || self.flags() & abi::O_PATH != 0 {
            return false;
        }
        let generation = inotify::generation();
        let cached = self.watched.load(Ordering::Acquire);
        if cached >> 1 == generation {
            return cached & 1 != 0;
        }
        let watched = inotify::watched(&self.abs_path);
        self.watched
            .store(generation << 1 | u64::from(watched), Ordering::Release);
        watched
    }

    /// Report a file event on this description (`fsnotify_file()`).
    pub fn fsnotify(&self, mask: u32) {
        if self.fsnotify_wanted() {
            crate::ipc::inotify::notify(&self.abs_path, mask);
        }
    }

    /// [`Self::fsnotify`], adding `IN_ISDIR` for a directory.
    pub fn fsnotify_inode(&self, mask: u32) {
        if self.fsnotify_wanted() {
            crate::ipc::inotify::notify_inode(&self.abs_path, mask, &*self.inode);
        }
    }

    pub fn flags(&self) -> u32 {
        *self.flags.lock()
    }

    pub fn set_flags(&self, new_flags: u32) -> Result<(), VfsError> {
        let mut f = self.flags.lock();
        let updated = (*f & abi::O_ACCMODE) | (new_flags & !abi::O_ACCMODE);
        if let Some(pipe) = self.pipe() {
            pipe.direct
                .store(updated & abi::O_DIRECT != 0, Ordering::Release);
        }
        *f = updated;
        self.inode.set_nonblock(updated & abi::O_NONBLOCK != 0)?;
        Ok(())
    }

    pub fn offset(&self) -> u64 {
        *self.offset.lock()
    }

    pub fn can_read(&self) -> bool {
        let flags = self.flags();
        if flags & abi::O_PATH != 0 {
            return false;
        }
        let mode = flags & abi::O_ACCMODE;
        mode == abi::O_RDONLY || mode == abi::O_RDWR
    }

    pub fn can_write(&self) -> bool {
        let flags = self.flags();
        if flags & abi::O_PATH != 0 {
            return false;
        }
        let mode = flags & abi::O_ACCMODE;
        mode == abi::O_WRONLY || mode == abi::O_RDWR
    }

    pub fn read(&self, buf: &mut [u8]) -> Result<usize, VfsError> {
        if !self.can_read() {
            return Err(VfsError::BadFileDescriptor);
        }
        let meta = self.inode.metadata()?;
        if meta.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        let n = if matches!(meta.kind, InodeKind::Regular | InodeKind::BlockDevice) {
            let mut off = self.offset.lock();
            let n = self.inode.read_at(*off, buf)?;
            *off = off.saturating_add(n as u64);
            n
        } else {
            // Sockets, pipes and character devices may block; their inode offset
            // is unused, so never hold the open-file offset lock across the call.
            self.inode.read_at(0, buf)?
        };
        // vfs_read(): fsnotify_access() once something was read.
        if n > 0 {
            self.fsnotify(crate::ipc::inotify::IN_ACCESS);
        }
        Ok(n)
    }

    pub fn write(&self, buf: &[u8]) -> Result<usize, VfsError> {
        if !self.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        let meta = self.inode.metadata()?;
        if meta.kind == InodeKind::Regular
            && self.abs_path.starts_with('/')
            && crate::vfs::path_read_only(&self.abs_path)
        {
            return Err(VfsError::ReadOnlyFs);
        }
        if meta.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        let n = if matches!(meta.kind, InodeKind::Regular | InodeKind::BlockDevice) {
            let mut off = self.offset.lock();
            if (self.flags() & abi::O_APPEND) != 0 {
                *off = meta.size;
            }
            let n = self.inode.write_at(*off, buf)?;
            *off = off.saturating_add(n as u64);
            n
        } else {
            // Blocking socket/pipe writes must not hold up other users of the position.
            self.inode.write_at(0, buf)?
        };
        // vfs_write(): fsnotify_modify() once something was written.
        if n > 0 {
            self.fsnotify(crate::ipc::inotify::IN_MODIFY);
        }
        Ok(n)
    }

    pub fn pread(&self, pos: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if !self.can_read() {
            return Err(VfsError::BadFileDescriptor);
        }
        let meta = self.inode.metadata()?;
        if meta.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        if matches!(
            meta.kind,
            InodeKind::Fifo | InodeKind::Socket | InodeKind::CharDevice
        ) {
            return Err(VfsError::IllegalSeek);
        }
        let n = self.inode.read_at(pos, buf)?;
        if n > 0 {
            self.fsnotify(crate::ipc::inotify::IN_ACCESS);
        }
        Ok(n)
    }

    pub fn pwrite(&self, pos: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if !self.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        let meta = self.inode.metadata()?;
        if meta.kind == InodeKind::Regular
            && self.abs_path.starts_with('/')
            && crate::vfs::path_read_only(&self.abs_path)
        {
            return Err(VfsError::ReadOnlyFs);
        }
        if meta.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        if matches!(
            meta.kind,
            InodeKind::Fifo | InodeKind::Socket | InodeKind::CharDevice
        ) {
            return Err(VfsError::IllegalSeek);
        }
        let n = self.inode.write_at(pos, buf)?;
        if n > 0 {
            self.fsnotify(crate::ipc::inotify::IN_MODIFY);
        }
        Ok(n)
    }

    pub fn seek(&self, offset: i64, whence: u32) -> Result<u64, VfsError> {
        let meta = self.inode.metadata()?;
        if matches!(meta.kind, InodeKind::Fifo | InodeKind::Socket) {
            return Err(VfsError::IllegalSeek);
        }
        if meta.kind == InodeKind::CharDevice {
            return self.inode.seek(offset, whence);
        }
        let mut cur = self.offset.lock();
        let base: i64 = match whence {
            abi::SEEK_SET => 0,
            abi::SEEK_CUR => *cur as i64,
            abi::SEEK_END => meta.size as i64,
            _ => return Err(VfsError::InvalidArgument),
        };
        let target = base.checked_add(offset).ok_or(VfsError::InvalidArgument)?;
        if target < 0 {
            return Err(VfsError::InvalidArgument);
        }
        *cur = target as u64;
        Ok(*cur)
    }

    pub fn getdents(
        &self,
        out_buf: &mut [u8],
        legacy: bool,
        copy: impl FnOnce(&[u8]) -> Result<(), VfsError>,
    ) -> Result<usize, VfsError> {
        let entries: Vec<DirEntry> = super::readdir_with_mounts(&self.abs_path, &self.inode)?;
        // iterate_dir(): fsnotify_access() on every pass over a live directory.
        self.fsnotify(crate::ipc::inotify::IN_ACCESS | crate::ipc::inotify::IN_ISDIR);
        // Directory cookies are shared by getdents, getdents64 and lseek.
        let mut cursor = self.offset.lock();
        let index = *cursor as usize;
        if index >= entries.len() {
            return Ok(0);
        }
        let (written, consumed) = abi::encode_dirents(&entries, index, out_buf, legacy);
        if written == 0 {
            return Err(VfsError::InvalidArgument);
        }
        copy(&out_buf[..written])?;
        *cursor += consumed as u64;
        Ok(written)
    }
}

#[derive(Clone)]
pub struct FdEntry {
    pub file: Arc<OpenFile>,
    pub cloexec: bool,
}

/// Per-process file descriptor table (`struct files_struct`).  The working
/// directory lives in the task's separate `FsContext` (`struct fs_struct`).
#[derive(Clone)]
pub struct FileDescriptorTable {
    entries: Vec<Option<FdEntry>>,
}

impl Default for FileDescriptorTable {
    fn default() -> Self {
        Self::new_with_stdio()
    }
}

impl FileDescriptorTable {
    pub(super) fn open_files(&self) -> impl Iterator<Item = &Arc<OpenFile>> {
        self.entries.iter().flatten().map(|entry| &entry.file)
    }

    pub fn new_with_stdio() -> Self {
        let console: Arc<dyn Inode> = Arc::new(ConsoleInode::new());
        let stdin = Arc::new(OpenFile::new(
            console.clone(),
            String::from("/dev/console"),
            abi::O_RDONLY,
        ));
        let stdout = Arc::new(OpenFile::new(
            console.clone(),
            String::from("/dev/console"),
            abi::O_WRONLY,
        ));
        let stderr = Arc::new(OpenFile::new(
            console,
            String::from("/dev/console"),
            abi::O_WRONLY,
        ));

        let mut entries = Vec::with_capacity(16);
        entries.push(Some(FdEntry {
            file: stdin,
            cloexec: false,
        }));
        entries.push(Some(FdEntry {
            file: stdout,
            cloexec: false,
        }));
        entries.push(Some(FdEntry {
            file: stderr,
            cloexec: false,
        }));

        Self { entries }
    }

    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn snapshot(&self) -> Vec<(usize, FdEntry)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.clone().map(|e| (i, e)))
            .collect()
    }
    pub fn close_on_exec(&mut self) {
        for slot in &mut self.entries {
            if slot.as_ref().is_some_and(|e| e.cloexec) {
                *slot = None;
            }
        }
    }
    pub fn take_all(&mut self) -> Vec<Option<FdEntry>> {
        core::mem::take(&mut self.entries)
    }
    pub fn close_all(&mut self) {
        let _ = self.take_all();
    }

    /// One past the highest descriptor slot the table has ever grown to.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, fd: usize) -> Option<FdEntry> {
        self.entries.get(fd).and_then(|slot| slot.clone())
    }

    /// Lowest free descriptor at or above `min_fd` and below the caller's
    /// `RLIMIT_NOFILE` (Linux `alloc_fd`): `EMFILE` when none is left, and
    /// `EINVAL` for an `F_DUPFD` floor at or past the limit.
    pub fn alloc_fd(&mut self, min_fd: usize, entry: FdEntry) -> Result<usize, VfsError> {
        let end = fd_limit();
        if min_fd >= end {
            return Err(if min_fd == 0 {
                VfsError::TooManyOpenFiles
            } else {
                VfsError::InvalidArgument
            });
        }
        for (idx, slot) in self.entries.iter_mut().enumerate().take(end).skip(min_fd) {
            if slot.is_none() {
                *slot = Some(entry);
                return Ok(idx);
            }
        }
        while self.entries.len() < min_fd {
            self.entries.push(None);
        }
        if self.entries.len() >= end {
            return Err(VfsError::TooManyOpenFiles);
        }
        let fd = self.entries.len();
        self.entries.push(Some(entry));
        Ok(fd)
    }

    /// `dup2`/`dup3` target: `EBADF` at or past the caller's `RLIMIT_NOFILE`.
    pub fn insert_at(&mut self, fd: usize, entry: FdEntry) -> Result<usize, VfsError> {
        if fd >= fd_limit() {
            return Err(VfsError::BadFileDescriptor);
        }
        while self.entries.len() <= fd {
            self.entries.push(None);
        }
        self.entries[fd] = Some(entry);
        Ok(fd)
    }

    pub fn set_cloexec(&mut self, fd: usize, cloexec: bool) -> Result<(), VfsError> {
        let slot = self
            .entries
            .get_mut(fd)
            .and_then(|s| s.as_mut())
            .ok_or(VfsError::BadFileDescriptor)?;
        slot.cloexec = cloexec;
        Ok(())
    }

    pub fn close(&mut self, fd: usize) -> Result<(), VfsError> {
        let slot = self
            .entries
            .get_mut(fd)
            .ok_or(VfsError::BadFileDescriptor)?;
        if slot.take().is_none() {
            return Err(VfsError::BadFileDescriptor);
        }
        Ok(())
    }
}

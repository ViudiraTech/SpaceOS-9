/*
 *
 *       src/ipc/epoll.rs
 *       Linux epoll interest lists, level/edge triggering and oneshot
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Readiness is recomputed from each inode's `poll` on every wait. Level
//! triggering reports every ready wait, edge triggering reports only newly-set
//! bits and fresh I/O notifications, and EPOLLONESHOT disables an interest
//! until `EPOLL_CTL_MOD` re-arms it.
//!
//! An interest belongs to an open file description, not to a descriptor, and
//! lasts until that description is released (Linux `eventpoll_release`): the
//! file lists the instances that watch it and leaves them when dropped. An
//! instance keeps its wait-queue registrations between waits, so waiting again
//! on the same files does not have to file them anew.

use crate::{
    ipc::pollwait::{PollSources, PollWait},
    sync::SpinLock,
    user::uaccess,
    vfs::{self, Inode, InodeKind, OpenFile, Stat, VfsError},
};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

pub const EPOLLIN: u32 = 0x001;
pub const EPOLLPRI: u32 = 0x002;
pub const EPOLLOUT: u32 = 0x004;
pub const EPOLLERR: u32 = 0x008;
pub const EPOLLHUP: u32 = 0x010;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLLEXCLUSIVE: u32 = 1 << 28;
pub const EPOLLWAKEUP: u32 = 1 << 29;
pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;

pub const EPOLL_CTL_ADD: u32 = 1;
pub const EPOLL_CTL_DEL: u32 = 2;
pub const EPOLL_CTL_MOD: u32 = 3;

/// `struct epoll_event` is packed on x86-64 only.
pub const EPOLL_EVENT_SIZE: usize = if cfg!(target_arch = "x86_64") { 12 } else { 16 };
/// Where its `data` starts.
pub const EPOLL_EVENT_DATA: usize = EPOLL_EVENT_SIZE - 8;
const MAX_WAIT_EVENTS: usize = 1024;
const MAX_NESTING: usize = 4;

struct Interest {
    fd: i32,
    /// Identifies the open file. Valid while the interest exists, because the
    /// file removes the interest before it is freed.
    file: *const OpenFile,
    description: alloc::sync::Weak<OpenFile>,
    inode: Arc<dyn Inode>,
    events: u32,
    data: u64,
    enabled: bool,
    pending_edges: u32,
    last_ready: u32,
    last_read_generation: u64,
    last_write_generation: u64,
}

// SAFETY: `file` is only compared, never dereferenced.
unsafe impl Send for Interest {}

#[derive(Default)]
struct Interests {
    list: Vec<Interest>,
    /// Where the next scan starts, so that a caller who takes fewer events than
    /// are ready gets the others next time.
    next: usize,
}

impl Interests {
    fn position(&self, fd: i32, file: *const OpenFile) -> Option<usize> {
        self.list
            .iter()
            .position(|interest| interest.fd == fd && core::ptr::eq(interest.file, file))
    }
}

pub struct EpollInstance {
    interests: SpinLock<Interests>,
    /// The wait of the last caller, still registered with every source.
    spare_wait: SpinLock<Option<PollWait>>,
    nonblock: AtomicBool,
    ino: u64,
}

impl EpollInstance {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            interests: SpinLock::new(Interests::default()),
            spare_wait: SpinLock::new(None),
            nonblock: AtomicBool::new(false),
            ino: vfs::tree::ino(),
        })
    }

    pub fn set_nonblock(&self, nonblock: bool) {
        self.nonblock.store(nonblock, Ordering::Release);
    }

    fn file_of(&self, fd: i32) -> Result<Arc<OpenFile>, VfsError> {
        if fd < 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        vfs::current_fd_table()
            .read()
            .get(fd as usize)
            .map(|entry| entry.file)
            .ok_or(VfsError::BadFileDescriptor)
    }

    /// The address of the `offset`th open file watched as number `fd`.
    pub fn target(&self, fd: i32, offset: usize) -> Option<usize> {
        let interests = self.interests.lock();
        let mut same = interests.list.iter().filter(|interest| interest.fd == fd);
        same.nth(offset).map(|interest| interest.file as usize)
    }

    pub(crate) fn fdinfo(&self, out: &mut alloc::string::String) {
        use core::fmt::Write;
        // Offset and metadata access may sleep. Never hold the interest lock
        // across them or the final release of a watched file.
        let snapshot: Vec<_> = self
            .interests
            .lock()
            .list
            .iter()
            .map(|i| {
                let events = if i.enabled {
                    i.events | EPOLLERR | EPOLLHUP
                } else {
                    i.events & (EPOLLWAKEUP | EPOLLONESHOT | EPOLLET | EPOLLEXCLUSIVE)
                };
                (i.fd, events, i.data, i.description.clone())
            })
            .collect();
        for (fd, events, data, weak) in snapshot {
            let Some(file) = weak.upgrade() else { continue };
            if let Ok(stat) = file.inode.metadata() {
                let _ = writeln!(
                    out,
                    "tfd: {fd:8} events: {events:8x} data: {data:16x}  pos:{} ino:{:x} sdev:{:x}",
                    file.offset() as i64,
                    stat.ino,
                    stat.dev
                );
            }
        }
    }

    pub fn control(self: &Arc<Self>, op: u32, fd: i32, event: u64) -> Result<(), VfsError> {
        let result = self.apply_control(op, fd, event);
        crate::ipc::wake_object(Arc::as_ptr(self));
        result
    }

    fn apply_control(self: &Arc<Self>, op: u32, fd: i32, event: u64) -> Result<(), VfsError> {
        let file = self.file_of(fd)?;
        match op {
            EPOLL_CTL_ADD => {
                let (events, data) = read_event(event)?;
                if inode_ptr(&file.inode) == Arc::as_ptr(self) as *const () {
                    return Err(VfsError::InvalidArgument);
                }
                if let Some(instance) = as_epoll(&file.inode)
                    && instance.transitively_contains(Arc::as_ptr(self) as *const (), 0)
                {
                    return Err(VfsError::TooManySymlinks);
                }
                let interest = Interest {
                    fd,
                    file: Arc::as_ptr(&file),
                    description: Arc::downgrade(&file),
                    inode: file.inode.clone(),
                    events,
                    data,
                    enabled: true,
                    pending_edges: 0,
                    last_ready: 0,
                    last_read_generation: 0,
                    last_write_generation: 0,
                };
                {
                    let mut interests = self.interests.lock();
                    if interests.position(fd, Arc::as_ptr(&file)).is_some() {
                        return Err(VfsError::AlreadyExists);
                    }
                    interests.list.push(interest);
                }
                // `file` is held here, so it cannot be released in between.
                file.watched_by(Arc::downgrade(self));
                Ok(())
            }
            EPOLL_CTL_MOD => {
                let (events, data) = read_event(event)?;
                let mut interests = self.interests.lock();
                let index = interests
                    .position(fd, Arc::as_ptr(&file))
                    .ok_or(VfsError::NotFound)?;
                let interest = &mut interests.list[index];
                interest.events = events;
                interest.data = data;
                interest.enabled = true;
                interest.pending_edges = 0;
                interest.last_ready = 0;
                interest.last_read_generation = 0;
                interest.last_write_generation = 0;
                Ok(())
            }
            EPOLL_CTL_DEL => {
                let (removed, last) = {
                    let mut interests = self.interests.lock();
                    let index = interests
                        .position(fd, Arc::as_ptr(&file))
                        .ok_or(VfsError::NotFound)?;
                    let removed = interests.list.remove(index);
                    let last = !interests
                        .list
                        .iter()
                        .any(|interest| core::ptr::eq(interest.file, removed.file));
                    (removed, last)
                };
                drop(removed);
                if last {
                    file.unwatched_by(self);
                }
                Ok(())
            }
            _ => Err(VfsError::InvalidArgument),
        }
    }

    /// `file` is being released: forget it. Called by the file itself.
    pub(crate) fn release(&self, file: *const OpenFile) {
        let mut released = Vec::new();
        let mut interests = self.interests.lock();
        let mut index = 0;
        while index < interests.list.len() {
            if core::ptr::eq(interests.list[index].file, file) {
                released.push(interests.list.remove(index));
            } else {
                index += 1;
            }
        }
        drop(interests);
    }

    // A parent epoll polling a child must see the same ready list as
    // epoll_wait, without consuming its edges. A poll method may itself
    // acknowledge an event (e.g. /proc/self/mountinfo).
    fn ready_mask(interest: &mut Interest) -> u32 {
        let ready = interest.inode.poll() & (interest.events | EPOLLERR | EPOLLHUP);
        if interest.events & EPOLLET == 0 {
            return ready;
        }
        let generation = interest.inode.poll_read_generation();
        interest.pending_edges |= ready & !interest.last_ready;
        if generation != interest.last_read_generation {
            interest.pending_edges |= ready & EPOLLIN;
        }
        let writes = interest.inode.poll_write_generation();
        if writes != interest.last_write_generation {
            interest.pending_edges |= ready & EPOLLOUT;
        }
        interest.last_write_generation = writes;
        interest.last_ready = ready;
        interest.last_read_generation = generation;
        // An edge reports everything that is ready, not only what is new.
        if interest.pending_edges != 0 {
            ready
        } else {
            0
        }
    }

    pub fn wait(&self, events_pointer: u64, maxevents: u32, timeout_ms: i64) -> i64 {
        if maxevents == 0 {
            return -crate::vfs::abi::EINVAL;
        }
        let deadline = if timeout_ms < 0 {
            u64::MAX
        } else {
            crate::time::uptime_micros().saturating_add((timeout_ms as u64).saturating_mul(1000))
        };
        let mut wait = self.spare_wait.lock().take().unwrap_or_else(PollWait::new);
        let result = self.wait_with(&mut wait, events_pointer, maxevents, deadline);
        if wait.registered() {
            let mut spare = self.spare_wait.lock();
            if spare.is_none() {
                *spare = Some(wait);
            }
        }
        result
    }

    fn wait_with(
        &self,
        wait: &mut PollWait,
        events_pointer: u64,
        maxevents: u32,
        deadline: u64,
    ) -> i64 {
        let limit = (maxevents as usize).min(MAX_WAIT_EVENTS);
        loop {
            wait.arm_with(|sources| {
                if deadline != u64::MAX {
                    sources.expire_at(deadline);
                }
                self.gather_sources(sources);
            });
            let output = self.collect(limit);
            if !output.is_empty() {
                if let Err(error) = uaccess::write(events_pointer, &output) {
                    return error.to_errno();
                }
                return (output.len() / EPOLL_EVENT_SIZE) as i64;
            }
            if crate::time::uptime_micros() >= deadline {
                return 0;
            }
            if crate::signal::pending_for_current() {
                return -crate::vfs::abi::EINTR;
            }
            wait.sleep();
        }
    }

    /// Up to `limit` event records, consuming the edges they report.
    fn collect(&self, limit: usize) -> Vec<u8> {
        let mut output = Vec::new();
        let mut interests = self.interests.lock();
        let count = interests.list.len();
        let start = if interests.next < count {
            interests.next
        } else {
            0
        };
        for index in (start..count).chain(0..start) {
            let interest = &mut interests.list[index];
            if !interest.enabled {
                continue;
            }
            let report = Self::ready_mask(interest);
            interest.pending_edges = 0;
            if report == 0 {
                continue;
            }
            if interest.events & EPOLLONESHOT != 0 {
                interest.enabled = false;
            }
            let mut record = [0; EPOLL_EVENT_SIZE];
            record[..4].copy_from_slice(&report.to_le_bytes());
            record[EPOLL_EVENT_DATA..].copy_from_slice(&interest.data.to_le_bytes());
            output.extend_from_slice(&record);
            if output.len() >= limit * EPOLL_EVENT_SIZE {
                interests.next = index + 1;
                break;
            }
        }
        output
    }

    fn gather_sources(&self, sources: &mut PollSources) {
        // EPOLL_CTL from another thread announces itself through this object.
        sources.object(self as *const Self);
        for interest in &self.interests.lock().list {
            if interest.enabled {
                interest.inode.poll_sources(sources);
            }
        }
    }

    fn transitively_contains(&self, target: *const (), depth: usize) -> bool {
        if depth > MAX_NESTING {
            return true;
        }
        let interests = self.interests.lock();
        for interest in &interests.list {
            if inode_ptr(&interest.inode) == target {
                return true;
            }
            if let Some(inner) = as_epoll(&interest.inode)
                && inner.transitively_contains(target, depth + 1)
            {
                return true;
            }
        }
        false
    }
}

fn inode_ptr(inode: &Arc<dyn Inode>) -> *const () {
    Arc::as_ptr(inode) as *const ()
}

fn as_epoll(inode: &Arc<dyn Inode>) -> Option<Arc<EpollInstance>> {
    let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
    any.downcast::<EpollInstance>().ok()
}

fn read_event(pointer: u64) -> Result<(u32, u64), VfsError> {
    let mut bytes = [0; EPOLL_EVENT_SIZE];
    uaccess::read(pointer, &mut bytes)?;
    let events = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let data = u64::from_le_bytes(bytes[EPOLL_EVENT_DATA..].try_into().unwrap());
    Ok((events, data))
}

impl Inode for EpollInstance {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::CharDevice, 0o600, 0))
    }

    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<usize, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn poll_sources(&self, sources: &mut PollSources) {
        self.gather_sources(sources);
    }

    /// Whatever is news for one of the files is news for this one.
    fn poll_read_generation(&self) -> u64 {
        self.interests
            .lock()
            .list
            .iter()
            .filter(|interest| interest.enabled)
            .fold(0u64, |sum, interest| {
                sum.wrapping_add(interest.inode.poll_read_generation())
                    .wrapping_add(interest.inode.poll_write_generation())
            })
    }

    fn poll(&self) -> u32 {
        let mut interests = self.interests.lock();
        for interest in &mut interests.list {
            if !interest.enabled {
                continue;
            }
            if Self::ready_mask(interest) != 0 {
                return EPOLLIN;
            }
        }
        0
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.set_nonblock(nonblock);
        Ok(())
    }
}

/// Resolve an epoll fd to its instance.
pub fn instance(fd: u64) -> Result<Arc<EpollInstance>, VfsError> {
    if fd > i32::MAX as u64 {
        return Err(VfsError::BadFileDescriptor);
    }
    let inode = vfs::current_fd_table()
        .read()
        .get(fd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file
        .inode
        .clone();
    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    any.downcast::<EpollInstance>()
        .map_err(|_| VfsError::InvalidArgument)
}

pub fn create(flags: u32) -> Result<Arc<EpollInstance>, VfsError> {
    // Linux epoll_create1 accepts only EPOLL_CLOEXEC (= O_CLOEXEC).
    if flags & !crate::vfs::abi::O_CLOEXEC != 0 {
        return Err(VfsError::InvalidArgument);
    }
    Ok(EpollInstance::new())
}

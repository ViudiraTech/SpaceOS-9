//! Linux userfaultfd for missing pages in private anonymous mappings.
use crate::{
    sched,
    sync::{Mutex, SpinLock},
    user::{UserAddressSpace, uaccess},
    vfs::{self, FdEntry, Inode, InodeKind, OpenFile, Stat, VfsError as E, abi},
};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicBool, Ordering};

const API: u64 = 0xc018aa3f;
const REGISTER: u64 = 0xc020aa00;
const UNREGISTER: u64 = 0x8010aa01;
const WAKE: u64 = 0x8010aa02;
const COPY: u64 = 0xc028aa03;
const ZERO: u64 = 0xc020aa04;
const PAGE: u64 = 4096;

pub struct Queue {
    pending: SpinLock<BTreeMap<u64, Option<bool>>>,
    closed: AtomicBool,
    wait: sched::WaitQueue,
}
impl Queue {
    // Called with the address space locked, before a resolver can install the page.
    pub fn active(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
    pub fn enqueue(&self, page: u64, write: bool) {
        self.pending.lock().entry(page).or_insert(Some(write));
    }
    fn readable(&self) -> bool {
        self.pending.lock().values().any(Option::is_some)
    }
    pub fn sleep(&self, page: u64) -> Result<(), E> {
        self.wait.wake_all();
        super::wake_object(self as *const Self);
        if self.wait.wait_interruptible(|| {
            self.closed.load(Ordering::Acquire) || !self.pending.lock().contains_key(&page)
        }) == sched::WaitResult::Interrupted
        {
            return Err(E::Interrupted);
        }
        Ok(())
    }
    pub fn wake(&self, start: u64, end: u64) {
        self.pending.lock().retain(|p, _| !(start..end).contains(p));
        self.wait.wake_all();
    }
}
struct Descriptor {
    ino: u64,
    queue: Arc<Queue>,
    space: Weak<Mutex<UserAddressSpace>>,
    ready: AtomicBool,
    nonblock: AtomicBool,
}
impl Drop for Descriptor {
    fn drop(&mut self) {
        self.queue.closed.store(true, Ordering::Release);
        self.queue.wake(0, u64::MAX);
    }
}
impl Inode for Descriptor {
    fn metadata(&self) -> Result<Stat, E> {
        Ok(Stat::simple(self.ino, InodeKind::CharDevice, 0o600, 0))
    }
    fn set_nonblock(&self, v: bool) -> Result<(), E> {
        self.nonblock.store(v, Ordering::Release);
        Ok(())
    }
    fn poll_sources(&self, s: &mut super::pollwait::PollSources) {
        s.object(Arc::as_ptr(&self.queue));
    }
    fn poll(&self) -> u32 {
        if !self.ready.load(Ordering::Acquire) {
            8
        } else if self.queue.readable() {
            0x41
        } else {
            0
        }
    }
    fn read_at(&self, _: u64, buf: &mut [u8]) -> Result<usize, E> {
        if !self.ready.load(Ordering::Acquire) || buf.len() < 32 {
            return Err(E::InvalidArgument);
        }
        loop {
            let mut n = 0;
            for (&page, flag) in self.queue.pending.lock().iter_mut() {
                if let Some(write) = flag.take() {
                    let msg = &mut buf[n..n + 32];
                    msg.fill(0);
                    msg[0] = 0x12;
                    msg[8] = write as u8;
                    msg[16..24].copy_from_slice(&page.to_ne_bytes());
                    n += 32;
                    if n + 32 > buf.len() {
                        break;
                    }
                }
            }
            if n > 0 {
                return Ok(n);
            }
            if self.nonblock.load(Ordering::Acquire) {
                return Err(E::WouldBlock);
            }
            if self.queue.wait.wait_interruptible(|| self.queue.readable())
                == sched::WaitResult::Interrupted
            {
                return Err(E::Interrupted);
            }
        }
    }
    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, E> {
        let read = |off: u64| uaccess::read_value::<u64>(arg.checked_add(off).ok_or(E::Fault)?);
        if cmd == API {
            if read(0)? != 0xaa || read(8)? != 0 || self.ready.load(Ordering::Acquire) {
                return Err(E::InvalidArgument);
            }
            uaccess::write_value(arg, &[0xaau64, 0, (1 << 63) | 3])?;
            if self.ready.swap(true, Ordering::AcqRel) {
                return Err(E::InvalidArgument);
            }
            return Ok(0);
        }
        if !self.ready.load(Ordering::Acquire)
            || !matches!(cmd, REGISTER | UNREGISTER | WAKE | COPY | ZERO)
        {
            return Err(E::InvalidArgument);
        }
        let space = self.space.upgrade().ok_or(E::NoDevice)?;
        let start = read(0)?;
        let len = read(if cmd == COPY { 16 } else { 8 })?;
        let end = start.checked_add(len).ok_or(E::InvalidArgument)?;
        if len == 0
            || (start | len) & 4095 != 0
            || !UserAddressSpace::valid_range(start, len as usize)
        {
            return Err(E::InvalidArgument);
        }
        match cmd {
            REGISTER | UNREGISTER => {
                if cmd == REGISTER && read(16)? != 1 {
                    return Err(E::InvalidArgument);
                }
                space
                    .lock()
                    .register_faults(start, end, &self.queue, cmd == REGISTER)?;
                if cmd == REGISTER {
                    uaccess::write_value(arg.checked_add(24).ok_or(E::Fault)?, &0x1cu64)?;
                } else {
                    self.queue.wake(start, end)
                }
            }
            WAKE => self.queue.wake(start, end),
            _ => {
                let src = if cmd == COPY { read(8)? } else { 0 };
                let off = if cmd == COPY { 24 } else { 16 };
                let mode = read(off)?;
                if mode & !1 != 0 {
                    return Err(E::InvalidArgument);
                }
                let out = arg.checked_add(off + 8).ok_or(E::Fault)?;
                let mut data = alloc::vec![0u8;4096];
                let mut done = 0;
                let result = (|| -> Result<(), E> {
                    while done < len {
                        if cmd == COPY {
                            uaccess::read(src.checked_add(done).ok_or(E::Fault)?, &mut data)?;
                        }
                        space.lock().fill_fault(start + done, &self.queue, &data)?;
                        done += PAGE;
                    }
                    Ok(())
                })();
                if mode == 0 && done > 0 {
                    self.queue.wake(start, start + done)
                }
                let count = if done > 0 {
                    done as i64
                } else {
                    result.as_ref().err().map_or(0, |e| e.to_errno())
                };
                uaccess::write_value(out, &count)?;
                if done == 0 {
                    result?
                }
                if done < len {
                    return Err(E::WouldBlock);
                }
            }
        }
        Ok(0)
    }
}
pub fn create(flags: u32) -> i64 {
    if flags & !(abi::O_CLOEXEC | abi::O_NONBLOCK | 1) != 0 {
        return -abi::EINVAL;
    }
    if flags & 1 == 0 {
        return -abi::EPERM;
    }
    let space = match uaccess::current_space() {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let inode = Arc::new(Descriptor {
        ino: vfs::tree::ino(),
        queue: Arc::new(Queue {
            pending: SpinLock::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            wait: sched::WaitQueue::new(),
        }),
        space: Arc::downgrade(&space),
        ready: AtomicBool::new(false),
        nonblock: AtomicBool::new(flags & abi::O_NONBLOCK != 0),
    });
    let file = Arc::new(OpenFile::new(
        inode,
        "anon_inode:[userfaultfd]".into(),
        abi::O_RDWR | (flags & abi::O_NONBLOCK),
    ));
    vfs::fd::install(
        0,
        FdEntry {
            file,
            cloexec: flags & abi::O_CLOEXEC != 0,
        },
    )
    .map_or_else(|e| e.to_errno(), |fd| fd as i64)
}

/*
 *
 *       src/vfs/pipe.rs
 *       Pipes as rings of page buffers
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Pipes and the endpoints of FIFOs.
//!
//! As in Linux `fs/pipe.c`, a pipe is a ring with a fixed number of slots, each
//! holding part of one page. A small write goes into the last page while it
//! fits, a larger one gets pages of its own, and `tee`/`splice` between pipes
//! pass pages on without copying.
//!
//! User memory is only copied while the ring is unlocked, because that may
//! sleep. A writer reserves slots, fills its pages and then puts them in. A
//! reader takes pages out, copies them, and returns what could not be
//! delivered. One reader does so at a time, which keeps the bytes in order.

use super::{
    abi,
    fd::OpenFile,
    inode::{Inode, InodeKind, Stat, VfsError},
    special::Attributes,
};
use crate::{
    mm::pmm,
    sched::{WaitQueueHead, WaitResult},
    sync::SpinLock,
    user::uaccess::IoBuffer,
};
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, Ordering},
};

const PAGE: usize = 4096;
const DEFAULT_SLOTS: usize = 16;
/// `fs.pipe-max-size`: what an unprivileged user may ask for.
const PIPE_MAX_SIZE: usize = 1 << 20;
/// Most pages a writer fills before it hands them over, and a reader copies
/// before it returns their slots. A fraction of the default capacity, so that
/// both ends of a busy pipe copy at the same time instead of taking turns.
const BATCH: usize = 4;

/// Part of a page in the ring, holding a reference to the frame.
struct PipePage {
    frame: u64,
    offset: usize,
    length: usize,
    /// Written with `O_DIRECT`: read as a unit, the unread rest is dropped.
    packet: bool,
    /// Later writes may append to the page.
    mergeable: bool,
}

impl PipePage {
    fn new(packet: bool) -> Result<Self, VfsError> {
        Ok(Self {
            frame: pmm::alloc(1).ok_or(VfsError::NoMemory)?,
            offset: 0,
            length: 0,
            packet,
            mergeable: !packet,
        })
    }

    /// The first `length` bytes, sharing the page.
    fn share(&self, length: usize) -> Result<Self, VfsError> {
        pmm::retain(self.frame, 1).map_err(|_| VfsError::NoMemory)?;
        Ok(Self {
            frame: self.frame,
            offset: self.offset,
            length,
            packet: self.packet,
            mergeable: false,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: these bytes were written before the page got its length, and
        // nobody writes to them again: only the space behind is appended to.
        unsafe {
            core::slice::from_raw_parts(
                (pmm::phys_to_virt(self.frame) as *const u8).add(self.offset),
                self.length,
            )
        }
    }

    fn end(&self) -> usize {
        self.offset + self.length
    }

    /// Start of the free space behind the contents.
    fn tail(&mut self) -> *mut u8 {
        (pmm::phys_to_virt(self.frame) as *mut u8).wrapping_add(self.end())
    }

    fn append(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= PAGE - self.end());
        // SAFETY: free space inside the page, checked above.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.tail(), bytes.len()) };
        self.length += bytes.len();
    }
}

impl Drop for PipePage {
    fn drop(&mut self) {
        let _ = pmm::release(self.frame, 1);
    }
}

struct Ring {
    pages: VecDeque<PipePage>,
    /// Bytes in `pages`.
    bytes: usize,
    capacity: usize,
    /// Slots whose pages a writer is filling or a reader is copying.
    lent: usize,
    reading: bool,
    readers: u32,
    writers: u32,
    /// Number of writes, for edge-triggered epoll.
    writes: u64,
}

impl Ring {
    fn used(&self) -> usize {
        self.pages.len() + self.lent
    }

    fn free(&self) -> usize {
        self.capacity.saturating_sub(self.used())
    }

    fn readable(&self) -> bool {
        !self.reading && !self.pages.is_empty()
    }

    /// Nothing is left and nothing can come any more.
    fn ended(&self) -> bool {
        !self.reading && self.pages.is_empty() && self.writers == 0
    }

    fn push(&mut self, page: PipePage) {
        self.bytes += page.length;
        self.pages.push_back(page);
    }

    /// Append to the last page if that takes no further slot.
    fn merge(&mut self, bytes: &[u8]) -> bool {
        match self.pages.back_mut() {
            Some(last) if last.mergeable && last.end() + bytes.len() <= PAGE => {
                last.append(bytes);
                self.bytes += bytes.len();
                true
            }
            _ => false,
        }
    }
}

/// Pages on their way to a reader, each with the number of bytes to deliver.
/// Most reads take a single page, which needs no list.
#[derive(Default)]
struct Loan {
    first: Option<(PipePage, usize)>,
    rest: Vec<(PipePage, usize)>,
    /// The last page is still in the ring, and only its beginning is wanted.
    partial: bool,
}

impl Loan {
    fn push(&mut self, page: PipePage, count: usize) {
        if self.first.is_none() {
            self.first = Some((page, count));
        } else {
            self.rest.push((page, count));
        }
    }

    fn pop(&mut self) -> Option<(PipePage, usize)> {
        self.rest.pop().or_else(|| self.first.take())
    }

    fn iter(&self) -> impl Iterator<Item = &(PipePage, usize)> {
        self.first.iter().chain(&self.rest)
    }

    /// Number of bytes to deliver.
    fn total(&self) -> usize {
        self.iter().map(|(_, count)| count).sum()
    }
}

pub(crate) struct Pipe {
    ring: SpinLock<Ring>,
    /// Readers sleep here for data or for the last writer to close.
    readable: WaitQueueHead,
    /// Writers sleep here for space or for the last reader to close.
    writable: WaitQueueHead,
}

impl Pipe {
    pub(crate) fn new(readers: u32, writers: u32) -> Arc<Self> {
        Arc::new(Self {
            ring: SpinLock::new(Ring {
                pages: VecDeque::new(),
                bytes: 0,
                capacity: DEFAULT_SLOTS,
                lent: 0,
                reading: false,
                readers,
                writers,
                writes: 0,
            }),
            readable: WaitQueueHead::new(),
            writable: WaitQueueHead::new(),
        })
    }

    /// Data arrived.
    fn wake_readers(&self) {
        self.readable.wake_all_sync();
        crate::ipc::wake_object(self as *const Self);
    }

    /// Space appeared, or the turn passes to the next reader.
    fn wake_writers(&self) {
        self.writable.wake_all_sync();
        self.readable.wake_all_sync();
        crate::ipc::wake_object(self as *const Self);
    }

    /// An endpoint opened or closed: blocked readers may now see the end of the
    /// file and blocked writers EPIPE.
    fn ends_changed(&self) {
        self.readable.wake_all();
        self.writable.wake_all();
        crate::ipc::wake_object(self as *const Self);
    }

    /// Wait until `ready`, or fail with `WouldBlock` or `Interrupted`.
    fn wait(
        &self,
        queue: &WaitQueueHead,
        nonblock: bool,
        ready: impl Fn(&Ring) -> bool,
    ) -> Result<(), VfsError> {
        if nonblock {
            return Err(VfsError::WouldBlock);
        }
        match queue.wait_interruptible(|| ready(&self.ring.lock())) {
            WaitResult::Interrupted => Err(VfsError::Interrupted),
            _ => Ok(()),
        }
    }

    // ---- reading --------------------------------------------------------

    /// Take up to `wanted` bytes and `BATCH` pages out of the ring, or one packet if that comes
    /// first. `None` if there is nothing to take now.
    fn take(&self, wanted: usize) -> Result<Option<Loan>, VfsError> {
        let mut ring = self.ring.lock();
        if !ring.readable() {
            return Ok(None);
        }
        let mut loan = Loan::default();
        let mut left = wanted;
        while left != 0
            && loan.iter().count() < BATCH
            && let Some(front) = ring.pages.front()
        {
            // Stopping early for lack of memory is a short read.
            if loan.first.is_some() && loan.rest.try_reserve(1).is_err() {
                break;
            }
            let count = front.length.min(left);
            if count < front.length && !front.packet {
                match front.share(count) {
                    Ok(part) => loan.push(part, count),
                    Err(error) if loan.first.is_none() => return Err(error),
                    Err(_) => break,
                }
                loan.partial = true;
                break;
            }
            let page = ring.pages.pop_front().expect("just seen");
            ring.bytes -= page.length;
            ring.lent += 1;
            let packet = page.packet;
            loan.push(page, count);
            left -= count;
            if packet {
                break;
            }
        }
        ring.reading = true;
        Ok(Some(loan))
    }

    /// End the turn of the reader that got `loan`, of which the first
    /// `delivered` bytes arrived. The others go back to the ring, except for
    /// those of a packet that were not asked for.
    fn settle(&self, mut loan: Loan, delivered: usize) {
        {
            let mut ring = self.ring.lock();
            let mut start = loan.total();
            ring.lent -= loan.iter().count() - usize::from(loan.partial);
            // From the last page to the first, until all the rest arrived.
            while delivered < start || loan.partial {
                let Some((mut page, count)) = loan.pop() else {
                    break;
                };
                start -= count;
                let arrived = delivered.saturating_sub(start).min(count);
                if loan.partial {
                    loan.partial = false;
                    let front = ring.pages.front_mut().expect("shared with the loan");
                    front.offset += arrived;
                    front.length -= arrived;
                    ring.bytes -= arrived;
                } else {
                    page.offset += arrived;
                    page.length -= arrived;
                    ring.bytes += page.length;
                    ring.pages.push_front(page);
                }
            }
            ring.reading = false;
        }
        // The pages that were read are released without the lock.
        drop(loan);
        self.wake_writers();
    }

    pub(crate) fn read(
        &self,
        nonblock: bool,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Result<usize, VfsError> {
        let mut done = 0;
        while done < length {
            let loan = match self.take(length - done) {
                Ok(Some(loan)) => loan,
                _ if done != 0 => break,
                Err(error) => return Err(error),
                Ok(None) => {
                    if self.ring.lock().ended() {
                        return Ok(0);
                    }
                    self.wait(&self.readable, nonblock, |ring| {
                        ring.readable() || ring.ended()
                    })?;
                    continue;
                }
            };
            let packet = loan.iter().any(|(page, _)| page.packet);
            let (mut delivered, mut fault) = (0, false);
            for (page, count) in loan.iter() {
                if to.copy_to(done + delivered, &page.bytes()[..*count]) < *count {
                    fault = true;
                    break;
                }
                delivered += count;
            }
            self.settle(loan, delivered);
            done += delivered;
            if fault && done == 0 {
                return Err(VfsError::Fault);
            }
            if fault || packet {
                break;
            }
        }
        Ok(done)
    }

    // ---- writing --------------------------------------------------------

    /// Reserve up to `wanted` slots, waiting for the first.
    fn reserve(&self, wanted: usize, nonblock: bool) -> Result<usize, VfsError> {
        loop {
            {
                let mut ring = self.ring.lock();
                if ring.readers == 0 {
                    return Err(VfsError::BrokenPipe);
                }
                let count = ring.free().min(wanted);
                if count != 0 {
                    let extra = ring.lent + count;
                    ring.pages
                        .try_reserve(extra)
                        .map_err(|_| VfsError::NoMemory)?;
                    ring.lent += count;
                    return Ok(count);
                }
            }
            self.wait(&self.writable, nonblock, |ring| {
                ring.readers == 0 || ring.free() != 0
            })?;
        }
    }

    /// Fill `reserved` slots with `pages`, which may be fewer.
    fn supply(
        &self,
        reserved: usize,
        pages: impl Iterator<Item = PipePage>,
    ) -> Result<(), VfsError> {
        let mut count = 0;
        {
            let mut ring = self.ring.lock();
            ring.lent -= reserved;
            if ring.readers == 0 {
                return Err(VfsError::BrokenPipe);
            }
            for page in pages {
                ring.push(page);
                count += 1;
            }
            ring.writes = ring.writes.wrapping_add(u64::from(count != 0));
        }
        if count != 0 {
            self.wake_readers();
        }
        if count < reserved {
            self.wake_writers();
        }
        Ok(())
    }

    /// Put `bytes`, less than a page, into the ring at once: at the end of the
    /// last page or in a slot of its own. False if there is no room.
    fn write_small(&self, bytes: &[u8], packet: bool, alone: bool) -> Result<bool, VfsError> {
        let mut ring = self.ring.lock();
        if ring.readers == 0 {
            return Err(VfsError::BrokenPipe);
        }
        if !ring.merge(bytes) {
            if !alone || ring.free() == 0 {
                return Ok(false);
            }
            let extra = ring.lent + 1;
            ring.pages
                .try_reserve(extra)
                .map_err(|_| VfsError::NoMemory)?;
            let mut page = PipePage::new(packet)?;
            page.append(bytes);
            ring.push(page);
        }
        ring.writes = ring.writes.wrapping_add(1);
        drop(ring);
        self.wake_readers();
        Ok(true)
    }

    pub(crate) fn write(
        &self,
        nonblock: bool,
        packet: bool,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Result<usize, VfsError> {
        let mut done = 0;
        let result = self.write_all(nonblock, packet, from, length, &mut done);
        if result == Err(VfsError::BrokenPipe) {
            crate::signal::raise_sigpipe();
        }
        if done != 0 {
            Ok(done)
        } else {
            result.map(|()| 0)
        }
    }

    fn write_all(
        &self,
        nonblock: bool,
        packet: bool,
        from: &IoBuffer<'_>,
        length: usize,
        done: &mut usize,
    ) -> Result<(), VfsError> {
        // What does not fill a page may fit behind what is there. Linux tries
        // this first, with the beginning of the data.
        let odd = length % PAGE;
        if odd != 0 {
            let mut staging = MaybeUninit::<[u8; PAGE]>::uninit();
            let staging = staging.as_mut_ptr().cast::<u8>();
            // SAFETY: `odd` is less than the size of the buffer.
            let copied = unsafe { from.copy_from(0, staging, odd) };
            if copied < odd {
                // Linux looks at the pipe before the data: a pipe that cannot
                // take any reports that.
                let reserved = self.reserve(1, nonblock)?;
                let _ = self.supply(reserved, core::iter::empty());
                return Err(VfsError::Fault);
            }
            // SAFETY: just initialized.
            let bytes = unsafe { core::slice::from_raw_parts(staging, odd) };
            loop {
                if self.write_small(bytes, packet, length < PAGE)? {
                    *done = odd;
                    break;
                }
                if length >= PAGE {
                    break;
                }
                self.wait(&self.writable, nonblock, |ring| {
                    ring.readers == 0 || ring.free() != 0
                })?;
            }
        }
        while *done < length {
            let wanted = (length - *done).div_ceil(PAGE).min(BATCH);
            let reserved = self.reserve(wanted, nonblock)?;
            let mut pages = [const { None::<PipePage> }; BATCH];
            let (mut filled, mut error) = (0, None);
            for slot in &mut pages[..reserved] {
                let mut page = match PipePage::new(packet) {
                    Ok(page) => page,
                    Err(failure) => {
                        error = Some(failure);
                        break;
                    }
                };
                let count = (length - *done - filled).min(PAGE);
                // SAFETY: the page is empty and holds `count` bytes.
                let copied = unsafe { from.copy_from(*done + filled, page.tail(), count) };
                if copied < count {
                    // Linux drops a page that could not be filled.
                    error = Some(VfsError::Fault);
                    break;
                }
                page.length = count;
                filled += count;
                *slot = Some(page);
            }
            self.supply(reserved, pages.iter_mut().map_while(Option::take))?;
            *done += filled;
            if let Some(error) = error {
                return Err(error);
            }
        }
        Ok(())
    }
}

/// One open end of a pipe, or both for a FIFO opened for reading and writing.
pub struct PipeEndInode {
    pipe: Arc<Pipe>,
    can_read: bool,
    can_write: bool,
    direct: AtomicBool,
    nonblock: AtomicBool,
    ino: u64,
    attributes: Arc<Attributes>,
}

impl PipeEndInode {
    /// Open an end of a FIFO. ENXIO if a nonblocking writer finds no reader.
    pub(crate) fn open(
        fifo: &super::FifoInode,
        can_read: bool,
        can_write: bool,
        nonblock: bool,
    ) -> Result<Self, VfsError> {
        let pipe = &fifo.pipe;
        {
            let mut ring = pipe.ring.lock();
            if can_write && !can_read && nonblock && ring.readers == 0 {
                return Err(VfsError::NoSuchDeviceOrAddress);
            }
            ring.readers += u32::from(can_read);
            ring.writers += u32::from(can_write);
        }
        Ok(Self {
            pipe: pipe.clone(),
            can_read,
            can_write,
            direct: AtomicBool::new(false),
            nonblock: AtomicBool::new(nonblock),
            ino: fifo.ino,
            attributes: fifo.attributes.clone(),
        })
    }

    pub(crate) fn same_pipe(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pipe, &other.pipe)
    }

    pub(crate) fn is_nonblock(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    pub(super) fn set_direct(&self, direct: bool) {
        self.direct.store(direct, Ordering::Release);
    }

    pub(crate) fn capacity(&self) -> usize {
        self.pipe.ring.lock().capacity * PAGE
    }

    pub(crate) fn resize(&self, requested: u32) -> Result<usize, VfsError> {
        if requested > 1 << 31 {
            return Err(VfsError::InvalidArgument);
        }
        let size = (requested as usize).max(PAGE).next_power_of_two();
        let privileged = size > PIPE_MAX_SIZE
            && crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_RESOURCE);
        {
            let mut ring = self.pipe.ring.lock();
            if size > PIPE_MAX_SIZE && size > ring.capacity * PAGE && !privileged {
                return Err(VfsError::NotPermitted);
            }
            if size / PAGE < ring.used() {
                return Err(VfsError::Busy);
            }
            ring.capacity = size / PAGE;
        }
        self.pipe.ends_changed();
        Ok(size)
    }

    /// Move up to `len` bytes between the pipe and `transfer`, which gets a
    /// buffer to fill or to use up. Only what it reports as done counts: a
    /// fault or a short socket write must not discard the rest of the pipe.
    pub(crate) fn splice_with(
        &self,
        write: bool,
        len: usize,
        nonblock: bool,
        transfer: impl FnOnce(&mut [u8]) -> Result<usize, VfsError>,
    ) -> Result<usize, VfsError> {
        let len = len.min(PIPE_MAX_SIZE);
        let mut buffer = Vec::new();
        if write {
            let reserved = match self.pipe.reserve(len.div_ceil(PAGE), nonblock) {
                Err(VfsError::BrokenPipe) => {
                    crate::signal::raise_sigpipe();
                    return Err(VfsError::BrokenPipe);
                }
                result => result?,
            };
            let give_up = |error| {
                let _ = self.pipe.supply(reserved, core::iter::empty());
                Err(error)
            };
            let count = len.min(reserved * PAGE);
            if buffer.try_reserve_exact(count).is_err() {
                return give_up(VfsError::NoMemory);
            }
            buffer.resize(count, 0);
            let done = match transfer(&mut buffer) {
                Ok(done) => done,
                Err(error) => return give_up(error),
            };
            let mut pages = Vec::new();
            for chunk in buffer[..done].chunks(PAGE) {
                match PipePage::new(false) {
                    Ok(mut page) if pages.try_reserve(1).is_ok() => {
                        page.append(chunk);
                        pages.push(page);
                    }
                    _ => return give_up(VfsError::NoMemory),
                }
            }
            return self.pipe.supply(reserved, pages.into_iter()).map(|()| done);
        }
        let loan = loop {
            if let Some(loan) = self.pipe.take(len)? {
                break loan;
            }
            if self.pipe.ring.lock().ended() {
                return Ok(0);
            }
            self.pipe.wait(&self.pipe.readable, nonblock, |ring| {
                ring.readable() || ring.ended()
            })?;
        };
        let count = loan.total();
        if buffer.try_reserve_exact(count).is_err() {
            self.pipe.settle(loan, 0);
            return Err(VfsError::NoMemory);
        }
        for (page, count) in loan.iter() {
            buffer.extend_from_slice(&page.bytes()[..*count]);
        }
        let result = transfer(&mut buffer);
        self.pipe.settle(loan, result.unwrap_or(0));
        result
    }

    /// Pass up to `len` bytes on to another pipe without copying them, and
    /// remove them here if `consume` (Linux `splice_pipe_to_pipe`,
    /// `link_pipe`).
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
        let (source, target) = (&*self.pipe, &*out.pipe);
        loop {
            // A concurrent splice in the opposite direction takes the same
            // locks in the same order.
            let forward = core::ptr::from_ref(source) < core::ptr::from_ref(target);
            let (a, b) = if forward {
                (source, target)
            } else {
                (target, source)
            };
            // IRQ-saving guards must also be dropped in reverse order.
            let mut first = a.ring.lock();
            let mut second = b.ring.lock();
            let (src, dst): (&mut Ring, &mut Ring) = if forward {
                (&mut first, &mut second)
            } else {
                (&mut second, &mut first)
            };
            let (ended, readable) = (src.ended(), src.readable());
            let (broken, room) = (dst.readers == 0, dst.free());
            if !readable || broken || room == 0 {
                drop(second);
                drop(first);
                if broken {
                    crate::signal::raise_sigpipe();
                    return Err(VfsError::BrokenPipe);
                }
                if ended {
                    return Ok(0);
                }
                if !readable {
                    source.wait(&source.readable, nonblock, |ring| {
                        ring.readable() || ring.ended()
                    })?;
                } else {
                    target.wait(&target.writable, nonblock, |ring| {
                        ring.readers == 0 || ring.free() != 0
                    })?;
                }
                continue;
            }
            let mut slots = room.min(src.pages.len());
            let extra = dst.lent + slots;
            if dst.pages.try_reserve(extra).is_err() {
                return Err(VfsError::NoMemory);
            }
            let (mut done, mut index) = (0, 0);
            let mut result = Ok(());
            while slots != 0 && done < len {
                let from = if consume { 0 } else { index };
                let Some(page) = src.pages.get_mut(from) else {
                    break;
                };
                let count = page.length.min(len - done);
                if consume && count == page.length {
                    let page = src.pages.pop_front().expect("just seen");
                    src.bytes -= count;
                    dst.push(page);
                } else {
                    match page.share(count) {
                        Ok(part) => dst.push(part),
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                    if consume {
                        page.offset += count;
                        page.length -= count;
                        src.bytes -= count;
                    }
                }
                done += count;
                index += 1;
                slots -= 1;
            }
            if done != 0 {
                dst.writes = dst.writes.wrapping_add(1);
            }
            drop(second);
            drop(first);
            if done == 0 {
                return result.map(|()| 0);
            }
            if consume {
                source.wake_writers();
            }
            target.wake_readers();
            return Ok(done);
        }
    }
}

impl Inode for PipeEndInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let len = self.pipe.ring.lock().bytes as u64;
        Ok(self
            .attributes
            .fill(Stat::simple(self.ino, InodeKind::Fifo, 0, len)))
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.attributes.chmod(mode)
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.attributes.chown(uid, gid)
    }

    fn read_iter(
        &self,
        _offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        Some(if self.can_read {
            self.pipe.read(self.is_nonblock(), to, length)
        } else {
            Err(VfsError::BadFileDescriptor)
        })
    }

    fn write_iter(
        &self,
        _offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        Some(if self.can_write {
            let direct = self.direct.load(Ordering::Acquire);
            self.pipe.write(self.is_nonblock(), direct, from, length)
        } else {
            Err(VfsError::BadFileDescriptor)
        })
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        let length = buf.len();
        self.read_iter(offset, &IoBuffer::output(buf), length)
            .expect("always implemented")
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        self.write_iter(offset, &IoBuffer::input(buf), buf.len())
            .expect("always implemented")
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(Arc::as_ptr(&self.pipe));
    }

    fn poll(&self) -> u32 {
        let ring = self.pipe.ring.lock();
        let mut events = 0;
        if self.can_write {
            if ring.readers == 0 {
                events |= 0x08; // POLLERR
            }
            if ring.free() != 0 {
                events |= 0x04; // POLLOUT
            }
        }
        if self.can_read {
            if ring.readable() {
                events |= 0x01; // POLLIN
            }
            if ring.writers == 0 {
                events |= 0x10; // POLLHUP
            }
        }
        events
    }

    /// Edge-triggered epoll reports every write, even if the pipe had data
    /// before (Linux `pipe->poll_usage`).
    fn poll_read_generation(&self) -> u64 {
        self.pipe.ring.lock().writes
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
        let count = self.pipe.ring.lock().bytes;
        crate::user::uaccess::write_value(arg, &(count as i32))?;
        Ok(0)
    }
}

impl Drop for PipeEndInode {
    fn drop(&mut self) {
        let left = {
            let mut ring = self.pipe.ring.lock();
            ring.writers -= u32::from(self.can_write);
            ring.readers -= u32::from(self.can_read);
            if ring.readers == 0 && ring.writers == 0 {
                // A FIFO starts afresh with its next user.
                ring.bytes = 0;
                ring.capacity = DEFAULT_SLOTS;
                core::mem::take(&mut ring.pages)
            } else {
                VecDeque::new()
            }
        };
        drop(left);
        self.pipe.ends_changed();
    }
}

pub fn create_pipe_pair() -> (Arc<OpenFile>, Arc<OpenFile>) {
    create_pipe_pair_with_flags(0)
}

pub fn create_pipe_pair_with_flags(extra_flags: u32) -> (Arc<OpenFile>, Arc<OpenFile>) {
    let status_flags = extra_flags & abi::O_NONBLOCK;
    let nonblock = status_flags != 0;
    let pipe = Pipe::new(1, 1);
    let ino = super::tree::ino();
    let attributes = Arc::new(Attributes::new(0o600));
    let end = |can_read: bool, direct: bool| -> Arc<dyn Inode> {
        Arc::new(PipeEndInode {
            pipe: pipe.clone(),
            can_read,
            can_write: !can_read,
            nonblock: AtomicBool::new(nonblock),
            direct: AtomicBool::new(direct),
            ino,
            attributes: attributes.clone(),
        })
    };
    let direct = extra_flags & abi::O_DIRECT;
    let name = alloc::format!("pipe:[{ino}]");
    let reader = Arc::new(OpenFile::new(
        end(true, false),
        name.clone(),
        abi::O_RDONLY | status_flags,
    ));
    let writer = Arc::new(OpenFile::new(
        end(false, direct != 0),
        name,
        abi::O_WRONLY | status_flags | direct,
    ));
    (reader, writer)
}

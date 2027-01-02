/*
 *
 *       src/mm/page_cache/mod.rs
 *       File page cache: lookup, reading, writing and truncation
 *
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The page cache holds the contents of disk files in physical frames.
//!
//! A `Mapping` stands for the cached pages of one inode, like Linux's
//! `address_space`. Its pages live in nodes of 64 consecutive pages; every page
//! state is one bit per page in a node, so finding a run of pages, or claiming
//! one for I/O, is bit arithmetic. All nodes are in one hash table split in 64
//! shards, each with a reader-writer lock that is only held for such
//! arithmetic: data is copied, and I/O done, without it. Whoever uses a frame
//! outside the lock holds a reference to it.
//!
//! Page states:
//! - present but not up to date: being read; only the reader may touch it
//! - dirty: differs from the disk
//! - writeback: being written; set together with clearing dirty, so a page
//!   modified meanwhile is written again
//!
//! A page being read or written stays in the cache until that is over.
//!
//! Lock order: shard, then `Mapping::nodes` or `Mapping::stream`. The
//! registries of mappings are never locked inside a shard.

mod readahead;
mod reclaim;
#[cfg(feature = "boot-self-test")]
mod self_test;
mod worker;
mod writeback;

pub(crate) use reclaim::{alloc_user_frame, under_pressure};
pub use reclaim::{oom_score, reclaim_or_oom};
#[cfg(feature = "boot-self-test")]
pub use self_test::self_test;
pub use writeback::{flush_device, sync_all, sync_device};

use crate::{
    hashmap::{HashMap, Key, mix},
    mm::pmm,
    sched::WaitQueueHead,
    sync::{RwLock, SpinLock},
    user::uaccess::IoBuffer,
    vfs::VfsError,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const PAGE_SIZE: usize = 4096;
const PAGE: u64 = PAGE_SIZE as u64;
const NODE_PAGES: u64 = 64;
const SHARDS: usize = 64;
/// Pages copied per lookup.
const BATCH: usize = 16;

/// Where a mapping's pages come from and go to. `frames` are the physical
/// addresses of the pages from `index` on.
pub trait PageBacking: Send + Sync {
    /// Fill all frames; what lies past the end of the file reads as zeros.
    fn read_pages(&self, index: u64, frames: &[u64]) -> Result<(), VfsError>;
    /// Write the frames out. Pages past the end of the file are ignored.
    fn write_pages(&self, index: u64, frames: &[u64]) -> Result<(), VfsError>;
}

/// The frame's bytes, through the direct map.
#[inline]
fn bytes(frame: u64) -> *mut u8 {
    pmm::phys_to_virt(frame) as *mut u8
}

/// The bytes of a frame that the caller exclusively owns.
///
/// # Safety
/// `frame` is allocated, and nobody else accesses it while the slice lives.
pub unsafe fn frame_slice<'a>(frame: u64) -> &'a mut [u8; PAGE_SIZE] {
    // SAFETY: the caller's contract; the direct map covers all RAM.
    unsafe { &mut *bytes(frame).cast() }
}

/// Give back references to frames.
fn release(frames: &[u64]) {
    for &frame in frames {
        let _ = pmm::release(frame, 1);
    }
}

/// Bits `slot..slot + count` of a node.
#[inline]
fn span(slot: u64, count: u64) -> u64 {
    debug_assert!(count > 0 && slot + count <= NODE_PAGES);
    (u64::MAX >> (NODE_PAGES - count)) << slot
}

/// The set bits of `mask`, as slots.
fn slots(mut mask: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let slot = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(slot)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NodeKey {
    mapping: u64,
    node: u64,
}

impl Key for NodeKey {
    #[inline]
    fn hash(&self) -> u64 {
        mix(self.mapping.rotate_left(40) ^ self.node)
    }
}

/// 64 consecutive pages. `present` and `frames` change under the write lock
/// only; the other words are also updated by holders of the read lock.
struct Node {
    mapping: Arc<Mapping>,
    present: u64,
    uptodate: AtomicU64,
    dirty: AtomicU64,
    writeback: AtomicU64,
    /// Used since the clock hand last passed.
    referenced: AtomicU64,
    /// Used again while `referenced`; survives one more pass.
    active: AtomicU64,
    /// Reaching these pages starts the next readahead window.
    marker: AtomicU64,
    frames: [u64; NODE_PAGES as usize],
}

impl Node {
    fn new(mapping: Arc<Mapping>) -> Box<Self> {
        Box::new(Self {
            mapping,
            present: 0,
            uptodate: AtomicU64::new(0),
            dirty: AtomicU64::new(0),
            writeback: AtomicU64::new(0),
            referenced: AtomicU64::new(0),
            active: AtomicU64::new(0),
            marker: AtomicU64::new(0),
            frames: [0; NODE_PAGES as usize],
        })
    }

    fn loading(&self) -> u64 {
        self.present & !self.uptodate.load(Ordering::Acquire)
    }

    /// Pages that I/O is using.
    fn busy(&self) -> u64 {
        self.loading() | self.writeback.load(Ordering::Acquire)
    }

    /// Take pages out, handing their references to `frames`. Returns the
    /// number of dirty ones.
    fn take(&mut self, mask: u64, frames: &mut Vec<u64>) -> u64 {
        for slot in slots(mask) {
            frames.push(self.frames[slot]);
        }
        let dirty = *self.dirty.get_mut() & mask;
        self.present &= !mask;
        CACHED_PAGES.fetch_sub(u64::from(mask.count_ones()), Ordering::Relaxed);
        for word in [
            &mut self.uptodate,
            &mut self.dirty,
            &mut self.referenced,
            &mut self.active,
            &mut self.marker,
        ] {
            *word.get_mut() &= !mask;
        }
        u64::from(dirty.count_ones())
    }

    /// Note a use of pages, as Linux's `folio_mark_accessed` does. The words
    /// are only written when they change, so readers of hot pages share them.
    #[inline]
    fn touch(&self, mask: u64, again: bool) {
        let referenced = self.referenced.load(Ordering::Relaxed);
        if mask & !referenced != 0 {
            self.referenced.fetch_or(mask, Ordering::Relaxed);
        }
        let promote = mask & referenced;
        if again && promote & !self.active.load(Ordering::Relaxed) != 0 {
            self.active.fetch_or(promote, Ordering::Relaxed);
        }
    }
}

type Nodes = HashMap<NodeKey, Box<Node>>;

#[repr(align(64))]
struct Shard {
    nodes: RwLock<Nodes>,
    /// Waits for the end of I/O on pages of this shard.
    wait: WaitQueueHead,
    hits: AtomicU64,
    misses: AtomicU64,
}

static TABLE: [Shard; SHARDS] = [const {
    Shard {
        nodes: RwLock::new(HashMap::new()),
        wait: WaitQueueHead::new(),
        hits: AtomicU64::new(0),
        misses: AtomicU64::new(0),
    }
}; SHARDS];

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Mappings by device and inode number, for as long as they have pages or an
/// open inode.
static REGISTRY: SpinLock<BTreeMap<(u64, u64), Arc<Mapping>>> = SpinLock::new(BTreeMap::new());

static CACHED_PAGES: AtomicU64 = AtomicU64::new(0);
static DIRTY_PAGES: AtomicU64 = AtomicU64::new(0);
static WRITTEN_PAGES: AtomicU64 = AtomicU64::new(0);
static READAHEAD_PAGES: AtomicU64 = AtomicU64::new(0);
static RECLAIMED_PAGES: AtomicU64 = AtomicU64::new(0);

/// A reference to the frame of an up-to-date page. The page may leave the
/// cache meanwhile; the frame stays valid.
#[derive(Debug)]
pub struct CachedPage {
    pub(crate) fault_miss: bool,
    frame: u64,
}

impl CachedPage {
    pub fn phys(&self) -> u64 {
        self.frame
    }

    pub fn as_ptr(&self) -> *const u8 {
        bytes(self.frame)
    }

    /// Hand the reference over to the caller.
    pub fn into_raw(self) -> u64 {
        let frame = self.frame;
        core::mem::forget(self);
        frame
    }

    fn clear_from(&self, offset: usize) {
        assert!(offset <= PAGE_SIZE);
        // SAFETY: within the frame that this reference keeps allocated.
        unsafe {
            bytes(self.frame)
                .add(offset)
                .write_bytes(0, PAGE_SIZE - offset)
        };
    }
}

impl Drop for CachedPage {
    fn drop(&mut self) {
        let _ = pmm::release(self.frame, 1);
    }
}

/// Referenced frames of consecutive pages.
struct Pages {
    frames: [u64; BATCH],
    count: usize,
    /// First page of the batch that carries a readahead marker.
    marker: Option<u64>,
}

impl Pages {
    fn new() -> Self {
        Self {
            frames: [0; BATCH],
            count: 0,
            marker: None,
        }
    }

    fn push(&mut self, frame: u64) {
        self.frames[self.count] = frame;
        self.count += 1;
    }

    fn as_slice(&self) -> &[u64] {
        &self.frames[..self.count]
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        release(self.as_slice());
    }
}

enum Lookup {
    Ready(Pages),
    Loading,
    Absent,
}

/// The cached pages of one inode.
pub struct Mapping {
    id: u64,
    dev_id: u64,
    ino: u64,
    backing: Box<dyn PageBacking>,
    /// Numbers of the nodes in the table, for operations on ranges.
    nodes: SpinLock<BTreeSet<u64>>,
    dirty: AtomicU64,
    /// The device is gone: pages vanish as soon as their I/O ends.
    dead: AtomicBool,
    /// A write-out failed since the last `sync` reported it.
    error: SpinLock<Option<VfsError>>,
    stream: SpinLock<readahead::Stream>,
    /// Page that the last `read` ended in.
    last_read: AtomicU64,
    /// Page faults that missed the cache, less those that did not.
    fault_misses: AtomicU32,
}

impl Mapping {
    /// The mapping of an inode, created over `backing()` if it has none yet.
    /// Give it back with `close`.
    pub fn open<B: PageBacking + 'static>(
        dev_id: u64,
        ino: u64,
        backing: impl FnOnce() -> B,
    ) -> Arc<Self> {
        REGISTRY
            .lock()
            .entry((dev_id, ino))
            .or_insert_with(|| {
                Arc::new(Self {
                    id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                    dev_id,
                    ino,
                    backing: Box::new(backing()),
                    nodes: SpinLock::new(BTreeSet::new()),
                    dirty: AtomicU64::new(0),
                    dead: AtomicBool::new(false),
                    error: SpinLock::new(None),
                    stream: SpinLock::new(readahead::Stream::new()),
                    last_read: AtomicU64::new(u64::MAX),
                    fault_misses: AtomicU32::new(0),
                })
            })
            .clone()
    }

    /// The caller's inode goes away. The mapping remains while it has pages.
    pub fn close(self: Arc<Self>) {
        self.retire();
    }

    /// Forget the mapping if only the registry and the caller know it and
    /// nothing is cached.
    fn retire(self: Arc<Self>) {
        self.settle();
        let key = (self.dev_id, self.ino);
        let mut registry = REGISTRY.lock();
        if !registry
            .get(&key)
            .is_some_and(|found| Arc::ptr_eq(found, &self))
        {
            // Destroyed. This may be the last reference, and dropping the
            // backing takes other locks.
            drop(registry);
            return;
        }
        // New references are only made under this lock or from one that is
        // counted here.
        if Arc::strong_count(&self) == 2 && self.nodes.lock().is_empty() {
            let removed = registry.remove(&key);
            drop(registry);
            drop(removed);
            return;
        }
        // Given back under the lock: of several users that finish at once, the
        // last one has to see that it is the last.
        drop(self);
        drop(registry);
    }

    #[inline]
    fn key(&self, node: u64) -> NodeKey {
        NodeKey {
            mapping: self.id,
            node,
        }
    }

    #[inline]
    fn shard(&self, node: u64) -> &'static Shard {
        // The table uses the low bits.
        &TABLE[(self.key(node).hash() >> 32) as usize % SHARDS]
    }

    fn with_node<R>(&self, node: u64, use_node: impl FnOnce(&Node) -> R) -> Option<R> {
        self.shard(node)
            .nodes
            .read()
            .get(&self.key(node))
            .map(|node| use_node(node))
    }

    /// The first node at or after `from`.
    fn next_node(&self, from: u64) -> Option<u64> {
        self.nodes.lock().range(from..).next().copied()
    }

    /// Drop a node without pages from the table.
    fn drop_if_empty(&self, nodes: &mut Nodes, node: u64) {
        let key = self.key(node);
        if nodes.get(&key).is_some_and(|node| node.present == 0) {
            nodes.remove(&key);
            self.nodes.lock().remove(&node);
        }
    }

    /// Sleep until I/O on the pages of `mask` that `busy` selects is over.
    fn wait_node(&self, node: u64, mask: u64, busy: impl Fn(&Node) -> u64) {
        self.shard(node)
            .wait
            .wait_until(|| self.with_node(node, &busy).unwrap_or(0) & mask == 0);
    }

    fn wait_loaded(&self, index: u64) {
        self.wait_node(index / NODE_PAGES, 1 << (index % NODE_PAGES), Node::loading);
    }

    /// Look up to `want` pages from `index` on. `again`: the use counts anew
    /// even if the page was just used.
    fn find(&self, index: u64, want: u64, again: bool) -> Lookup {
        let (number, slot) = (index / NODE_PAGES, index % NODE_PAGES);
        let shard = self.shard(number);
        let nodes = shard.nodes.read();
        let Some(node) = nodes.get(&self.key(number)) else {
            shard.misses.fetch_add(1, Ordering::Relaxed);
            return Lookup::Absent;
        };
        // Pairs with the store after the data arrived.
        let ready = node.uptodate.load(Ordering::Acquire) >> slot;
        let count = u64::from(ready.trailing_ones()).min(want.min(BATCH as u64));
        if count == 0 {
            shard.misses.fetch_add(1, Ordering::Relaxed);
            return if node.present >> slot & 1 != 0 {
                Lookup::Loading
            } else {
                Lookup::Absent
            };
        }
        let mut pages = Pages::new();
        for &frame in &node.frames[slot as usize..(slot + count) as usize] {
            if pmm::retain(frame, 1).is_err() {
                break;
            }
            pages.push(frame);
        }
        let mask = span(slot, count);
        node.touch(mask, again);
        let marker = node.marker.load(Ordering::Relaxed) & mask;
        if marker != 0 && node.marker.fetch_and(!marker, Ordering::Relaxed) & marker != 0 {
            pages.marker = Some(number * NODE_PAGES + u64::from(marker.trailing_zeros()));
        }
        shard.hits.fetch_add(pages.count as u64, Ordering::Relaxed);
        Lookup::Ready(pages)
    }

    /// Put `frames` in as the pages from `index` on, up to the first that is
    /// already there or the end of the node. The cache takes over the
    /// references of the pages it accepts; their number is returned.
    fn insert(self: &Arc<Self>, index: u64, frames: &[u64], uptodate: bool) -> usize {
        let (number, slot) = (index / NODE_PAGES, (index % NODE_PAGES) as usize);
        let mut nodes = self.shard(number).nodes.write();
        let key = self.key(number);
        if !nodes.contains(&key) {
            nodes.insert(key, Node::new(self.clone()));
            self.nodes.lock().insert(number);
        }
        let node = nodes.get_mut(&key).expect("just inserted");
        let free = (!(node.present >> slot)).trailing_ones() as usize;
        let count = frames.len().min(free).min(NODE_PAGES as usize - slot);
        if count > 0 {
            node.frames[slot..slot + count].copy_from_slice(&frames[..count]);
            let mask = span(slot as u64, count as u64);
            node.present |= mask;
            CACHED_PAGES.fetch_add(count as u64, Ordering::Relaxed);
            if uptodate {
                *node.uptodate.get_mut() |= mask;
            }
        }
        count
    }

    /// Take out the pages `mask` of a node and free them.
    fn discard(&self, number: u64, mask: u64) {
        let mut frames = Vec::with_capacity(mask.count_ones() as usize);
        let mut nodes = self.shard(number).nodes.write();
        if let Some(node) = nodes.get_mut(&self.key(number)) {
            let mask = mask & node.present;
            let dirty = node.take(mask, &mut frames);
            self.count_clean(dirty);
        }
        self.drop_if_empty(&mut nodes, number);
        drop(nodes);
        release(&frames);
    }

    fn count_clean(&self, pages: u64) {
        if pages != 0 {
            self.dirty.fetch_sub(pages, Ordering::Relaxed);
            DIRTY_PAGES.fetch_sub(pages, Ordering::Relaxed);
        }
    }

    /// Read a page that is not cached. When this returns, it is or was, unless
    /// reading failed.
    fn load_one(self: &Arc<Self>, index: u64) -> Result<(), VfsError> {
        let frame = reclaim::alloc_frame()?;
        if self.insert(index, &[frame], false) == 0 {
            release(&[frame]);
            return Ok(());
        }
        readahead::Load::new(self.clone(), index, alloc::vec![frame]).run()
    }

    /// The page at `index`, read if necessary.
    fn page(self: &Arc<Self>, index: u64) -> Result<CachedPage, VfsError> {
        loop {
            match self.find(index, 1, false) {
                Lookup::Ready(pages) if pages.count == 1 => {
                    let frame = pages.frames[0];
                    core::mem::forget(pages);
                    return Ok(CachedPage {
                        frame,
                        fault_miss: false,
                    });
                }
                Lookup::Ready(_) => return Err(VfsError::TooManyReferences),
                Lookup::Loading => self.wait_loaded(index),
                Lookup::Absent => self.load_one(index)?,
            }
        }
    }

    /// Copy up to `length` bytes from `offset` on to `to`. `size` tells the
    /// current file size. Returns a short count at the end of the file, and
    /// after an error that follows some data.
    pub fn read(
        self: &Arc<Self>,
        offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
        size: impl Fn() -> u64,
    ) -> Result<usize, VfsError> {
        let mut done = 0;
        let result = self.read_pages(offset, to, length, size, &mut done);
        if done > 0 {
            self.last_read
                .store((offset + done as u64 - 1) / PAGE, Ordering::Relaxed);
            return Ok(done);
        }
        result.map(|()| 0)
    }

    fn read_pages(
        self: &Arc<Self>,
        offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
        size: impl Fn() -> u64,
        done: &mut usize,
    ) -> Result<(), VfsError> {
        let limit = offset.saturating_add(length as u64);
        // A page that readahead could not bring in, to be read by itself.
        let mut failed = None;
        loop {
            let position = offset + *done as u64;
            let end = limit.min(size());
            if position >= end {
                return Ok(());
            }
            let index = position / PAGE;
            let want = (end - 1) / PAGE - index + 1;
            // Reading a page in small pieces is one use of it.
            let again = position % PAGE == 0;
            let pages = match self.find(index, want, again) {
                Lookup::Ready(pages) => pages,
                Lookup::Loading => {
                    self.wait_loaded(index);
                    continue;
                }
                Lookup::Absent if failed == Some(index) => {
                    self.load_one(index)?;
                    continue;
                }
                Lookup::Absent => {
                    self.readahead(index, want, size().div_ceil(PAGE));
                    failed = Some(index);
                    continue;
                }
            };
            if pages.count == 0 {
                return Err(VfsError::TooManyReferences);
            }
            if let Some(marker) = pages.marker {
                self.readahead_more(marker, want, size().div_ceil(PAGE));
            }
            // What was cut off while the page was read must not be seen.
            let end = limit.min(size());
            for (page, &frame) in pages.as_slice().iter().enumerate() {
                let position = offset + *done as u64;
                if position >= end {
                    return Ok(());
                }
                debug_assert_eq!(position / PAGE, index + page as u64);
                let within = (position % PAGE) as usize;
                let count = (PAGE_SIZE - within).min((end - position) as usize);
                // SAFETY: inside a frame that `pages` holds a reference to.
                // Writers may change bytes meanwhile, as POSIX leaves open for
                // overlapping reads and writes.
                let source =
                    unsafe { core::slice::from_raw_parts(bytes(frame).add(within), count) };
                let copied = to.copy_to(*done, source);
                *done += copied;
                if copied < count {
                    return Err(VfsError::Fault);
                }
            }
        }
    }

    /// Store `length` bytes of `from` at `offset`. The caller serializes writes
    /// and truncation of the file, whose size is `size`. `extend(end)` runs
    /// before data up to `end` can be written out; it must raise the file size.
    pub fn write(
        self: &Arc<Self>,
        offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
        size: u64,
        mut extend: impl FnMut(u64) -> Result<(), VfsError>,
    ) -> Result<usize, VfsError> {
        let mut done = 0;
        let mut size = size;
        let mut result = Ok(());
        while done < length && result.is_ok() {
            // Until they are dirty, only these references keep the modified
            // pages from being reclaimed.
            let mut pages = Pages::new();
            let first = (offset + done as u64) / PAGE;
            let before = done;
            while done < length && pages.count < BATCH && result.is_ok() {
                let position = offset + done as u64;
                let within = (position % PAGE) as usize;
                let count = (PAGE_SIZE - within).min(length - done);
                match self.write_page(position / PAGE, within, from, done, count, size) {
                    Ok((page, copied)) => {
                        done += copied;
                        if copied < count {
                            result = Err(VfsError::Fault);
                        }
                        if copied > 0 {
                            pages.push(page.into_raw());
                        }
                    }
                    Err(error) => result = Err(error),
                }
            }
            if pages.count == 0 {
                break;
            }
            let end = offset + done as u64;
            if end > size {
                if let Err(error) = extend(end) {
                    done = before;
                    result = Err(error);
                    break;
                }
                size = end;
            }
            self.mark_dirty(first, pages.count as u64);
        }
        if done == 0 {
            return result.map(|()| 0);
        }
        writeback::throttle(self);
        Ok(done)
    }

    /// Copy `count` bytes of `from` into the page at `index`. Returns the page
    /// and how many bytes arrived.
    fn write_page(
        self: &Arc<Self>,
        index: u64,
        within: usize,
        from: &IoBuffer<'_>,
        source: usize,
        count: usize,
        size: u64,
    ) -> Result<(CachedPage, usize), VfsError> {
        let old_bytes = size.saturating_sub(index * PAGE).min(PAGE) as usize;
        // Whether everything in the page that the write leaves alone is zero.
        let fresh = old_bytes == 0 || within == 0 && count >= old_bytes;
        loop {
            match self.find(index, 1, within == 0) {
                Lookup::Ready(pages) if pages.count == 1 => {
                    let frame = pages.frames[0];
                    core::mem::forget(pages);
                    let page = CachedPage {
                        frame,
                        fault_miss: false,
                    };
                    // SAFETY: inside the referenced frame.
                    let copied = unsafe { from.copy_from(source, bytes(frame).add(within), count) };
                    return Ok((page, copied));
                }
                Lookup::Ready(_) => return Err(VfsError::TooManyReferences),
                Lookup::Loading => {
                    self.wait_loaded(index);
                    continue;
                }
                Lookup::Absent => {}
            }
            if !fresh {
                self.load_one(index)?;
                continue;
            }
            // Fill the page before anyone can see it.
            let page = CachedPage {
                fault_miss: false,
                frame: reclaim::alloc_frame()?,
            };
            // SAFETY: the frame is still private; the range is inside it.
            let copied = unsafe {
                bytes(page.frame).write_bytes(0, within);
                from.copy_from(source, bytes(page.frame).add(within), count)
            };
            if copied == 0 {
                return Ok((page, 0));
            }
            if copied < count && old_bytes > 0 {
                // The rest of the old contents is needed after all.
                self.load_one(index)?;
                continue;
            }
            page.clear_from(within + copied);
            // One reference for the cache, one for the caller.
            pmm::retain(page.frame, 1).map_err(|_| VfsError::TooManyReferences)?;
            if self.insert(index, &[page.frame], true) == 1 {
                return Ok((page, copied));
            }
            // A reader brought the page in meanwhile.
            release(&[page.frame]);
        }
    }

    /// The page at `index` for a page fault, in a file of `file_pages` pages.
    pub fn fault(self: &Arc<Self>, index: u64, file_pages: u64) -> Result<CachedPage, VfsError> {
        let (number, bit) = (index / NODE_PAGES, 1 << (index % NODE_PAGES));
        let present = self.with_node(number, |node| node.present & bit != 0);
        if present == Some(true) {
            let misses = self.fault_misses.load(Ordering::Relaxed);
            if misses > 0 {
                self.fault_misses.store(misses - 1, Ordering::Relaxed);
            }
            let marked = self.with_node(number, |node| {
                node.marker.load(Ordering::Relaxed) & bit != 0
                    && node.marker.fetch_and(!bit, Ordering::Relaxed) & bit != 0
            });
            if marked == Some(true) {
                self.readahead_more(index, 1, file_pages);
            }
        } else {
            self.readahead_around(index, file_pages);
        }
        let mut page = self.page(index)?;
        page.fault_miss = present != Some(true);
        Ok(page)
    }

    /// The page that the file end `size` cuts through, if it does. Hold it over
    /// `truncate`, which clears its tail, and mark it dirty afterwards.
    pub fn boundary(self: &Arc<Self>, size: u64) -> Result<Option<CachedPage>, VfsError> {
        if size.is_multiple_of(PAGE) {
            return Ok(None);
        }
        self.page(size / PAGE).map(Some)
    }

    /// Drop everything past `size`, which must already be the file size for
    /// everyone else. Waits for I/O on the pages that go away, so their blocks
    /// can be reused afterwards.
    pub fn truncate(&self, size: u64) {
        self.remove_from(size.div_ceil(PAGE));
        if size.is_multiple_of(PAGE) {
            return;
        }
        // If the page is not cached, reading it stops at the new size.
        let slot = size / PAGE % NODE_PAGES;
        self.wait_node(size / PAGE / NODE_PAGES, 1 << slot, Node::busy);
        if let Lookup::Ready(pages) = self.find(size / PAGE, 1, false)
            && let &[frame] = pages.as_slice()
        {
            let within = (size % PAGE) as usize;
            // SAFETY: inside a frame that `pages` holds a reference to.
            unsafe { bytes(frame).add(within).write_bytes(0, PAGE_SIZE - within) };
        }
    }

    /// Remove all pages from `first` on, dirty or not, after I/O on them.
    fn remove_from(&self, first: u64) {
        let mut from = first / NODE_PAGES;
        while let Some(number) = self.next_node(from) {
            let mask = if number == first / NODE_PAGES {
                u64::MAX << (first % NODE_PAGES)
            } else {
                u64::MAX
            };
            loop {
                self.wait_node(number, mask, Node::busy);
                if self.remove_idle(number, mask) == 0 {
                    break;
                }
            }
            from = number + 1;
        }
    }

    /// Remove those pages of a node that no I/O is using. Returns the others.
    fn remove_idle(&self, number: u64, mask: u64) -> u64 {
        let mut frames = Vec::with_capacity(NODE_PAGES as usize);
        let mut nodes = self.shard(number).nodes.write();
        let mut busy = 0;
        if let Some(node) = nodes.get_mut(&self.key(number)) {
            busy = node.busy() & mask;
            let dirty = node.take(node.present & mask & !busy, &mut frames);
            self.count_clean(dirty);
        }
        self.drop_if_empty(&mut nodes, number);
        drop(nodes);
        release(&frames);
        busy
    }

    /// Remove everything, for an inode that ceased to exist.
    pub fn destroy(self: Arc<Self>) {
        self.remove_from(0);
        writeback::forget(&self);
        let mut registry = REGISTRY.lock();
        if registry
            .get(&(self.dev_id, self.ino))
            .is_some_and(|found| Arc::ptr_eq(found, &self))
        {
            registry.remove(&(self.dev_id, self.ino));
        }
    }

    /// Let the pages of a vanished device go, except those that I/O is using.
    fn bury(&self) {
        let mut from = 0;
        while let Some(number) = self.next_node(from) {
            self.remove_idle(number, u64::MAX);
            from = number + 1;
        }
    }

    /// I/O on pages of `number` ended.
    fn io_done(&self, number: u64) {
        self.shard(number).wait.wake_all();
        if self.dead.load(Ordering::SeqCst) {
            self.remove_idle(number, u64::MAX);
        }
    }
}

/// Discard the pages of an inode that ceased to exist and may have no open
/// `Mapping`. Waits for I/O on them.
pub fn destroy(dev_id: u64, ino: u64) {
    let mapping = REGISTRY.lock().get(&(dev_id, ino)).cloned();
    if let Some(mapping) = mapping {
        mapping.destroy();
    }
}

/// The device of an unmounted file system is gone. Never waits, because its
/// last user may be the one that has to finish the I/O.
pub fn invalidate_device(dev_id: u64) {
    let mappings: Vec<_> = {
        let mut registry = REGISTRY.lock();
        let mut rest = registry.split_off(&(dev_id, 0));
        if let Some(next) = dev_id.checked_add(1) {
            registry.append(&mut rest.split_off(&(next, 0)));
        }
        rest.into_values().collect()
    };
    for mapping in mappings {
        // Pairs with the check in `io_done`: one of the two removes the page.
        mapping.dead.store(true, Ordering::SeqCst);
        mapping.bury();
        writeback::forget(&mapping);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub cached_pages: u64,
    pub active_pages: u64,
    pub inactive_pages: u64,
    pub dirty_pages: u64,
    pub reclaimed_pages: u64,
    pub writebacks: u64,
    pub readahead_pages: u64,
    pub oom_kills: u64,
}

impl PageCacheStats {
    pub const fn cached_kb(&self) -> u64 {
        self.cached_pages * 4
    }

    pub const fn dirty_kb(&self) -> u64 {
        self.dirty_pages * 4
    }

    pub const fn active_kb(&self) -> u64 {
        self.active_pages * 4
    }

    pub const fn inactive_kb(&self) -> u64 {
        self.inactive_pages * 4
    }
}

pub fn stats() -> PageCacheStats {
    let mut stats = PageCacheStats {
        dirty_pages: DIRTY_PAGES.load(Ordering::Relaxed),
        reclaimed_pages: RECLAIMED_PAGES.load(Ordering::Relaxed),
        writebacks: WRITTEN_PAGES.load(Ordering::Relaxed),
        readahead_pages: READAHEAD_PAGES.load(Ordering::Relaxed),
        oom_kills: reclaim::oom_kills(),
        ..PageCacheStats::default()
    };
    for shard in &TABLE {
        stats.hits += shard.hits.load(Ordering::Relaxed);
        stats.misses += shard.misses.load(Ordering::Relaxed);
        for (_, node) in shard.nodes.read().iter() {
            let active = node.active.load(Ordering::Relaxed);
            stats.cached_pages += u64::from(node.present.count_ones());
            stats.active_pages += u64::from(active.count_ones());
        }
    }
    stats.inactive_pages = stats.cached_pages - stats.active_pages;
    stats
}

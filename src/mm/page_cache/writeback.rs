/*
 *
 *       src/mm/page_cache/writeback.rs
 *       Writing dirty pages out: on demand, in the background, and throttling
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Dirty pages are written in runs of up to 64 consecutive ones. Claiming a run
//! clears the dirty bits before the data is read, so a page that is modified
//! during the write becomes dirty again and is written once more. If a write
//! fails, its pages stay dirty, and the error is kept for the next `sync` of
//! the file.

use super::{
    Arc, BTreeMap, DIRTY_PAGES, Mapping, NODE_PAGES, Node, Ordering, PAGE, SpinLock, Vec, VfsError,
    WRITTEN_PAGES, reclaim, slots, span, worker,
};
use core::sync::atomic::AtomicBool;

/// Mappings that may have dirty pages, by device, inode and mapping number.
static DIRTY: SpinLock<BTreeMap<(u64, u64, u64), Arc<Mapping>>> = SpinLock::new(BTreeMap::new());
/// A `Work::Clean` is queued or running.
static CLEANING: AtomicBool = AtomicBool::new(false);

/// Linux's `dirty_background_ratio` and `dirty_ratio`, in percent of the memory
/// that could hold page cache.
const BACKGROUND_PERCENT: u64 = 10;
const FOREGROUND_PERCENT: u64 = 20;

fn limits() -> (u64, u64) {
    let memory = reclaim::usable_frames();
    (
        (memory * BACKGROUND_PERCENT / 100).max(32),
        (memory * FOREGROUND_PERCENT / 100).max(64),
    )
}

/// Pages claimed for writing. They stay in the cache until `run` is through.
pub(super) struct WriteOut {
    mapping: Arc<Mapping>,
    index: u64,
    frames: Vec<u64>,
}

impl WriteOut {
    /// Returns whether the pages were written.
    pub(super) fn run(self) -> bool {
        let mapping = self.mapping;
        let result = mapping.backing.write_pages(self.index, &self.frames);
        let (number, slot) = (self.index / NODE_PAGES, self.index % NODE_PAGES);
        let count = self.frames.len() as u64;
        let mask = span(slot, count);
        match result {
            Ok(()) => {
                WRITTEN_PAGES.fetch_add(count, Ordering::Relaxed);
            }
            Err(error) => {
                mapping.set_dirty(number, mask);
                *mapping.error.lock() = Some(error);
            }
        }
        mapping.with_node(number, |node| {
            node.writeback.fetch_and(!mask, Ordering::SeqCst)
        });
        mapping.io_done(number);
        mapping.retire();
        result.is_ok()
    }
}

impl Mapping {
    /// Mark `count` pages from `first` on as modified, after modifying them.
    pub fn mark_dirty(self: &Arc<Self>, first: u64, count: u64) {
        let mut index = first;
        let end = first + count;
        while index < end {
            let slot = index % NODE_PAGES;
            let run = (end - index).min(NODE_PAGES - slot);
            self.set_dirty(index / NODE_PAGES, span(slot, run));
            index += run;
        }
    }

    fn set_dirty(self: &Arc<Self>, number: u64, mask: u64) {
        // Counted inside the lock, which excludes `claim_dirty`.
        let first = self.with_node(number, |node| {
            let mask = mask & node.present;
            if mask & !node.dirty.load(Ordering::Relaxed) == 0 {
                // If `claim_dirty` comes later, it finds the new data.
                return false;
            }
            let fresh = mask & !node.dirty.fetch_or(mask, Ordering::AcqRel);
            let count = u64::from(fresh.count_ones());
            DIRTY_PAGES.fetch_add(count, Ordering::Relaxed);
            count > 0 && self.dirty.fetch_add(count, Ordering::Relaxed) == 0
        });
        if first == Some(true) {
            DIRTY
                .lock()
                .insert((self.dev_id, self.ino, self.id), self.clone());
        }
    }

    pub fn has_dirty(&self, index: u64) -> bool {
        self.with_node(index / NODE_PAGES, |node| {
            let state = node.dirty.load(Ordering::Acquire) | node.writeback.load(Ordering::Acquire);
            state >> (index % NODE_PAGES) & 1 != 0
        })
        .unwrap_or(false)
    }

    /// Claim the first run among the pages `todo` of a node that are dirty and
    /// not being written. Clears the pages considered from `todo`.
    fn claim_dirty(self: &Arc<Self>, number: u64, todo: &mut u64) -> Option<WriteOut> {
        let mut nodes = self.shard(number).nodes.write();
        let node = nodes.get_mut(&self.key(number))?;
        let ready = *todo & *node.dirty.get_mut() & !*node.writeback.get_mut();
        if ready == 0 {
            return None;
        }
        let slot = u64::from(ready.trailing_zeros());
        let count = u64::from((ready >> slot).trailing_ones());
        let mask = span(slot, count);
        *todo &= !mask;
        *node.dirty.get_mut() &= !mask;
        *node.writeback.get_mut() |= mask;
        self.count_clean(count);
        let frames = node.frames[slot as usize..(slot + count) as usize].to_vec();
        drop(nodes);
        Some(WriteOut {
            mapping: self.clone(),
            index: number * NODE_PAGES + slot,
            frames,
        })
    }

    /// Call `visit(node, mask)` for the nodes with pages in `first..=last`.
    fn each_node(&self, first: u64, last: u64, mut visit: impl FnMut(u64, u64) -> bool) {
        let mut from = first / NODE_PAGES;
        while let Some(number) = self.next_node(from) {
            if number > last / NODE_PAGES {
                return;
            }
            let start = first.saturating_sub(number * NODE_PAGES);
            let end = (last - number * NODE_PAGES).min(NODE_PAGES - 1);
            if !visit(number, span(start, end - start + 1)) {
                return;
            }
            from = number + 1;
        }
    }

    /// Write the pages in `first..=last` that are dirty now, and stop after
    /// about `limit`. With `settle`, pages that were already being written when
    /// they were modified are waited for and written as well. Returns how many
    /// pages reached the disk.
    fn write_range(self: &Arc<Self>, first: u64, last: u64, limit: u64, settle: bool) -> u64 {
        let mut written = 0;
        self.each_node(first, last, |number, mask| {
            let mut todo = self
                .with_node(number, |node| node.dirty.load(Ordering::Acquire) & mask)
                .unwrap_or(0);
            while written < limit {
                if let Some(write) = self.claim_dirty(number, &mut todo) {
                    let count = write.frames.len() as u64;
                    if write.run() {
                        written += count;
                    }
                    continue;
                }
                let blocked = self
                    .with_node(number, |node| {
                        todo & node.dirty.load(Ordering::Acquire)
                            & node.writeback.load(Ordering::Acquire)
                    })
                    .unwrap_or(0);
                if !settle || blocked == 0 {
                    break;
                }
                self.wait_node(number, blocked, writing);
            }
            written < limit
        });
        written
    }

    fn wait_range(&self, first: u64, last: u64) {
        self.each_node(first, last, |number, mask| {
            self.wait_node(number, mask, writing);
            true
        });
    }

    fn take_error(&self) -> Result<(), VfsError> {
        self.error.lock().take().map_or(Ok(()), Err)
    }

    /// Write all pages that are dirty now and wait until everything written has
    /// reached the device. Reports errors of earlier writes too, once.
    pub fn sync(self: &Arc<Self>) -> Result<(), VfsError> {
        if self.dirty.load(Ordering::Acquire) != 0 {
            self.write_range(0, u64::MAX, u64::MAX, true);
        }
        self.wait_range(0, u64::MAX);
        self.settle();
        self.take_error()
    }

    /// `sync_file_range(2)` for the bytes `start..=end`.
    pub fn sync_range(self: &Arc<Self>, start: u64, end: u64, flags: u32) -> Result<(), VfsError> {
        const WAIT_BEFORE: u32 = 1;
        const WRITE: u32 = 2;
        const WAIT_AFTER: u32 = 4;
        let (first, last) = (start / PAGE, end / PAGE);
        if flags & WAIT_BEFORE != 0 {
            self.wait_range(first, last);
            self.take_error()?;
        }
        if flags & WRITE != 0 {
            self.each_node(first, last, |number, mask| {
                let mut todo = mask;
                while let Some(write) = self.claim_dirty(number, &mut todo) {
                    worker::submit(worker::Work::Write(write));
                }
                true
            });
        }
        if flags & WAIT_AFTER != 0 {
            self.wait_range(first, last);
            self.take_error()?;
        }
        Ok(())
    }

    /// Leave the list of dirty mappings if nothing is dirty any more.
    pub(super) fn settle(&self) {
        let mut list = DIRTY.lock();
        // Whoever dirties the first page afterwards puts the mapping back.
        if self.dirty.load(Ordering::Acquire) == 0 {
            let removed = list.remove(&(self.dev_id, self.ino, self.id));
            drop(list);
            drop(removed);
        }
    }
}

fn writing(node: &Node) -> u64 {
    node.writeback.load(Ordering::Acquire)
}

/// The mapping's pages are gone for good.
pub(super) fn forget(mapping: &Mapping) {
    let removed = DIRTY
        .lock()
        .remove(&(mapping.dev_id, mapping.ino, mapping.id));
    drop(removed);
}

fn dirty_mappings(device: Option<u64>) -> Vec<Arc<Mapping>> {
    let list = DIRTY.lock();
    match device {
        Some(device) => list
            .range((device, 0, 0)..=(device, u64::MAX, u64::MAX))
            .map(|(_, mapping)| mapping.clone())
            .collect(),
        None => list.values().cloned().collect(),
    }
}

/// Write out what is dirty on a device, leaving errors to `sync` of the files.
pub fn flush_device(dev_id: u64) {
    for mapping in dirty_mappings(Some(dev_id)) {
        mapping.write_range(0, u64::MAX, u64::MAX, false);
        mapping.retire();
    }
}

fn sync_mappings(mappings: Vec<Arc<Mapping>>) -> Result<(), VfsError> {
    let mut result = Ok(());
    for mapping in mappings {
        result = result.and(mapping.sync());
        mapping.retire();
    }
    result
}

/// Write out everything dirty on a device and wait for it.
pub fn sync_device(dev_id: u64) -> Result<(), VfsError> {
    sync_mappings(dirty_mappings(Some(dev_id)))
}

/// Write out everything dirty and wait for it.
pub fn sync_all() -> Result<(), VfsError> {
    sync_mappings(dirty_mappings(None))
}

/// Write about `pages` dirty pages of any mapping, to make them reclaimable.
pub(super) fn write_some(pages: u64) -> u64 {
    let mut written = 0;
    for mapping in dirty_mappings(None) {
        if written < pages {
            written += mapping.write_range(0, u64::MAX, pages - written, false);
        }
        mapping.retire();
    }
    written
}

/// Called by writers after dirtying pages: Linux `balance_dirty_pages`. Beyond
/// the background limit a worker writes; beyond the foreground limit the writer
/// helps, so that it cannot dirty memory faster than the disk takes it.
pub(super) fn throttle(mapping: &Arc<Mapping>) {
    let (background, foreground) = limits();
    let dirty = DIRTY_PAGES.load(Ordering::Relaxed);
    if dirty <= background {
        return;
    }
    if dirty > foreground {
        let excess = dirty - (background + foreground) / 2;
        let written = mapping.write_range(0, u64::MAX, excess, false);
        if written < excess {
            write_some(excess - written);
        }
    } else if !CLEANING.swap(true, Ordering::AcqRel) {
        worker::submit(worker::Work::Clean);
    }
}

/// Background work: get below the background limit.
pub(super) fn clean() {
    loop {
        let (background, _) = limits();
        let dirty = DIRTY_PAGES.load(Ordering::Relaxed);
        if dirty <= background || write_some(dirty - background / 2) == 0 {
            break;
        }
    }
    CLEANING.store(false, Ordering::Release);
}

/// Dirty pages of a node, for reclaim.
pub(super) fn unclean(node: &Node) -> u64 {
    node.dirty.load(Ordering::Acquire) | writing(node)
}

/// Frames of the pages `mask` that nobody but the cache refers to.
pub(super) fn unshared(node: &Node, mask: u64) -> u64 {
    slots(mask)
        .filter(|&slot| crate::mm::pmm::refcount(node.frames[slot]) == Ok(1))
        .fold(0, |unshared, slot| unshared | 1 << slot)
}

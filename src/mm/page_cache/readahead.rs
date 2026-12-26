/*
 *
 *       src/mm/page_cache/readahead.rs
 *       Reading pages in, ahead of sequential readers and around faults
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Window sizes follow Linux's mm/readahead.c: a sequential stream starts with
//! a small window that grows to `WINDOW` pages. One page of each window carries
//! a marker; when the reader reaches it, a worker starts reading the next
//! window, so that a steady reader never waits for the disk.

use super::{
    Arc, Lookup, Mapping, NODE_PAGES, Node, Ordering, PAGE, READAHEAD_PAGES, Vec, VfsError,
    reclaim, release, span, worker,
};
use crate::mm::pmm;

/// Largest window for small reads: 128 KiB, Linux's `VM_READAHEAD_PAGES`.
const WINDOW: u64 = 32;
/// Largest single request, for reads that themselves are larger than a window.
const MAX_REQUEST: u64 = 256;
/// Stop reading around faults after this many more misses than hits, Linux's
/// `MMAP_LOTSAMISS`.
const RANDOM_FAULTS: u32 = 100;

/// The window last read for a sequential reader.
#[derive(Clone, Copy)]
pub(super) struct Stream {
    start: u64,
    size: u64,
    /// The marker is this many pages before the end.
    ahead: u64,
}

impl Stream {
    pub(super) const fn new() -> Self {
        Self {
            start: 0,
            size: 0,
            ahead: 0,
        }
    }

    fn marker(&self) -> Option<u64> {
        (self.ahead > 0).then(|| self.start + self.size - self.ahead)
    }
}

/// Linux `get_init_ra_size`.
fn first_size(request: u64, max: u64) -> u64 {
    let size = request.next_power_of_two();
    if size <= max / 32 {
        size * 4
    } else if size <= max / 4 {
        size * 2
    } else {
        max
    }
}

/// Linux `get_next_ra_size`.
fn next_size(size: u64, max: u64) -> u64 {
    if size < max / 16 {
        size * 4
    } else if size <= max / 2 {
        size * 2
    } else {
        max
    }
}

fn max_size(request: u64) -> u64 {
    WINDOW.max(request.min(MAX_REQUEST))
}

/// Pages that are in the cache and wait for their contents.
pub(super) struct Load {
    mapping: Arc<Mapping>,
    index: u64,
    frames: Vec<u64>,
}

impl Load {
    pub(super) fn new(mapping: Arc<Mapping>, index: u64, frames: Vec<u64>) -> Self {
        Self {
            mapping,
            index,
            frames,
        }
    }

    /// Read the pages, and drop them again if that fails.
    pub(super) fn run(self) -> Result<(), VfsError> {
        let result = self.mapping.backing.read_pages(self.index, &self.frames);
        let mut index = self.index;
        let end = index + self.frames.len() as u64;
        while index < end {
            let (number, slot) = (index / NODE_PAGES, index % NODE_PAGES);
            let count = (end - index).min(NODE_PAGES - slot);
            let mask = span(slot, count);
            if result.is_ok() {
                self.mapping.with_node(number, |node| {
                    // Pairs with the load in `find`: the data comes first.
                    node.uptodate.fetch_or(mask, Ordering::SeqCst)
                });
            } else {
                self.mapping.discard(number, mask);
            }
            self.mapping.io_done(number);
            index += count;
        }
        self.mapping.retire();
        result
    }
}

impl Mapping {
    /// `index` is not cached, and a reader wants `request` pages from there on:
    /// Linux `page_cache_sync_ra`.
    pub(super) fn readahead(self: &Arc<Self>, index: u64, request: u64, file_pages: u64) {
        let max = max_size(request);
        let request = request.min(max);
        let previous = self.last_read.load(Ordering::Relaxed);
        let stream = if index == 0 || index.wrapping_sub(previous) <= 1 {
            let size = first_size(request, max);
            Stream {
                start: index,
                size,
                ahead: if size > request {
                    size - request
                } else {
                    size / 2
                },
            }
        } else {
            // Pages in front of this one are the traces of a sequential reader.
            let before = self.cached_before(index, max);
            if before <= request {
                // A random read: leave the state of other readers alone.
                self.load(index, request, None, file_pages, false);
                return;
            }
            let before = if before == index { before * 2 } else { before };
            Stream {
                start: index,
                size: (before + request).min(max),
                ahead: 1,
            }
        };
        *self.stream.lock() = stream;
        self.load(
            stream.start,
            stream.size,
            stream.marker(),
            file_pages,
            false,
        );
    }

    /// A reader reached the marked page `index`: Linux `page_cache_async_ra`.
    pub(super) fn readahead_more(self: &Arc<Self>, index: u64, request: u64, file_pages: u64) {
        let max = max_size(request);
        let request = request.min(max);
        let current = *self.stream.lock();
        let next = if current.marker() == Some(index) {
            let size = next_size(current.size, max);
            Stream {
                start: current.start + current.size,
                size,
                ahead: size,
            }
        } else {
            // Another reader's window. Continue after the pages it brought in.
            let start = self.absent_from(index + 1, max);
            if start - index > max {
                return;
            }
            let size = next_size(start - index + request, max);
            Stream {
                start,
                size,
                ahead: size,
            }
        };
        *self.stream.lock() = next;
        self.load(next.start, next.size, next.marker(), file_pages, true);
    }

    /// A page fault missed `index`. Program text is not used sequentially, but
    /// close together: Linux `do_sync_mmap_readahead`.
    pub(super) fn readahead_around(self: &Arc<Self>, index: u64, file_pages: u64) {
        let misses = self.fault_misses.load(Ordering::Relaxed);
        if misses < RANDOM_FAULTS * 10 {
            self.fault_misses.store(misses + 1, Ordering::Relaxed);
        }
        if misses > RANDOM_FAULTS {
            return;
        }
        let stream = Stream {
            start: index.saturating_sub(WINDOW / 2),
            size: WINDOW,
            ahead: WINDOW / 4,
        };
        *self.stream.lock() = stream;
        self.load(
            stream.start,
            stream.size,
            stream.marker(),
            file_pages,
            false,
        );
    }

    /// How many pages right before `index` are cached, up to `max`.
    fn cached_before(&self, index: u64, max: u64) -> u64 {
        let mut count = 0;
        while count < max.min(index) {
            let last = index - count - 1;
            let slot = last % NODE_PAGES;
            let run = self
                .with_node(last / NODE_PAGES, |node| {
                    u64::from((node.present << (NODE_PAGES - 1 - slot)).leading_ones())
                })
                .unwrap_or(0);
            count += run;
            if run < slot + 1 {
                break;
            }
        }
        count.min(max)
    }

    /// The first page from `index` on that is not cached, looking at `max`.
    fn absent_from(&self, index: u64, max: u64) -> u64 {
        let mut next = index;
        while next < index + max {
            let slot = next % NODE_PAGES;
            let run = self
                .with_node(next / NODE_PAGES, |node| {
                    u64::from((node.present >> slot).trailing_ones())
                })
                .unwrap_or(0);
            next += run;
            if run < NODE_PAGES - slot {
                break;
            }
        }
        next
    }

    /// Read those of `count` pages from `start` on that the file has and the
    /// cache has not. Errors are left to whoever needs a page: it is absent
    /// then, and will be read by itself.
    fn load(
        self: &Arc<Self>,
        start: u64,
        count: u64,
        marker: Option<u64>,
        file_pages: u64,
        background: bool,
    ) {
        let end = start.saturating_add(count).min(file_pages);
        let mut next = start;
        while next < end {
            let Some(load) = self.claim(&mut next, end) else {
                break;
            };
            READAHEAD_PAGES.fetch_add(load.frames.len() as u64, Ordering::Relaxed);
            // Set before the pages can be read, so that no reader misses it.
            if let Some(marker) = marker
                && (load.index..next).contains(&marker)
            {
                self.with_node(marker / NODE_PAGES, |node| {
                    node.marker
                        .fetch_or(1 << (marker % NODE_PAGES), Ordering::Relaxed)
                });
            }
            if background {
                worker::submit(worker::Work::Load(load));
            } else {
                let _ = load.run();
            }
        }
    }

    /// Add the next absent pages in `next..end` to the cache, up to the first
    /// present one, and advance `next`. `None` when there are none or memory is
    /// short.
    fn claim(self: &Arc<Self>, next: &mut u64, end: u64) -> Option<Load> {
        let mut frames: Vec<u64> = Vec::new();
        let mut index = *next;
        let mut spare = [0u64; NODE_PAGES as usize];
        while *next < end {
            let slot = *next % NODE_PAGES;
            let present = self
                .with_node(*next / NODE_PAGES, |node: &Node| node.present)
                .unwrap_or(0)
                >> slot;
            let room = (NODE_PAGES - slot).min(end - *next);
            if present & 1 != 0 {
                if !frames.is_empty() {
                    break;
                }
                *next += u64::from(present.trailing_ones()).min(room);
                index = *next;
                continue;
            }
            let wanted = u64::from(present.trailing_zeros()).min(room) as usize;
            let mut count = 0;
            while count < wanted && !reclaim::is_low() {
                let Some(frame) = pmm::alloc(1) else { break };
                spare[count] = frame;
                count += 1;
            }
            if count == 0 {
                break;
            }
            let inserted = self.insert(*next, &spare[..count], false);
            release(&spare[inserted..count]);
            frames.extend_from_slice(&spare[..inserted]);
            *next += inserted as u64;
            if inserted < wanted {
                if inserted == 0 && frames.is_empty() {
                    // Someone else is reading them now.
                    continue;
                }
                break;
            }
        }
        (!frames.is_empty()).then(|| Load::new(self.clone(), index, frames))
    }

    /// Whether the page at `index` is there and up to date.
    pub fn is_cached(self: &Arc<Self>, index: u64) -> bool {
        matches!(self.find(index, 1, false), Lookup::Ready(_))
    }

    /// Number of pages that a file of `size` bytes has.
    pub fn pages_of(size: u64) -> u64 {
        size.div_ceil(PAGE)
    }
}

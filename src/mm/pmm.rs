/*
 *
 *       src/mm/pmm.rs
 *       Buddy physical frame allocator with per-CPU caches
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Physical frames.
//!
//! Each frame has a small descriptor, like Linux's `struct page`. Its atomic
//! reference count is zero while the frame is free, so sharing and dropping a
//! page takes no lock.
//!
//! Free memory is a binary buddy system under one lock: free blocks of
//! `1 << order` aligned frames, listed by order. Allocating, freeing, merging
//! and failing to find a contiguous block are all bounded by the number of
//! orders. Memory below 16 MiB has lists of its own and is used last, so that
//! ISA DMA still finds some on a long-running system (Linux `ZONE_DMA`).
//!
//! Single frames go through small per-CPU caches in front of the pool, modeled
//! after Linux `struct per_cpu_pages`: each has its own lock, which is
//! uncontended in normal use and lets a CPU that runs out of memory take back
//! what the others hold without interrupting them.
//!
//! Lock order: a CPU cache, then the pool.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

use crate::{
    arch,
    smp::MAX_CPUS,
    sync::{RawSpinLock, SpinLock},
};
use limine::memmap::{Entry, MEMMAP_USABLE};

pub const PAGE_SIZE: u64 = 4096;
static HHDM: AtomicU64 = AtomicU64::new(0);

/// Descriptor of one physical frame.
struct Frame {
    /// Bit 31 is `PINNED`, the rest counts references. Zero while free, and
    /// forever for frames that are not usable RAM.
    refs: AtomicU32,
    /// While allocated, a word for the kernel heap (`set_tag`). `BUDDY` and
    /// the order in the first frame of a block in the pool. Otherwise zero.
    tag: AtomicU32,
    /// Neighbours in a free list, by frame number; zero ends it. Meaningful
    /// in the first frame of a block, under the pool lock.
    next: AtomicU32,
    previous: AtomicU32,
}

const COUNT: u32 = PINNED - 1;
/// The frame belongs to a driver for the life of the system (queue rings, DMA
/// pages). Like Linux's `PageReserved`, freeing one is a bad-page bug in the
/// caller, never a legitimate free.
const PINNED: u32 = 1 << 31;
/// Marks a tag as the order of a free block. Heap tags hold frame numbers,
/// which stay below this, or have bit 31 set.
const BUDDY: u32 = 1 << 30;

/// Address of the descriptor array and its length. Written once by `init`,
/// before any frame is handed out.
static FRAME_MAP: AtomicUsize = AtomicUsize::new(0);
static MANAGED_FRAMES: AtomicUsize = AtomicUsize::new(0);
static FRAMES: AtomicUsize = AtomicUsize::new(0);
/// Free frames in the pool. Changed only under its lock.
static POOL_FREE: AtomicUsize = AtomicUsize::new(0);
static POOL: SpinLock<Pool> = SpinLock::new(Pool::empty());

/// Orders 0 to 18: blocks of 4 KiB to 1 GiB.
const ORDERS: usize = 19;
/// First frame above ISA DMA reach.
const DMA_END: usize = (16 << 20) / PAGE_SIZE as usize;

/// Free lists of one memory zone.
struct Zone {
    /// First block of each order, zero if there is none.
    heads: [u32; ORDERS],
    /// Bit `order` is set while that list is not empty.
    available: u32,
}

struct Pool {
    low: Zone,
    normal: Zone,
}

const CACHE_SLOTS: usize = 64;
const CACHE_REFILL: usize = 16;
const CACHE_DRAIN: usize = 32;

/// Free single frames of one CPU, most recently freed last.
#[repr(align(64))]
struct CpuCache {
    /// Entries of `frames` in use. Changed only under the lock, and separate
    /// from it so that `stats` need not take it.
    count: AtomicU32,
    frames: RawSpinLock<[u32; CACHE_SLOTS]>,
}

static CACHES: [CpuCache; MAX_CPUS] = [const {
    CpuCache {
        count: AtomicU32::new(0),
        frames: RawSpinLock::new([0; CACHE_SLOTS]),
    }
}; MAX_CPUS];
/// Set once CPU-local state can tell which cache is ours.
static CACHES_READY: AtomicBool = AtomicBool::new(false);

/// Descriptor of `frame`, or `None` outside RAM.
#[inline]
fn descriptor(frame: usize) -> Option<&'static Frame> {
    if frame == 0 || frame >= FRAMES.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: the permanent array has one entry for each of `FRAMES` frames.
    Some(unsafe { &*(FRAME_MAP.load(Ordering::Relaxed) as *const Frame).add(frame) })
}

/// Descriptor of a frame known to be in the pool.
#[inline]
fn pooled(frame: usize) -> &'static Frame {
    descriptor(frame).expect("free list leaves RAM")
}

impl Zone {
    const fn empty() -> Self {
        Self {
            heads: [0; ORDERS],
            available: 0,
        }
    }

    fn push(&mut self, first: usize, order: usize) {
        let head = self.heads[order];
        let block = pooled(first);
        block.tag.store(BUDDY | order as u32, Ordering::Relaxed);
        block.next.store(head, Ordering::Relaxed);
        block.previous.store(0, Ordering::Relaxed);
        if head != 0 {
            pooled(head as usize)
                .previous
                .store(first as u32, Ordering::Relaxed);
        }
        self.heads[order] = first as u32;
        self.available |= 1 << order;
    }

    fn remove(&mut self, first: usize, order: usize) {
        let block = pooled(first);
        debug_assert_eq!(block.tag.load(Ordering::Relaxed), BUDDY | order as u32);
        let next = block.next.load(Ordering::Relaxed);
        let previous = block.previous.load(Ordering::Relaxed);
        if previous == 0 {
            self.heads[order] = next;
            if next == 0 {
                self.available &= !(1 << order);
            }
        } else {
            pooled(previous as usize)
                .next
                .store(next, Ordering::Relaxed);
        }
        if next != 0 {
            pooled(next as usize)
                .previous
                .store(previous, Ordering::Relaxed);
        }
        block.tag.store(0, Ordering::Relaxed);
    }

    /// Take a block of `1 << order` frames ending at or below `limit`, from
    /// the smallest order that has one.
    fn take(&mut self, order: usize, limit: usize) -> Option<usize> {
        let mut orders = self.available >> order << order;
        while orders != 0 {
            let found = orders.trailing_zeros() as usize;
            orders &= orders - 1;
            let mut first = self.heads[found] as usize;
            // Without a limit this is the head of the list.
            while first != 0 && first + (1 << order) > limit {
                first = pooled(first).next.load(Ordering::Relaxed) as usize;
            }
            if first == 0 {
                continue;
            }
            self.remove(first, found);
            // Return the upper half until the rest has the right size.
            for order in (order..found).rev() {
                self.push(first + (1 << order), order);
            }
            return Some(first);
        }
        None
    }
}

impl Pool {
    const fn empty() -> Self {
        Self {
            low: Zone::empty(),
            normal: Zone::empty(),
        }
    }

    fn zone(&mut self, frame: usize) -> &mut Zone {
        if frame < DMA_END {
            &mut self.low
        } else {
            &mut self.normal
        }
    }

    /// Take a block of `1 << order` frames ending at or below `limit`.
    fn take_block(&mut self, order: usize, limit: usize) -> Option<usize> {
        if order >= ORDERS {
            return None;
        }
        let first = (limit > DMA_END)
            .then(|| self.normal.take(order, limit))
            .flatten()
            .or_else(|| self.low.take(order, limit))?;
        POOL_FREE.fetch_sub(1 << order, Ordering::Relaxed);
        Some(first)
    }

    /// Return a block whose frames are unreferenced, merging it with its free
    /// buddies. Zones never merge: frame 0 is not RAM, so the block of all low
    /// memory is never free as a whole.
    fn put_block(&mut self, mut first: usize, mut order: usize) {
        POOL_FREE.fetch_add(1 << order, Ordering::Relaxed);
        while order + 1 < ORDERS {
            let buddy = first ^ (1 << order);
            let free = descriptor(buddy).is_some_and(|frame| {
                frame.tag.load(Ordering::Relaxed) == BUDDY | order as u32
                    && frame.refs.load(Ordering::Relaxed) == 0
            });
            if !free {
                break;
            }
            self.zone(buddy).remove(buddy, order);
            first &= buddy;
            order += 1;
        }
        self.zone(first).push(first, order);
    }

    /// Return the frames `[first, end)` as the largest aligned blocks.
    fn put_range(&mut self, mut first: usize, end: usize) {
        while first < end {
            let order = (first.trailing_zeros() as usize)
                .min((end - first).ilog2() as usize)
                .min(ORDERS - 1);
            self.put_block(first, order);
            first += 1 << order;
        }
    }

    /// Take `pages` contiguous frames ending at or below `limit`, returning
    /// what a block of the next order has too much.
    fn take_run(&mut self, pages: usize, limit: usize) -> Option<usize> {
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let first = self.take_block(order, limit)?;
        self.put_range(first + pages, first + (1 << order));
        Some(first)
    }

    /// Find `pages` contiguous frames that no single block holds, by walking
    /// all descriptors. Slow, for callers that cannot do with less (Linux
    /// `alloc_contig_pages`).
    fn take_scattered_run(&mut self, pages: usize, limit: usize) -> Option<usize> {
        let end = limit.min(FRAMES.load(Ordering::Relaxed));
        let (mut start, mut frame) = (1, 1);
        while frame < end {
            let tag = pooled(frame).tag.load(Ordering::Relaxed);
            // Heap tags of live frames are not mistaken for blocks: they are
            // below `BUDDY` or have bit 31 set.
            if tag & (BUDDY | 1 << 31) != BUDDY {
                frame += 1;
                start = frame;
                continue;
            }
            frame += 1 << (tag & !BUDDY);
            if frame - start < pages || start + pages > limit {
                continue;
            }
            let mut block = start;
            while block < frame {
                let order = (pooled(block).tag.load(Ordering::Relaxed) & !BUDDY) as usize;
                self.zone(block).remove(block, order);
                POOL_FREE.fetch_sub(1 << order, Ordering::Relaxed);
                block += 1 << order;
            }
            self.put_range(start + pages, frame);
            return Some(start);
        }
        None
    }
}

pub struct Stats {
    pub frames: usize,
    pub free: usize,
}

pub fn init(entries: &[&Entry], hhdm: u64) {
    assert_eq!(FRAMES.load(Ordering::Relaxed), 0, "PMM initialized twice");
    let usable = || {
        entries
            .iter()
            .filter(|entry| entry.type_ == MEMMAP_USABLE)
            .map(|entry| {
                let end = entry
                    .base
                    .checked_add(entry.length)
                    .expect("usable RAM span overflow");
                // Frame 0 stays unused: it means "none" in free lists.
                let first = entry.base.max(PAGE_SIZE).div_ceil(PAGE_SIZE);
                (first as usize, (end / PAGE_SIZE) as usize)
            })
            .filter(|&(first, end)| first < end)
    };
    let frames = usable().map(|(_, end)| end).max().expect("no usable RAM");
    assert!(frames < BUDDY as usize, "too much RAM");
    let map_pages = (frames * size_of::<Frame>()).div_ceil(PAGE_SIZE as usize);
    // Prefer to leave low memory to ISA DMA.
    let map_first = usable()
        .map(|(first, end)| (first.max(DMA_END), end))
        .chain(usable())
        .find(|&(first, end)| first + map_pages <= end)
        .map(|(first, _)| first)
        .expect("no room for the frame descriptors");
    let map_end = map_first + map_pages;
    let map = hhdm
        .checked_add(map_first as u64 * PAGE_SIZE)
        .expect("HHDM overflow") as usize;
    // SAFETY: the chosen frames are usable RAM and hence in Limine's direct
    // map, and stay reserved. All zeroes is a valid `Frame`.
    unsafe { core::ptr::write_bytes(map as *mut Frame, 0, frames) };
    FRAME_MAP.store(map, Ordering::Relaxed);
    let managed_frames = usable().map(|(first, end)| end - first).sum::<usize>() - map_pages;
    MANAGED_FRAMES.store(managed_frames, Ordering::Release);
    FRAMES.store(frames, Ordering::Release);
    HHDM.store(hhdm, Ordering::Release);
    let mut pool = POOL.lock();
    for (first, end) in usable() {
        // Limine's entries do not overlap; one of them holds the descriptors.
        pool.put_range(first, end.min(map_first).max(first));
        pool.put_range(first.max(map_end).min(end), end);
    }
}

/// Start using the per-CPU caches. Call once the boot CPU knows its index;
/// other CPUs learn theirs before they first allocate.
pub fn enable_cpu_caches() {
    CACHES_READY.store(true, Ordering::Release);
}

pub fn hhdm() -> u64 {
    HHDM.load(Ordering::Acquire)
}

pub fn phys_to_virt(physical: u64) -> usize {
    hhdm().checked_add(physical).expect("HHDM overflow") as usize
}

/// Total and free frames. Reads counters without locking, so a concurrent
/// transfer between a CPU cache and the pool can be off by one batch.
pub fn stats() -> Stats {
    let cached: u32 = CACHES
        .iter()
        .take(crate::boot::cpu_count())
        .map(|cache| cache.count.load(Ordering::Relaxed))
        .sum();
    Stats {
        frames: MANAGED_FRAMES.load(Ordering::Acquire),
        free: POOL_FREE.load(Ordering::Relaxed) + cached as usize,
    }
}

/// Upper bound of the physical frame descriptor array, including holes.
pub(super) fn frame_limit() -> usize {
    FRAMES.load(Ordering::Acquire)
}

/// Tag word of an allocated frame. The kernel heap finds the slab or the size
/// of a large allocation through it. Whoever sets a tag clears it before
/// freeing the frame.
#[inline]
pub(super) fn tag(physical: u64) -> u32 {
    descriptor((physical / PAGE_SIZE) as usize).map_or(0, |frame| frame.tag.load(Ordering::Relaxed))
}

/// See `tag`. The caller owns the frame; `value` is a frame number or has bit
/// 31 set.
#[inline]
pub(super) fn set_tag(physical: u64, value: u32) {
    debug_assert!(value & (BUDDY | 1 << 31) != BUDDY);
    descriptor((physical / PAGE_SIZE) as usize)
        .expect("tagged frame outside RAM")
        .tag
        .store(value, Ordering::Relaxed);
}

/// Reference count word of `frame`, or `None` outside RAM.
#[inline]
fn count_word(frame: usize) -> Option<&'static AtomicU32> {
    descriptor(frame).map(|frame| &frame.refs)
}

fn span(physical: u64, pages: usize) -> Result<(usize, usize), &'static str> {
    if !physical.is_multiple_of(PAGE_SIZE) || pages == 0 {
        return Err("invalid frame span");
    }
    let first = (physical / PAGE_SIZE) as usize;
    let end = first.checked_add(pages).ok_or("frame span overflow")?;
    Ok((first, end))
}

/// Check that every frame of the span is allocated and passes `check`.
fn check_span(
    first: usize,
    end: usize,
    check: impl Fn(u32) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    for frame in first..end {
        let word = count_word(frame).ok_or("frame span out of bounds")?;
        let value = word.load(Ordering::Relaxed);
        if value & COUNT == 0 {
            return Err("frame not allocated");
        }
        check(value)?;
    }
    Ok(())
}

/// Report a frame in an impossible state the way Linux's `bad_page()` does,
/// but stop: someone still uses it, so returning it to the pool would let two
/// owners write it. Called without the allocator locks.
#[cold]
#[inline(never)]
fn bad_page(frame: usize, reason: &str) -> ! {
    panic!(
        "pmm: bad page {:#x}: {reason} (count word {:#x})",
        frame as u64 * PAGE_SIZE,
        count_word(frame).map_or(0, |word| word.load(Ordering::Relaxed)),
    );
}

/// Drop the pin before the owning driver frees the span itself.
pub fn unpin(physical: u64, pages: usize) {
    let Ok((first, end)) = span(physical, pages) else {
        return;
    };
    for word in (first..end).filter_map(count_word) {
        word.fetch_and(!PINNED, Ordering::Relaxed);
    }
}

/// Mark an allocated span as owned for good by a driver; see `PINNED`.
/// Returns false when the span is not allocated.
pub fn pin(physical: u64, pages: usize) -> bool {
    let Ok((first, end)) = span(physical, pages) else {
        return false;
    };
    if check_span(first, end, |_| Ok(())).is_err() {
        return false;
    }
    for word in (first..end).filter_map(count_word) {
        word.fetch_or(PINNED, Ordering::Relaxed);
    }
    true
}

/// Give a frame that just left the pool its first reference.
#[inline]
fn hand_out(frame: usize) {
    let word = count_word(frame).expect("pool frame outside RAM");
    if word.load(Ordering::Relaxed) != 0 {
        bad_page(frame, "free frame is referenced");
    }
    word.store(1, Ordering::Relaxed);
}

/// Run `operation` on this CPU's cache with interrupts masked, or return
/// `None` early in boot.
#[inline]
fn with_cache<T>(operation: impl FnOnce(&AtomicU32, &mut [u32; CACHE_SLOTS]) -> T) -> Option<T> {
    if !CACHES_READY.load(Ordering::Relaxed) {
        return None;
    }
    let flags = arch::irq_save();
    let result = arch::current_cpu_index().map(|cpu| {
        let cache = &CACHES[cpu];
        let mut frames = cache.frames.lock();
        operation(&cache.count, &mut frames)
    });
    arch::irq_restore(flags);
    result
}

/// Move every cached frame back to the pool, whichever CPU holds it (Linux
/// `drain_all_pages`). Returns whether there was one.
#[cold]
fn drain_caches() -> bool {
    let mut drained = false;
    for cache in CACHES.iter().take(crate::boot::cpu_count()) {
        if cache.count.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let flags = arch::irq_save();
        {
            let frames = cache.frames.lock();
            let count = cache.count.load(Ordering::Relaxed) as usize;
            let mut pool = POOL.lock();
            for &frame in &frames[..count] {
                pool.put_block(frame as usize, 0);
            }
            cache.count.store(0, Ordering::Relaxed);
            drained |= count != 0;
        }
        arch::irq_restore(flags);
    }
    drained
}

/// Take single frames from the pool until `out` is full or memory runs out.
fn take_singles(out: &mut [u32]) -> usize {
    let mut pool = POOL.lock();
    for (taken, slot) in out.iter_mut().enumerate() {
        match pool.take_block(0, usize::MAX) {
            Some(frame) => *slot = frame as u32,
            None => return taken,
        }
    }
    out.len()
}

fn alloc_one() -> Option<u64> {
    let cached = with_cache(|count, frames| {
        let mut held = count.load(Ordering::Relaxed) as usize;
        if held == 0 {
            held = take_singles(&mut frames[..CACHE_REFILL]);
            // Splitting a block yields ascending addresses; keep that order.
            frames[..held].reverse();
        }
        let frame = held.checked_sub(1).map(|top| frames[top]);
        count.store(held.saturating_sub(1) as u32, Ordering::Relaxed);
        frame
    })
    .flatten();
    let frame = match cached {
        Some(frame) => frame,
        None => {
            let take = || {
                let mut one = [0];
                (take_singles(&mut one) == 1).then_some(one[0])
            };
            match take() {
                Some(frame) => frame,
                None if drain_caches() => take()?,
                None => return None,
            }
        }
    } as usize;
    hand_out(frame);
    Some(frame as u64 * PAGE_SIZE)
}

/// Contiguous frames ending at or below frame `limit`.
fn alloc_run(pages: usize, limit: usize) -> Option<u64> {
    // A statement of its own, so that the pool is unlocked again before
    // `drain_caches` takes a cache lock and then the pool: a guard in the
    // expression that `or_else` continues would live until the end of it.
    let found = POOL.lock().take_run(pages, limit);
    let first = match found {
        Some(first) => first,
        None => {
            // The caches may hold the frames that complete a block.
            drain_caches();
            let mut pool = POOL.lock();
            pool.take_run(pages, limit)
                .or_else(|| pool.take_scattered_run(pages, limit))?
        }
    };
    for frame in first..first + pages {
        hand_out(frame);
    }
    Some(first as u64 * PAGE_SIZE)
}

/// Like `alloc`, but fail at once when no free block is large enough, for
/// callers that can do with fewer frames.
pub(super) fn alloc_opportunistic(pages: usize) -> Option<u64> {
    if pages <= 1 {
        return alloc(pages);
    }
    let first = POOL.lock().take_run(pages, usize::MAX)?;
    for frame in first..first + pages {
        hand_out(frame);
    }
    Some(first as u64 * PAGE_SIZE)
}

/// Allocation is exclusive: the frame starts with one reference.
pub fn alloc(pages: usize) -> Option<u64> {
    match pages {
        0 => None,
        1 => alloc_one(),
        _ => alloc_run(pages, usize::MAX),
    }
}

/// Allocate `pages` physically contiguous frames whose end stays below
/// `max_end` (exclusive).  Used by ISA DMA, which is limited to 24-bit
/// addresses.
pub fn alloc_below(pages: usize, max_end: u64) -> Option<u64> {
    if pages == 0 {
        return None;
    }
    alloc_run(pages, (max_end / PAGE_SIZE) as usize)
}

/// Return a frame whose last reference is gone.
#[inline]
fn free_one(frame: usize) {
    let cached = with_cache(|count, frames| {
        let mut held = count.load(Ordering::Relaxed) as usize;
        if held == CACHE_SLOTS {
            // The lowest slots were freed longest ago and are cache cold.
            let mut pool = POOL.lock();
            for &cold in &frames[..CACHE_DRAIN] {
                pool.put_block(cold as usize, 0);
            }
            drop(pool);
            frames.copy_within(CACHE_DRAIN.., 0);
            held -= CACHE_DRAIN;
        }
        frames[held] = frame as u32;
        count.store(held as u32 + 1, Ordering::Relaxed);
    });
    if cached.is_none() {
        POOL.lock().put_block(frame, 0);
    }
}

/// Free an exclusively owned frame span. Shared frames must go through
/// `release`; returning an error here prevents a double free from silently
/// dropping another mapping's page.
pub fn free(physical: u64, pages: usize) -> Result<(), &'static str> {
    let (first, end) = span(physical, pages)?;
    for frame in first..end {
        if count_word(frame).is_some_and(|word| word.load(Ordering::Relaxed) & PINNED != 0) {
            bad_page(frame, "freeing a pinned frame");
        }
    }
    check_span(first, end, |value| {
        if value == 1 {
            Ok(())
        } else {
            Err("frame is shared")
        }
    })?;
    for frame in first..end {
        let word = count_word(frame).expect("checked above");
        if word
            .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            bad_page(frame, "frame shared or freed while being freed");
        }
    }
    if pages == 1 {
        free_one(first);
    } else {
        POOL.lock().put_range(first, end);
    }
    Ok(())
}

/// Add one reference to every frame in a span. The caller already holds one,
/// so the frames cannot be freed meanwhile.
pub fn retain(physical: u64, pages: usize) -> Result<(), &'static str> {
    let (first, end) = span(physical, pages)?;
    // Half the range stays as headroom for increments racing with the check.
    check_span(first, end, |value| {
        if value & COUNT > COUNT / 2 {
            Err("frame refcount overflow")
        } else {
            Ok(())
        }
    })?;
    for frame in first..end {
        let word = count_word(frame).expect("checked above");
        if word.fetch_add(1, Ordering::Relaxed) & COUNT == 0 {
            bad_page(frame, "retaining a free frame");
        }
    }
    Ok(())
}

/// Drop one reference from every frame in a span. Frames reaching zero return
/// to the free pool; shared frames stay allocated.
pub fn release(physical: u64, pages: usize) -> Result<(), &'static str> {
    let (first, end) = span(physical, pages)?;
    check_span(first, end, |_| Ok(()))?;
    for frame in first..end {
        let word = count_word(frame).expect("checked above");
        let old = word.fetch_sub(1, Ordering::Release);
        match old & COUNT {
            0 => bad_page(frame, "releasing a free frame"),
            1 => {
                if old & PINNED != 0 {
                    bad_page(frame, "releasing a pinned frame");
                }
                // See everything the other owners did before they let go.
                fence(Ordering::Acquire);
                free_one(frame);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Current reference count for a 4 KiB frame.
pub fn refcount(physical: u64) -> Result<u32, &'static str> {
    let (first, _) = span(physical, 1)?;
    match count_word(first)
        .ok_or("frame out of bounds")?
        .load(Ordering::Acquire)
        & COUNT
    {
        0 => Err("frame not allocated"),
        count => Ok(count),
    }
}

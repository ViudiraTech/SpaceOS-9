/*
 *
 *       src/mm/page_cache.rs
 *       Unified 4 KiB page cache, sequential readahead, LRU reclaim and OOM killer
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Unified 4 KiB physical-frame page cache modelled on Linux `mm/filemap.c`,
//! `mm/readahead.c`, `mm/vmscan.c`, and `mm/oom_kill.c`.
//!
//! Every cached page is backed by a real 4 KiB frame allocated from
//! [`crate::mm::pmm`] and accessed via HHDM. Frames use PMM reference counting
//! (`retain` / `release`) so `MAP_SHARED` user mappings and VFS `read()` /
//! `write()` share the exact same physical page frame without double-caching.
//!
//! Lock order: `PAGE_CACHE` (IRQ-safe `SpinLock`) -> slab / `PMM`.
//! Filesystem loaders, writers, `PageWriteback` callbacks, and `UserAddressSpace`
//! locks are NEVER invoked while `PAGE_CACHE` is held.

use crate::{
    mm::pmm,
    sched::{self, TaskRef, TaskState},
    signal::{self, SIGKILL, SIGKILL_MASK, Signal},
    sync::SpinLock,
    vfs::VfsError,
};
use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

/// Size of a cached page frame in bytes.
pub const PAGE_SIZE: usize = 4096;

/// Minimum sequential readahead window in pages.
pub const RA_MIN_PAGES: u64 = 2;

/// Maximum sequential readahead window in pages.
pub const RA_MAX_PAGES: u64 = 16;

/// Foreground dirty-writeback trigger threshold as a percentage of total RAM.
const DIRTY_RATIO_PERCENT: usize = 20;

/// Target dirty watermark after foreground writeback as a percentage of total RAM.
const DIRTY_BG_RATIO_PERCENT: usize = 10;

/// Minimum dirty page threshold before automatic writeback triggers.
const MIN_DIRTY_THRESHOLD_PAGES: usize = 64;

/// Minimum free PMM frames required before speculative readahead allocates frames.
const MIN_FREE_PAGES_FOR_RA: usize = 32;

/// Upper bound on concurrently tracked per-inode readahead states.
const MAX_RA_TRACKED: usize = 512;

/// Unique cache key for a 4 KiB page within an inode on a block/virtual device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageKey {
    pub dev_id: u64,
    pub ino: u64,
    pub index: u64,
}

impl PageKey {
    pub const fn new(dev_id: u64, ino: u64, index: u64) -> Self {
        Self { dev_id, ino, index }
    }
}

/// Registered backing-store writeback target for dirty pages of an inode.
///
/// Called outside the page cache lock during [`sync_all`],
/// [`sync_inode_registered`], and dirty-page LRU reclaim.
pub trait PageWriteback: Send + Sync {
    fn write_page(&self, index: u64, data: &[u8; PAGE_SIZE]) -> Result<(), VfsError>;
}

/// Reference-counted handle to a cached 4 KiB physical page frame.
///
/// Holds one PMM reference (`pmm::retain`) and releases it on `Drop`, so the
/// underlying frame remains valid even if the page is concurrently evicted
/// from the page cache. Safe for `MAP_SHARED` page faults and zero-copy I/O.
#[derive(Debug)]
pub struct CachedPage {
    key: PageKey,
    phys: u64,
}

impl CachedPage {
    /// Cache key identifying this page.
    pub fn key(&self) -> PageKey {
        self.key
    }

    /// Physical address of the 4 KiB backing frame.
    pub fn phys(&self) -> u64 {
        self.phys
    }

    /// Read-only HHDM pointer to the 4 KiB backing frame.
    pub fn as_ptr(&self) -> *const u8 {
        pmm::phys_to_virt(self.phys) as *const u8
    }

    /// Writable HHDM pointer to the 4 KiB backing frame.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        pmm::phys_to_virt(self.phys) as *mut u8
    }

    /// Copy bytes out of the cached frame starting at `offset` (`offset + dst.len() <= 4096`).
    pub fn copy_to(&self, offset: usize, dst: &mut [u8]) {
        assert!(
            offset <= PAGE_SIZE && dst.len() <= PAGE_SIZE - offset,
            "page_cache: CachedPage::copy_to out of bounds"
        );
        // SAFETY: `self` holds a live PMM reference to `self.phys`, which is
        // permanently mapped in HHDM, and bounds were verified above.
        unsafe {
            let src = (pmm::phys_to_virt(self.phys) as *const u8).add(offset);
            core::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), dst.len());
        }
    }

    /// Copy bytes into the cached frame starting at `offset` (`offset + src.len() <= 4096`).
    pub fn copy_from(&self, offset: usize, src: &[u8]) {
        assert!(
            offset <= PAGE_SIZE && src.len() <= PAGE_SIZE - offset,
            "page_cache: CachedPage::copy_from out of bounds"
        );
        // SAFETY: `self` holds a live PMM reference to `self.phys`, which is
        // permanently mapped in HHDM, and bounds were verified above.
        unsafe {
            let dst = (pmm::phys_to_virt(self.phys) as *mut u8).add(offset);
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
        }
    }

    /// Mark this cached page dirty in the page cache.
    pub fn mark_dirty(&self) {
        mark_dirty(self.key);
    }

    /// Retain an additional PMM reference and return a cloned handle.
    pub fn try_clone(&self) -> Result<Self, VfsError> {
        pmm::retain(self.phys, 1).map_err(|_| VfsError::TooManyReferences)?;
        Ok(Self {
            key: self.key,
            phys: self.phys,
        })
    }

    /// Consume this handle without releasing its PMM reference, transferring
    /// ownership of the reference to the caller (e.g., `UserAddressSpace`).
    pub fn into_raw(self) -> u64 {
        let phys = self.phys;
        core::mem::forget(self);
        phys
    }
}

impl Drop for CachedPage {
    fn drop(&mut self) {
        let _ = pmm::release(self.phys, 1);
    }
}

/// Page cache, writeback, readahead, LRU reclaim and OOM killer telemetry.
///
/// Suitable for `/proc/meminfo` (`Cached:`, `Active:`, `Inactive:`, `Dirty:`).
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
        self.cached_pages.saturating_mul(4)
    }

    pub const fn dirty_kb(&self) -> u64 {
        self.dirty_pages.saturating_mul(4)
    }

    pub const fn active_kb(&self) -> u64 {
        self.active_pages.saturating_mul(4)
    }

    pub const fn inactive_kb(&self) -> u64 {
        self.inactive_pages.saturating_mul(4)
    }
}

/// Alias matching reclaim telemetry naming.
pub type ReclaimStats = PageCacheStats;

struct PageEntry {
    phys: u64,
    dirty: bool,
    referenced: bool,
    active: bool,
    pinned: u32,
    last_access: u64,
    /// Monotonic counter incremented on every write to detect races during writeback.
    dirty_gen: u64,
    // Published before submission. Also serializes fsync and reclaim with
    // range writes so an older snapshot cannot overwrite newer data.
    writing: Option<Arc<sched::Completion>>,
    write_error: Option<VfsError>,
}

#[derive(Clone, Copy, Debug)]
struct ReadaheadState {
    last_index: u64,
    window: u64,
    seq_hits: u64,
    ahead_end: u64,
}

struct PageCacheState {
    pages: BTreeMap<PageKey, PageEntry>,
    pending: alloc::collections::VecDeque<PendingWrite>,
    worker_running: bool,
    /// Inactive LRU ordered by ascending `last_access` (oldest at front).
    inactive_lru: BTreeMap<u64, PageKey>,
    /// Active LRU ordered by ascending `last_access` (oldest at front).
    active_lru: BTreeMap<u64, PageKey>,
    /// Per-inode `(dev_id, ino)` sequential readahead windows.
    readahead: BTreeMap<(u64, u64), ReadaheadState>,
    /// Registered per-inode `(dev_id, ino)` writeback callbacks.
    writebacks: BTreeMap<(u64, u64), Arc<dyn PageWriteback>>,
    clock: u64,
    hits: u64,
    misses: u64,
    dirty_pages: u64,
    reclaimed_pages: u64,
    writeback_count: u64,
    readahead_pages: u64,
}

impl PageCacheState {
    const fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            pending: alloc::collections::VecDeque::new(),
            worker_running: false,
            inactive_lru: BTreeMap::new(),
            active_lru: BTreeMap::new(),
            readahead: BTreeMap::new(),
            writebacks: BTreeMap::new(),
            clock: 0,
            hits: 0,
            misses: 0,
            dirty_pages: 0,
            reclaimed_pages: 0,
            writeback_count: 0,
            readahead_pages: 0,
        }
    }

    fn next_clock(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Mark an existing page as accessed (Linux `folio_mark_accessed` semantics).
    ///
    /// - First hit on an inactive page sets `referenced = true`.
    /// - Second hit on a referenced inactive page promotes it to `active_lru`.
    /// - Hits on an active page refresh its position at the tail of `active_lru`.
    fn touch(&mut self, key: PageKey) {
        let new_clock = self.next_clock();
        let Some(entry) = self.pages.get_mut(&key) else {
            return;
        };
        let old_clock = entry.last_access;
        if !entry.active {
            self.inactive_lru.remove(&old_clock);
            entry.last_access = new_clock;
            if entry.referenced {
                entry.active = true;
                entry.referenced = false;
                self.active_lru.insert(new_clock, key);
            } else {
                entry.referenced = true;
                self.inactive_lru.insert(new_clock, key);
            }
        } else {
            self.active_lru.remove(&old_clock);
            entry.referenced = true;
            entry.last_access = new_clock;
            self.active_lru.insert(new_clock, key);
        }
    }

    /// Insert a newly allocated frame into `inactive_lru`.
    ///
    /// Caller must ensure `key` is not already present in `self.pages`.
    fn insert_new(&mut self, key: PageKey, phys: u64, dirty: bool) {
        let clock = self.next_clock();
        if dirty {
            self.dirty_pages = self.dirty_pages.saturating_add(1);
        }
        self.inactive_lru.insert(clock, key);
        self.pages.insert(
            key,
            PageEntry {
                phys,
                dirty,
                referenced: false,
                active: false,
                pinned: 0,
                last_access: clock,
                dirty_gen: u64::from(dirty),
                writing: None,
                write_error: None,
            },
        );
    }

    /// Remove `key` from `pages` and its LRU list, returning its physical frame.
    fn remove_entry(&mut self, key: PageKey) -> Option<u64> {
        let entry = self.pages.remove(&key)?;
        if entry.active {
            self.active_lru.remove(&entry.last_access);
        } else {
            self.inactive_lru.remove(&entry.last_access);
        }
        if entry.dirty {
            self.dirty_pages = self.dirty_pages.saturating_sub(1);
        }
        Some(entry.phys)
    }

    /// Mark an existing cached page dirty and advance its dirty generation.
    fn set_dirty(&mut self, key: PageKey) -> bool {
        let Some(entry) = self.pages.get_mut(&key) else {
            return false;
        };
        if !entry.dirty {
            entry.dirty = true;
            self.dirty_pages = self.dirty_pages.saturating_add(1);
        }
        entry.dirty_gen = entry.dirty_gen.wrapping_add(1);
        self.touch(key);
        true
    }

    /// Move a page from `active_lru` to `inactive_lru` (or clear its referenced bit
    /// on first pass if `second_chance` is true).
    fn demote_active_batch(&mut self, max_move: usize, second_chance: bool) -> usize {
        let mut moved = 0usize;
        let scan_limit = max_move.max(1).min(self.active_lru.len());
        let candidates: Vec<(u64, PageKey)> = self
            .active_lru
            .iter()
            .take(scan_limit)
            .map(|(&ts, &k)| (ts, k))
            .collect();

        for (old_ts, key) in candidates {
            let new_clock = self.next_clock();
            let Some(entry) = self.pages.get_mut(&key) else {
                self.active_lru.remove(&old_ts);
                continue;
            };
            if !entry.active || entry.last_access != old_ts {
                continue;
            }
            self.active_lru.remove(&old_ts);
            entry.last_access = new_clock;
            if second_chance && entry.referenced {
                entry.referenced = false;
                self.active_lru.insert(new_clock, key);
            } else {
                entry.active = false;
                entry.referenced = false;
                self.inactive_lru.insert(new_clock, key);
                moved += 1;
            }
        }
        moved
    }

    /// Update sequential readahead tracking for `(dev_id, ino)` and return a range
    /// of page indices `[start, end)` to prefetch (empty if random or already covered).
    fn update_readahead(
        &mut self,
        dev_id: u64,
        ino: u64,
        page_index: u64,
        max_page: u64,
    ) -> (u64, u64) {
        let ra_key = (dev_id, ino);
        if !self.readahead.contains_key(&ra_key) && self.readahead.len() >= MAX_RA_TRACKED {
            self.readahead.clear();
        }
        let state = self.readahead.entry(ra_key).or_insert(ReadaheadState {
            last_index: page_index,
            window: RA_MIN_PAGES,
            seq_hits: 0,
            ahead_end: page_index.saturating_add(1),
        });

        if page_index == state.last_index {
            return (0, 0);
        }

        if page_index == state.last_index.saturating_add(1) {
            state.last_index = page_index;
            state.seq_hits = state.seq_hits.saturating_add(1);
            let window = state.window.clamp(RA_MIN_PAGES, RA_MAX_PAGES);
            let desired_end = page_index
                .saturating_add(1)
                .saturating_add(window)
                .min(max_page);
            let start = state.ahead_end.max(page_index.saturating_add(1));
            state.window = window.saturating_mul(2).min(RA_MAX_PAGES);
            if start < desired_end {
                let capped_end = desired_end.min(start.saturating_add(RA_MAX_PAGES));
                state.ahead_end = capped_end;
                return (start, capped_end);
            }
            return (0, 0);
        }

        // Non-sequential jump: reset window to minimum.
        state.last_index = page_index;
        state.window = RA_MIN_PAGES;
        state.seq_hits = 0;
        state.ahead_end = page_index.saturating_add(1);
        (0, 0)
    }
}

static PAGE_CACHE: SpinLock<PageCacheState> = SpinLock::new(PageCacheState::new());
static OOM_KILLS: AtomicU64 = AtomicU64::new(0);

/// Copy from a physical frame mapped in HHDM into `dst`.
///
/// # Safety
/// `phys` must be a valid, currently allocated 4 KiB PMM frame that remains alive
/// for the duration of the copy, and `offset + dst.len() <= PAGE_SIZE`.
unsafe fn copy_from_phys(phys: u64, offset: usize, dst: &mut [u8]) {
    // SAFETY: caller upholds live HHDM frame and bounds invariants.
    unsafe {
        let src = (pmm::phys_to_virt(phys) as *const u8).add(offset);
        core::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), dst.len());
    }
}

/// Copy `src` into a physical frame mapped in HHDM at `offset`.
///
/// # Safety
/// `phys` must be a valid, currently allocated 4 KiB PMM frame that remains alive
/// for the duration of the copy, and `offset + src.len() <= PAGE_SIZE`.
unsafe fn copy_to_phys(phys: u64, offset: usize, src: &[u8]) {
    // SAFETY: caller upholds live HHDM frame and bounds invariants.
    unsafe {
        let dst = (pmm::phys_to_virt(phys) as *mut u8).add(offset);
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
    }
}

/// Zero bytes `[offset..offset + len]` in a physical frame mapped in HHDM.
///
/// # Safety
/// `phys` must be a valid, currently allocated 4 KiB PMM frame that remains alive
/// for the duration of the write, and `offset + len <= PAGE_SIZE`.
unsafe fn zero_phys(phys: u64, offset: usize, len: usize) {
    // SAFETY: caller upholds live HHDM frame and bounds invariants.
    unsafe {
        let dst = (pmm::phys_to_virt(phys) as *mut u8).add(offset);
        core::ptr::write_bytes(dst, 0, len);
    }
}

/// Allocate one 4 KiB PMM frame, attempting page-cache reclaim if PMM is full.
fn alloc_frame_with_reclaim() -> Result<u64, VfsError> {
    if let Some(phys) = pmm::alloc(1) {
        return Ok(phys);
    }
    let _ = reclaim_pages(16);
    pmm::alloc(1).ok_or(VfsError::NoMemory)
}

fn dirty_thresholds() -> (u64, u64) {
    let total = pmm::stats().frames;
    let high = (total.saturating_mul(DIRTY_RATIO_PERCENT) / 100).max(MIN_DIRTY_THRESHOLD_PAGES);
    let low =
        (total.saturating_mul(DIRTY_BG_RATIO_PERCENT) / 100).max(MIN_DIRTY_THRESHOLD_PAGES / 2);
    (high as u64, low as u64)
}

/// Look up `key` in the unified page cache.
///
/// On hit, updates LRU state and returns the frame's physical address.
/// Callers that need the frame to outlive concurrent reclaim should use
/// [`lookup_retained`] instead.
pub fn lookup(key: PageKey) -> Option<u64> {
    let mut cache = PAGE_CACHE.lock();
    if let Some(phys) = cache.pages.get(&key).map(|e| e.phys) {
        cache.hits = cache.hits.saturating_add(1);
        cache.touch(key);
        Some(phys)
    } else {
        cache.misses = cache.misses.saturating_add(1);
        None
    }
}

/// Look up `key` and return a PMM-retained [`CachedPage`] handle.
///
/// Retains the frame under the cache lock so concurrent eviction cannot free
/// the physical page while the caller uses it.
pub fn lookup_retained(key: PageKey) -> Option<CachedPage> {
    let mut cache = PAGE_CACHE.lock();
    let phys = match cache.pages.get(&key) {
        Some(entry) => entry.phys,
        None => {
            cache.misses = cache.misses.saturating_add(1);
            return None;
        }
    };
    if pmm::retain(phys, 1).is_err() {
        return None;
    }
    cache.hits = cache.hits.saturating_add(1);
    cache.touch(key);
    Some(CachedPage { key, phys })
}

fn get_or_load_inner(
    key: PageKey,
    retain: bool,
    loader: impl FnOnce(&mut [u8; PAGE_SIZE]) -> Result<usize, VfsError>,
) -> Result<u64, VfsError> {
    // Fast path: check cache under lock.
    {
        let mut cache = PAGE_CACHE.lock();
        if let Some(phys) = cache.pages.get(&key).map(|e| e.phys) {
            if retain {
                pmm::retain(phys, 1).map_err(|_| VfsError::TooManyReferences)?;
            }
            cache.hits = cache.hits.saturating_add(1);
            cache.touch(key);
            return Ok(phys);
        }
        cache.misses = cache.misses.saturating_add(1);
    }

    // Slow path: allocate and populate frame outside the cache lock.
    let new_phys = alloc_frame_with_reclaim()?;
    // SAFETY: `new_phys` was just allocated exclusively for this load and is not
    // yet visible to any other CPU or mapping.
    let page_buf: &mut [u8; PAGE_SIZE] = unsafe {
        let ptr = pmm::phys_to_virt(new_phys) as *mut [u8; PAGE_SIZE];
        core::ptr::write_bytes(ptr as *mut u8, 0, PAGE_SIZE);
        &mut *ptr
    };

    let loaded = match loader(page_buf) {
        Ok(n) => n.min(PAGE_SIZE),
        Err(err) => {
            let _ = pmm::release(new_phys, 1);
            return Err(err);
        }
    };
    if loaded < PAGE_SIZE {
        page_buf[loaded..PAGE_SIZE].fill(0);
    }

    // Insert into cache; handle race if another CPU loaded the same key concurrently.
    let mut discard_phys: Option<u64> = None;
    let result_phys = {
        let mut cache = PAGE_CACHE.lock();
        if let Some(existing_phys) = cache.pages.get(&key).map(|e| e.phys) {
            if retain && pmm::retain(existing_phys, 1).is_err() {
                drop(cache);
                let _ = pmm::release(new_phys, 1);
                return Err(VfsError::TooManyReferences);
            }
            cache.touch(key);
            discard_phys = Some(new_phys);
            existing_phys
        } else {
            if retain && pmm::retain(new_phys, 1).is_err() {
                drop(cache);
                let _ = pmm::release(new_phys, 1);
                return Err(VfsError::TooManyReferences);
            }
            cache.insert_new(key, new_phys, false);
            new_phys
        }
    };

    if let Some(unused) = discard_phys {
        let _ = pmm::release(unused, 1);
    }
    Ok(result_phys)
}

/// Fetch `key` from the page cache, loading it via `loader` into a freshly
/// allocated PMM frame on miss.
///
/// The tail `[loaded..4096]` is zero-filled automatically.
pub fn get_or_load(
    key: PageKey,
    loader: impl FnOnce(&mut [u8; PAGE_SIZE]) -> Result<usize, VfsError>,
) -> Result<u64, VfsError> {
    get_or_load_inner(key, false, loader)
}

/// Fetch `key` from the page cache and return a PMM-retained [`CachedPage`].
///
/// Safe for `MAP_SHARED` page faults: the retained reference keeps the frame
/// valid across concurrent LRU reclaim.
pub fn get_or_load_retained(
    key: PageKey,
    loader: impl FnOnce(&mut [u8; PAGE_SIZE]) -> Result<usize, VfsError>,
) -> Result<CachedPage, VfsError> {
    let phys = get_or_load_inner(key, true, loader)?;
    Ok(CachedPage { key, phys })
}

/// Speculatively prefetch pages `[start..end)` into `inactive_lru` without
/// disturbing hit/miss counters or failing the foreground read on error.
fn prefetch_range(
    dev_id: u64,
    ino: u64,
    start: u64,
    end: u64,
    loader: &mut impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<usize, VfsError>,
) {
    for ra_idx in start..end {
        if pmm::stats().free <= MIN_FREE_PAGES_FOR_RA {
            break;
        }
        let key = PageKey::new(dev_id, ino, ra_idx);
        if PAGE_CACHE.lock().pages.contains_key(&key) {
            continue;
        }
        let Some(new_phys) = pmm::alloc(1) else {
            break;
        };
        // SAFETY: `new_phys` is exclusively owned until published to the cache.
        let page_buf: &mut [u8; PAGE_SIZE] = unsafe {
            let ptr = pmm::phys_to_virt(new_phys) as *mut [u8; PAGE_SIZE];
            core::ptr::write_bytes(ptr as *mut u8, 0, PAGE_SIZE);
            &mut *ptr
        };
        let loaded = match loader(ra_idx, page_buf) {
            Ok(n) => n.min(PAGE_SIZE),
            Err(_) => {
                let _ = pmm::release(new_phys, 1);
                break;
            }
        };
        if loaded < PAGE_SIZE {
            page_buf[loaded..PAGE_SIZE].fill(0);
        }
        let mut discard = false;
        {
            let mut cache = PAGE_CACHE.lock();
            if cache.pages.contains_key(&key) {
                discard = true;
            } else {
                cache.insert_new(key, new_phys, false);
                cache.readahead_pages = cache.readahead_pages.saturating_add(1);
            }
        }
        if discard {
            let _ = pmm::release(new_phys, 1);
        }
    }
}

/// Read up to `buf.len()` bytes from `(dev_id, ino)` at `offset` through the
/// unified page cache with adaptive sequential readahead (up to `RA_MAX_PAGES`).
pub fn read_at(
    dev_id: u64,
    ino: u64,
    file_size: u64,
    offset: u64,
    buf: &mut [u8],
    loader: &mut impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<usize, VfsError>,
) -> Result<usize, VfsError> {
    if offset >= file_size || buf.is_empty() {
        return Ok(0);
    }
    let to_read = (file_size - offset).min(buf.len() as u64) as usize;
    let max_page = file_size.div_ceil(PAGE_SIZE as u64);
    let mut done = 0usize;

    while done < to_read {
        let cur_off = offset
            .checked_add(done as u64)
            .ok_or(VfsError::InvalidArgument)?;
        let page_index = cur_off / PAGE_SIZE as u64;
        let page_off = (cur_off % PAGE_SIZE as u64) as usize;
        let chunk = (PAGE_SIZE - page_off).min(to_read - done);
        let key = PageKey::new(dev_id, ino, page_index);

        let page = get_or_load_retained(key, |frame| loader(page_index, frame))?;
        page.copy_to(page_off, &mut buf[done..done + chunk]);
        drop(page);
        done += chunk;

        let (ra_start, ra_end) = PAGE_CACHE
            .lock()
            .update_readahead(dev_id, ino, page_index, max_page);
        if ra_start < ra_end {
            prefetch_range(dev_id, ino, ra_start, ra_end, loader);
        }
    }

    Ok(done)
}

/// Write `data` to `(dev_id, ino)` at `offset` through the unified page cache.
///
/// Updates cached pages in place (skipping disk reads on full-page overwrites),
/// marks modified pages dirty, and triggers foreground writeback via `writer`
/// when global dirty pages exceed `DIRTY_RATIO_PERCENT` of physical RAM.
pub fn write_at(
    dev_id: u64,
    ino: u64,
    offset: u64,
    data: &[u8],
    loader: &mut impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<usize, VfsError>,
    writer: &mut impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), VfsError>,
) -> Result<usize, VfsError> {
    if data.is_empty() {
        return Ok(0);
    }
    if offset.checked_add(data.len() as u64).is_none() {
        return Err(VfsError::InvalidArgument);
    }

    let mut done = 0usize;
    while done < data.len() {
        let cur_off = offset + done as u64;
        let page_index = cur_off / PAGE_SIZE as u64;
        let page_off = (cur_off % PAGE_SIZE as u64) as usize;
        let chunk = (PAGE_SIZE - page_off).min(data.len() - done);
        let slice = &data[done..done + chunk];
        let key = PageKey::new(dev_id, ino, page_index);

        // Fast path: page is already cached — update in place under lock so
        // concurrent writeback observes atomic data + dirty_gen updates.
        let hit = {
            let mut cache = PAGE_CACHE.lock();
            if let Some(phys) = cache.pages.get(&key).map(|e| e.phys) {
                // SAFETY: `phys` is owned by the cache while `PAGE_CACHE` is held,
                // and `page_off + slice.len() <= PAGE_SIZE`.
                unsafe { copy_to_phys(phys, page_off, slice) };
                cache.hits = cache.hits.saturating_add(1);
                cache.set_dirty(key);
                true
            } else {
                cache.misses = cache.misses.saturating_add(1);
                false
            }
        };

        if !hit {
            let new_phys = match alloc_frame_with_reclaim() {
                Ok(p) => p,
                Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
            };
            // SAFETY: `new_phys` is exclusively owned until inserted into cache.
            let page_buf: &mut [u8; PAGE_SIZE] = unsafe {
                let ptr = pmm::phys_to_virt(new_phys) as *mut [u8; PAGE_SIZE];
                core::ptr::write_bytes(ptr as *mut u8, 0, PAGE_SIZE);
                &mut *ptr
            };

            if page_off != 0 || chunk != PAGE_SIZE {
                match loader(page_index, page_buf) {
                    Ok(n) => {
                        let loaded = n.min(PAGE_SIZE);
                        if loaded < PAGE_SIZE {
                            page_buf[loaded..PAGE_SIZE].fill(0);
                        }
                    }
                    Err(e) => {
                        let _ = pmm::release(new_phys, 1);
                        return if done > 0 { Ok(done) } else { Err(e) };
                    }
                }
            }
            page_buf[page_off..page_off + chunk].copy_from_slice(slice);

            let mut discard_new = false;
            {
                let mut cache = PAGE_CACHE.lock();
                if let Some(existing_phys) = cache.pages.get(&key).map(|e| e.phys) {
                    // Another CPU inserted `key` concurrently: apply only our written
                    // byte range so we never clobber concurrent writes to other offsets.
                    // SAFETY: `existing_phys` is live while `PAGE_CACHE` is held.
                    unsafe { copy_to_phys(existing_phys, page_off, slice) };
                    cache.set_dirty(key);
                    discard_new = true;
                } else {
                    cache.insert_new(key, new_phys, true);
                }
            }
            if discard_new {
                let _ = pmm::release(new_phys, 1);
            }
        }

        done += chunk;
    }

    // Dirty-ratio throttling: flush dirty pages if global dirty count exceeds threshold.
    let (dirty_high, dirty_low) = dirty_thresholds();
    let cur_dirty = PAGE_CACHE.lock().dirty_pages;
    if cur_dirty >= dirty_high {
        let _ = sync_inode_limited(
            dev_id,
            ino,
            writer,
            cur_dirty.saturating_sub(dirty_low) as usize,
        );
        if PAGE_CACHE.lock().dirty_pages >= dirty_high {
            let _ = sync_all();
        }
    }

    Ok(done)
}

/// Register a persistent writeback callback for `(dev_id, ino)`.
///
/// Enables [`sync_all`], [`sync_inode_registered`], and dirty-page LRU reclaim
/// to flush dirty pages of this inode back to storage.
pub fn register_writeback(dev_id: u64, ino: u64, flusher: Arc<dyn PageWriteback>) {
    let old = PAGE_CACHE.lock().writebacks.insert((dev_id, ino), flusher);
    drop(old);
}

/// Remove the registered writeback callback for `(dev_id, ino)`.
pub fn unregister_writeback(dev_id: u64, ino: u64) {
    let old = PAGE_CACHE.lock().writebacks.remove(&(dev_id, ino));
    drop(old);
}

/// Mark an existing cached page dirty (e.g., on writable `MAP_SHARED` fault or `msync`).
///
/// Returns `true` if the page was present in the cache.
pub fn mark_dirty(key: PageKey) -> bool {
    PAGE_CACHE.lock().set_dirty(key)
}

/// Increment a cached page's pin count so LRU reclaim will not evict it.
pub fn pin_page(key: PageKey) -> bool {
    let mut cache = PAGE_CACHE.lock();
    if let Some(entry) = cache.pages.get_mut(&key) {
        entry.pinned = entry.pinned.saturating_add(1);
        true
    } else {
        false
    }
}

/// Decrement a cached page's pin count.
pub fn unpin_page(key: PageKey) -> bool {
    let mut cache = PAGE_CACHE.lock();
    if let Some(entry) = cache.pages.get_mut(&key) {
        entry.pinned = entry.pinned.saturating_sub(1);
        true
    } else {
        false
    }
}

// One worker drains queued pages, with at most one outstanding request
// per cache entry. A replaced page cannot inherit an old page's request.
struct WriteRequest {
    key: PageKey,
    done: Arc<sched::Completion>,
}

impl WriteRequest {
    fn owns(&self, page: &PageEntry) -> bool {
        page.writing
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &self.done))
    }

    fn run(
        &self,
        buf: &mut [u8; PAGE_SIZE],
        writer: &mut impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), VfsError>,
        defer_error: bool,
    ) -> Result<bool, VfsError> {
        let generation = {
            let cache = PAGE_CACHE.lock();
            let Some(page) = cache.pages.get(&self.key).filter(|p| self.owns(p)) else {
                drop(cache);
                self.done.complete();
                return Ok(false);
            };
            // SAFETY: PAGE_CACHE protects this frame during the snapshot.
            unsafe { copy_from_phys(page.phys, 0, &mut buf[..]) };
            page.dirty_gen
        };
        let result = writer(self.key.index, buf);
        let mut cache = PAGE_CACHE.lock();
        if let Some(page) = cache.pages.get_mut(&self.key).filter(|p| self.owns(p)) {
            page.writing = None;
            if let Err(e) = result {
                if defer_error {
                    page.write_error = Some(e);
                }
            } else if page.dirty && page.dirty_gen == generation {
                page.dirty = false;
                cache.dirty_pages -= 1;
            }
        }
        if result.is_ok() {
            cache.writeback_count = cache.writeback_count.saturating_add(1);
        }
        drop(cache);
        self.done.complete();
        result.map(|_| true)
    }
}

type PendingWrite = (WriteRequest, Arc<dyn PageWriteback>);

fn drain_writes() {
    let mut buf = Box::new([0u8; PAGE_SIZE]);
    loop {
        let mut cache = PAGE_CACHE.lock();
        let Some((request, flusher)) = cache.pending.pop_front() else {
            cache.worker_running = false;
            break;
        };
        drop(cache);
        let _ = request.run(
            &mut buf,
            &mut |idx, data| flusher.write_page(idx, data),
            true,
        );
    }
}

fn wait_range(lo: PageKey, hi: PageKey) -> Result<(), VfsError> {
    let pending: Vec<_> = PAGE_CACHE
        .lock()
        .pages
        .range(lo..=hi)
        .filter_map(|(_, p)| p.writing.clone())
        .collect();
    for done in pending {
        done.wait();
    }
    let mut error = None;
    for (_, page) in PAGE_CACHE.lock().pages.range_mut(lo..=hi) {
        if let Some(e) = page.write_error.take() {
            error = Some(e);
        }
    }
    error.map_or(Ok(()), Err)
}

pub fn sync_file_range(
    dev_id: u64,
    ino: u64,
    start: u64,
    end: u64,
    flags: u32,
) -> Result<(), VfsError> {
    const WAIT_BEFORE: u32 = 1;
    const WRITE: u32 = 2;
    const WAIT_AFTER: u32 = 4;
    let lo = PageKey::new(dev_id, ino, start / PAGE_SIZE as u64);
    let hi = PageKey::new(dev_id, ino, end / PAGE_SIZE as u64);
    if flags & WAIT_BEFORE != 0 {
        wait_range(lo, hi)?;
    }
    if flags & WRITE != 0 {
        let mut cache = PAGE_CACHE.lock();
        if let Some(flusher) = cache.writebacks.get(&(dev_id, ino)).cloned() {
            let PageCacheState { pending, pages, .. } = &mut *cache;
            for (&key, page) in pages.range_mut(lo..=hi) {
                if !page.dirty || page.writing.is_some() {
                    continue;
                }
                let done = Arc::new(sched::Completion::new());
                page.writing = Some(done.clone());
                pending.push_back((WriteRequest { key, done }, flusher.clone()));
            }
            let start_worker = !pending.is_empty() && !cache.worker_running;
            if start_worker {
                cache.worker_running = true;
            }
            drop(cache);
            // Early boot and resource exhaustion can require inline submission.
            if start_worker && sched::spawn(drain_writes, 0).is_err() {
                drain_writes();
            }
        }
    }
    if flags & WAIT_AFTER != 0 {
        wait_range(lo, hi)?;
    }
    Ok(())
}

fn sync_inode_limited(
    dev_id: u64,
    ino: u64,
    writer: &mut impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), VfsError>,
    limit: usize,
) -> Result<usize, VfsError> {
    let lo = PageKey::new(dev_id, ino, 0);
    let hi = PageKey::new(dev_id, ino, u64::MAX);
    let dirty: Vec<_> = PAGE_CACHE
        .lock()
        .pages
        .range(lo..=hi)
        .filter(|(_, p)| p.dirty)
        .take(limit)
        .map(|(&key, _)| key)
        .collect();
    if dirty.is_empty() {
        return Ok(0);
    }
    let mut buf = Box::new([0u8; PAGE_SIZE]);
    let mut flushed = 0;
    for key in dirty {
        loop {
            let mut cache = PAGE_CACHE.lock();
            let Some(page) = cache.pages.get_mut(&key) else {
                break;
            };
            if let Some(done) = page.writing.clone() {
                drop(cache);
                done.wait();
                continue;
            }
            if let Some(e) = page.write_error.take() {
                return Err(e);
            }
            if !page.dirty {
                break;
            }
            let done = Arc::new(sched::Completion::new());
            page.writing = Some(done.clone());
            drop(cache);
            flushed += usize::from(WriteRequest { key, done }.run(&mut buf, writer, false)?);
            break;
        }
    }
    Ok(flushed)
}

/// Write back all dirty cached pages belonging to `(dev_id, ino)` in ascending
/// page-index order using `writer`. Returns the number of pages written back.
pub fn sync_inode(
    dev_id: u64,
    ino: u64,
    writer: &mut impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), VfsError>,
) -> Result<usize, VfsError> {
    sync_inode_limited(dev_id, ino, writer, usize::MAX)
}

/// Write back all dirty cached pages of `(dev_id, ino)` using its registered
/// [`PageWriteback`] callback.
pub fn sync_inode_registered(dev_id: u64, ino: u64) -> Result<usize, VfsError> {
    let flusher = PAGE_CACHE.lock().writebacks.get(&(dev_id, ino)).cloned();
    let Some(flusher) = flusher else {
        return Ok(0);
    };
    sync_inode(dev_id, ino, &mut |idx, data| flusher.write_page(idx, data))
}

/// Write back all dirty cached pages across all inodes that have a registered
/// [`PageWriteback`] hook. Returns the total number of pages written back.
pub fn sync_all() -> Result<usize, VfsError> {
    let targets: Vec<(u64, u64, Arc<dyn PageWriteback>)> = {
        let cache = PAGE_CACHE.lock();
        cache
            .writebacks
            .iter()
            .map(|(&(dev_id, ino), flusher)| (dev_id, ino, flusher.clone()))
            .collect()
    };

    let mut total = 0usize;
    let mut first_err: Option<VfsError> = None;
    for (dev_id, ino, flusher) in targets {
        match sync_inode(dev_id, ino, &mut |idx, data| flusher.write_page(idx, data)) {
            Ok(n) => total += n,
            Err(err) if first_err.is_none() => first_err = Some(err),
            Err(_) => {}
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(total),
    }
}

/// Write back all dirty cached pages belonging to `dev_id` that have a
/// registered [`PageWriteback`] hook. Returns the number of pages written back.
pub fn sync_device(dev_id: u64) -> Result<usize, VfsError> {
    let targets: Vec<(u64, Arc<dyn PageWriteback>)> = {
        let cache = PAGE_CACHE.lock();
        cache
            .writebacks
            .range((dev_id, 0)..=(dev_id, u64::MAX))
            .map(|(&(_, ino), flusher)| (ino, flusher.clone()))
            .collect()
    };

    let mut total = 0usize;
    let mut first_err: Option<VfsError> = None;
    for (ino, flusher) in targets {
        match sync_inode(dev_id, ino, &mut |idx, data| flusher.write_page(idx, data)) {
            Ok(n) => total += n,
            Err(err) if first_err.is_none() => first_err = Some(err),
            Err(_) => {}
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(total),
    }
}

/// Drop all cached pages, readahead entries, and writeback hooks for `dev_id`.
///
/// Releases the underlying PMM frames outside the cache lock.
pub fn invalidate_device(dev_id: u64) -> usize {
    let frames: Vec<u64> = {
        let mut cache = PAGE_CACHE.lock();
        let lo = PageKey::new(dev_id, 0, 0);
        let hi = PageKey::new(dev_id, u64::MAX, u64::MAX);
        let keys: Vec<PageKey> = cache.pages.range(lo..=hi).map(|(&k, _)| k).collect();
        let mut released = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(phys) = cache.remove_entry(key) {
                released.push(phys);
            }
        }
        let ra_keys: Vec<(u64, u64)> = cache
            .readahead
            .range((dev_id, 0)..=(dev_id, u64::MAX))
            .map(|(&k, _)| k)
            .collect();
        for k in ra_keys {
            cache.readahead.remove(&k);
        }
        let wb_keys: Vec<(u64, u64)> = cache
            .writebacks
            .range((dev_id, 0)..=(dev_id, u64::MAX))
            .map(|(&k, _)| k)
            .collect();
        for k in wb_keys {
            cache.writebacks.remove(&k);
        }
        released
    };

    let count = frames.len();
    for phys in frames {
        let _ = pmm::release(phys, 1);
    }
    count
}

/// Drop all cached pages for `(dev_id, ino)` and release their PMM frames.
///
/// Returns the number of pages invalidated.
pub fn invalidate_inode(dev_id: u64, ino: u64) -> usize {
    let frames: Vec<u64> = {
        let mut cache = PAGE_CACHE.lock();
        let lo = PageKey::new(dev_id, ino, 0);
        let hi = PageKey::new(dev_id, ino, u64::MAX);
        let keys: Vec<PageKey> = cache.pages.range(lo..=hi).map(|(&k, _)| k).collect();
        let mut released = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(phys) = cache.remove_entry(key) {
                released.push(phys);
            }
        }
        cache.readahead.remove(&(dev_id, ino));
        released
    };

    let count = frames.len();
    for phys in frames {
        let _ = pmm::release(phys, 1);
    }
    count
}

/// Truncate cached pages of `(dev_id, ino)` to `new_size` bytes.
///
/// Drops all pages completely past `new_size` and zeros the trailing bytes
/// `[new_size % 4096 .. 4096]` of any cached boundary page.
pub fn truncate_inode(dev_id: u64, ino: u64, new_size: u64) {
    let first_drop = new_size.div_ceil(PAGE_SIZE as u64);
    let tail_off = (new_size % PAGE_SIZE as u64) as usize;

    let frames: Vec<u64> = {
        let mut cache = PAGE_CACHE.lock();
        let lo = PageKey::new(dev_id, ino, first_drop);
        let hi = PageKey::new(dev_id, ino, u64::MAX);
        let keys: Vec<PageKey> = cache.pages.range(lo..=hi).map(|(&k, _)| k).collect();
        let mut released = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(phys) = cache.remove_entry(key) {
                released.push(phys);
            }
        }

        if tail_off != 0 {
            let boundary_key = PageKey::new(dev_id, ino, new_size / PAGE_SIZE as u64);
            if let Some(phys) = cache.pages.get(&boundary_key).map(|e| e.phys) {
                // SAFETY: `phys` is live while `PAGE_CACHE` is held, and
                // `tail_off + (PAGE_SIZE - tail_off) == PAGE_SIZE`.
                unsafe { zero_phys(phys, tail_off, PAGE_SIZE - tail_off) };
                cache.set_dirty(boundary_key);
            }
        }

        if let Some(ra) = cache.readahead.get_mut(&(dev_id, ino))
            && ra.ahead_end > first_drop
        {
            ra.ahead_end = first_drop;
        }
        released
    };

    for phys in frames {
        let _ = pmm::release(phys, 1);
    }
}

/// Scan `inactive_lru` for clean, unpinned, exclusively cache-owned pages.
fn reclaim_clean_inactive(target: usize, second_chance: bool) -> Vec<u64> {
    let mut cache = PAGE_CACHE.lock();
    let mut evicted = Vec::with_capacity(target.min(64));
    let candidates: Vec<(u64, PageKey)> =
        cache.inactive_lru.iter().map(|(&ts, &k)| (ts, k)).collect();

    for (old_ts, key) in candidates {
        if evicted.len() >= target {
            break;
        }
        let Some(entry) = cache.pages.get(&key) else {
            cache.inactive_lru.remove(&old_ts);
            continue;
        };
        if entry.active || entry.last_access != old_ts || entry.dirty || entry.pinned > 0 {
            continue;
        }
        // Do not evict frames still mapped by `MAP_SHARED` or held by `CachedPage`.
        if pmm::refcount(entry.phys).unwrap_or(2) > 1 {
            continue;
        }
        if second_chance && entry.referenced {
            // Second-chance promotion: clear referenced bit and move to tail.
            let new_clock = cache.next_clock();
            cache.inactive_lru.remove(&old_ts);
            if let Some(e) = cache.pages.get_mut(&key) {
                e.referenced = false;
                e.last_access = new_clock;
            }
            cache.inactive_lru.insert(new_clock, key);
            continue;
        }
        if let Some(phys) = cache.remove_entry(key) {
            cache.reclaimed_pages = cache.reclaimed_pages.saturating_add(1);
            evicted.push(phys);
        }
    }
    evicted
}

/// Flush and evict up to `target` dirty unpinned pages that have a registered
/// [`PageWriteback`] callback.
fn reclaim_dirty_pages(target: usize) -> Vec<u64> {
    let mut evicted = Vec::new();
    let mut buf = Box::new([0u8; PAGE_SIZE]);

    // Collect dirty candidates in LRU order (inactive first, then active).
    let candidates: Vec<PageKey> = {
        let cache = PAGE_CACHE.lock();
        cache
            .inactive_lru
            .values()
            .chain(cache.active_lru.values())
            .copied()
            .filter(|k| {
                cache.pages.get(k).is_some_and(|e| {
                    e.dirty
                        && e.pinned == 0
                        && pmm::refcount(e.phys).unwrap_or(2) == 1
                        && cache.writebacks.contains_key(&(k.dev_id, k.ino))
                })
            })
            .take(target.saturating_mul(2))
            .collect()
    };

    for key in candidates {
        if evicted.len() >= target {
            break;
        }
        let prep = {
            let mut cache = PAGE_CACHE.lock();
            let flusher = cache.writebacks.get(&(key.dev_id, key.ino)).cloned();
            let Some(flusher) = flusher else {
                continue;
            };
            let Some(entry) = cache.pages.get_mut(&key) else {
                continue;
            };
            if !entry.dirty || entry.pinned > 0 || pmm::refcount(entry.phys).unwrap_or(2) > 1 {
                continue;
            }
            if entry.writing.is_some() || entry.write_error.is_some() {
                continue;
            }
            let done = Arc::new(sched::Completion::new());
            entry.writing = Some(done.clone());
            (WriteRequest { key, done }, flusher)
        };
        let (request, flusher) = prep;
        if request.run(
            &mut buf,
            &mut |idx, data| flusher.write_page(idx, data),
            true,
        ) != Ok(true)
        {
            continue;
        }
        let mut cache = PAGE_CACHE.lock();
        if cache.pages.get(&key).is_some_and(|entry| {
            !entry.dirty && entry.pinned == 0 && pmm::refcount(entry.phys).unwrap_or(2) == 1
        }) && let Some(phys) = cache.remove_entry(key)
        {
            cache.reclaimed_pages = cache.reclaimed_pages.saturating_add(1);
            evicted.push(phys);
        }
    }

    evicted
}

/// Reclaim up to `target` 4 KiB physical page frames from the page cache using
/// a two-list second-chance active/inactive LRU scan.
///
/// Reclaim priority:
/// 1. Clean unreferenced inactive pages.
/// 2. Demote referenced active pages to inactive and reclaim clean pages.
/// 3. Write back and evict dirty pages with a registered [`PageWriteback`].
///
/// Returns the number of physical frames actually returned to [`crate::mm::pmm`].
pub fn reclaim_pages(target: usize) -> usize {
    if target == 0 {
        return 0;
    }

    let mut reclaimed = 0usize;

    // Pass 1: evict clean unreferenced inactive pages (giving referenced ones a second chance).
    let batch1 = reclaim_clean_inactive(target, true);
    reclaimed += batch1.len();
    for phys in batch1 {
        let _ = pmm::release(phys, 1);
    }
    if reclaimed >= target {
        return reclaimed;
    }

    // Pass 2: demote active pages to inactive (clearing referenced bits first),
    // then reclaim clean inactive pages.
    {
        let mut cache = PAGE_CACHE.lock();
        let active_len = cache.active_lru.len();
        if active_len > 0 {
            let need = (target - reclaimed).max(active_len / 2);
            let moved = cache.demote_active_batch(need, true);
            if moved < target - reclaimed {
                cache.demote_active_batch(target - reclaimed - moved, false);
            }
        }
    }

    let batch2 = reclaim_clean_inactive(target - reclaimed, false);
    reclaimed += batch2.len();
    for phys in batch2 {
        let _ = pmm::release(phys, 1);
    }
    if reclaimed >= target {
        return reclaimed;
    }

    // Pass 3: if active pages still remain, forcefully demote enough to satisfy target.
    {
        let mut cache = PAGE_CACHE.lock();
        let active_len = cache.active_lru.len();
        if active_len > 0 {
            cache.demote_active_batch(active_len, false);
        }
    }
    let batch3 = reclaim_clean_inactive(target - reclaimed, false);
    reclaimed += batch3.len();
    for phys in batch3 {
        let _ = pmm::release(phys, 1);
    }
    if reclaimed >= target {
        return reclaimed;
    }

    // Pass 4: flush and evict dirty pages that have a registered writeback handler.
    let batch4 = reclaim_dirty_pages(target - reclaimed);
    reclaimed += batch4.len();
    for phys in batch4 {
        let _ = pmm::release(phys, 1);
    }

    reclaimed
}

/// Compute a Linux-like OOM badness score (`0..=1000`) for `task` based on its
/// resident user address-space pages.
///
/// Must NOT be called while holding `task`'s `UserAddressSpace` lock.
pub fn oom_score(task: &TaskRef) -> u64 {
    let stats = task.stats();
    let init_pid = sched::init_pid();
    if !stats.user
        || stats.tgid == 0
        || stats.tgid == 1
        || (init_pid != 0 && stats.tgid == init_pid)
        || matches!(stats.state, TaskState::Zombie | TaskState::Dead)
    {
        return 0;
    }
    let total_pages = pmm::stats().frames.max(1) as u64;
    let rss_pages = task
        .address_space()
        .map(|space| space.lock().resident_pages() as u64)
        .unwrap_or(0);
    if rss_pages == 0 {
        return 1;
    }
    rss_pages
        .saturating_mul(1000)
        .checked_div(total_pages)
        .unwrap_or(1000)
        .clamp(1, 1000)
}

/// Invoke the kernel OOM killer to terminate the highest-scoring user process.
///
/// Never kills kernel threads, PID 1 / `init_pid`, or zombie/dead/already-dying
/// tasks. Sends `SIGKILL` to the chosen victim thread group, increments
/// `oom_kills`, logs a warning via `kwarn!`, and returns `Some(victim_tgid)`.
///
/// Must NOT be called while holding `PAGE_CACHE` or any task's `UserAddressSpace` lock.
pub fn oom_kill() -> Option<u64> {
    let init_pid = sched::init_pid();
    let total_pages = pmm::stats().frames.max(1) as u64;

    // Deduplicate by `tgid` because threads in a group share one address space.
    let mut candidates: BTreeMap<u64, (u64, u64, [u8; 16])> = BTreeMap::new();
    for task in sched::all_tasks() {
        let st = task.stats();
        if !st.user
            || st.tgid == 0
            || st.tgid == 1
            || (init_pid != 0 && st.tgid == init_pid)
            || matches!(st.state, TaskState::Zombie | TaskState::Dead)
        {
            continue;
        }
        // Skip processes that already have an unserviced SIGKILL pending.
        if task.thread_signals().lock().pending_mask() & SIGKILL_MASK != 0 {
            continue;
        }
        if candidates.contains_key(&st.tgid) {
            continue;
        }
        let rss_pages = task
            .address_space()
            .map(|space| space.lock().resident_pages() as u64)
            .unwrap_or(0);
        let score = if rss_pages == 0 {
            1
        } else {
            rss_pages
                .saturating_mul(1000)
                .checked_div(total_pages)
                .unwrap_or(1000)
                .clamp(1, 1000)
        };
        candidates.insert(st.tgid, (score, rss_pages, st.comm));
    }

    let (&victim_tgid, &(victim_score, victim_rss, victim_comm_raw)) = candidates
        .iter()
        .max_by_key(|&(&tgid, &(score, rss, _))| (score, rss, tgid))?;

    if !signal::send_to_process(victim_tgid, Signal::kernel(SIGKILL)) {
        return None;
    }

    OOM_KILLS.fetch_add(1, Ordering::Relaxed);

    let comm_len = victim_comm_raw
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(victim_comm_raw.len());
    let victim_comm = String::from_utf8_lossy(&victim_comm_raw[..comm_len]);
    crate::kwarn!(
        "oom: killed process {} ({}) rss={} kB oom_score={}",
        victim_tgid,
        victim_comm,
        victim_rss.saturating_mul(4),
        victim_score
    );
    Some(victim_tgid)
}

/// Reclaim up to `target` frames from the page cache, invoking [`oom_kill`] if
/// reclaim yields zero pages under severe memory pressure.
pub fn reclaim_or_oom(target: usize) -> usize {
    let reclaimed = reclaim_pages(target);
    if reclaimed == 0 && target > 0 {
        let _ = oom_kill();
    }
    reclaimed
}

/// Snapshot current page cache and reclaim statistics.
pub fn stats() -> PageCacheStats {
    let cache = PAGE_CACHE.lock();
    PageCacheStats {
        hits: cache.hits,
        misses: cache.misses,
        cached_pages: cache.pages.len() as u64,
        active_pages: cache.active_lru.len() as u64,
        inactive_pages: cache.inactive_lru.len() as u64,
        dirty_pages: cache.dirty_pages,
        reclaimed_pages: cache.reclaimed_pages,
        writebacks: cache.writeback_count,
        readahead_pages: cache.readahead_pages,
        oom_kills: OOM_KILLS.load(Ordering::Relaxed),
    }
}

/// Boot-time self-test exercising insert/lookup, `MAP_SHARED` refcounting,
/// sequential readahead, dirty writeback, truncation tail-zeroing, and LRU
/// reclaim with real PMM frame return verification.
pub fn self_test() {
    const TEST_DEV: u64 = 0x7061_6765_5445_5354;
    const INO_BASIC: u64 = 1;
    const INO_RA: u64 = 2;
    const INO_WRITE: u64 = 3;
    const INO_TRUNC: u64 = 4;
    const INO_RECLAIM: u64 = 5;

    let cached_before = stats().cached_pages;
    let dirty_before = stats().dirty_pages;

    // 1. Insert, lookup hit/miss, and `CachedPage` refcounting.
    let k0 = PageKey::new(TEST_DEV, INO_BASIC, 0);
    let st0 = stats();
    assert!(lookup(k0).is_none(), "page_cache: unexpected initial hit");
    assert_eq!(stats().misses, st0.misses + 1);

    let phys0 = get_or_load(k0, |frame| {
        for (i, b) in frame.iter_mut().enumerate() {
            *b = ((i * 3 + 0x11) & 0xFF) as u8;
        }
        Ok(PAGE_SIZE)
    })
    .expect("page_cache: get_or_load failed");
    assert_eq!(
        lookup(k0),
        Some(phys0),
        "page_cache: lookup miss after load"
    );

    {
        let retained = get_or_load_retained(k0, |_| panic!("loader called on hit"))
            .expect("page_cache: retained hit failed");
        assert_eq!(retained.phys(), phys0);
        assert_eq!(pmm::refcount(phys0), Ok(2));
        let mut probe = [0u8; 16];
        retained.copy_to(0, &mut probe);
        assert_eq!(probe[0], 0x11);
        assert_eq!(probe[1], 0x14);
    }
    assert_eq!(pmm::refcount(phys0), Ok(1));
    assert_eq!(invalidate_inode(TEST_DEV, INO_BASIC), 1);

    // 2. `read_at` with adaptive sequential readahead.
    let file_pages: u64 = 12;
    let file_size = file_pages * PAGE_SIZE as u64;
    let ra_before = stats().readahead_pages;
    let loader_calls = core::sync::atomic::AtomicUsize::new(0);
    let mut make_loader = |idx: u64, frame: &mut [u8; PAGE_SIZE]| -> Result<usize, VfsError> {
        loader_calls.fetch_add(1, Ordering::Relaxed);
        let tag = (idx as u8).wrapping_mul(17).wrapping_add(3);
        for (i, b) in frame.iter_mut().enumerate() {
            *b = tag ^ ((i & 0xFF) as u8);
        }
        Ok(PAGE_SIZE)
    };

    let mut page_buf = [0u8; PAGE_SIZE];
    for p in 0..6u64 {
        let got = read_at(
            TEST_DEV,
            INO_RA,
            file_size,
            p * PAGE_SIZE as u64,
            &mut page_buf,
            &mut make_loader,
        )
        .expect("page_cache: read_at failed");
        assert_eq!(got, PAGE_SIZE);
        let tag = (p as u8).wrapping_mul(17).wrapping_add(3);
        assert_eq!(page_buf[0], tag);
        assert_eq!(page_buf[4095], tag ^ 0xFF);
    }
    assert!(
        stats().readahead_pages > ra_before,
        "page_cache: sequential readahead did not prefetch pages"
    );

    // Page 6 was prefetched by readahead and must hit cache with 0 new loader calls.
    let calls_before_p6 = loader_calls.load(Ordering::Relaxed);
    let got_p6 = read_at(
        TEST_DEV,
        INO_RA,
        file_size,
        6 * PAGE_SIZE as u64,
        &mut page_buf,
        &mut make_loader,
    )
    .expect("page_cache: prefetched page read failed");
    assert_eq!(got_p6, PAGE_SIZE);
    assert_eq!(
        loader_calls.load(Ordering::Relaxed),
        calls_before_p6,
        "page_cache: prefetched page 6 missed cache"
    );
    let _ = invalidate_inode(TEST_DEV, INO_RA);

    // 3. `write_at` dirty tracking + `sync_inode` writeback + `PageWriteback` registry.
    let mut backing: BTreeMap<u64, Box<[u8; PAGE_SIZE]>> = BTreeMap::new();
    let payload = [0x5Au8; 6000];
    let wb_before = stats().writebacks;
    let written = write_at(
        TEST_DEV,
        INO_WRITE,
        1024,
        &payload,
        &mut |_idx, frame| {
            frame.fill(0x22);
            Ok(PAGE_SIZE)
        },
        &mut |idx, data| {
            backing.insert(idx, Box::new(*data));
            Ok(())
        },
    )
    .expect("page_cache: write_at failed");
    assert_eq!(written, payload.len());
    assert!(
        stats().dirty_pages >= dirty_before + 2,
        "page_cache: dirty page count did not rise after write_at"
    );

    let flushed = sync_inode(TEST_DEV, INO_WRITE, &mut |idx, data| {
        backing.insert(idx, Box::new(*data));
        Ok(())
    })
    .expect("page_cache: sync_inode failed");
    assert_eq!(flushed, 2);
    assert_eq!(stats().dirty_pages, dirty_before);
    assert!(stats().writebacks >= wb_before + 2);
    assert_eq!(backing[&0][0], 0x22);
    assert_eq!(backing[&0][1024], 0x5A);
    assert_eq!(backing[&1][0], 0x5A);
    assert_eq!(backing[&1][2927], 0x5A);
    assert_eq!(backing[&1][2928], 0x22);

    struct MemWriteback(SpinLock<Vec<u64>>);
    impl PageWriteback for MemWriteback {
        fn write_page(&self, index: u64, _data: &[u8; PAGE_SIZE]) -> Result<(), VfsError> {
            self.0.lock().push(index);
            Ok(())
        }
    }
    let hook = Arc::new(MemWriteback(SpinLock::new(Vec::new())));
    register_writeback(TEST_DEV, INO_WRITE, hook.clone());
    assert!(mark_dirty(PageKey::new(TEST_DEV, INO_WRITE, 0)));
    assert!(mark_dirty(PageKey::new(TEST_DEV, INO_WRITE, 1)));
    // Unaligned one-byte writeback at the very end of page zero.
    sync_file_range(TEST_DEV, INO_WRITE, 4095, 4095, 1).unwrap();
    assert!(hook.0.lock().is_empty());
    sync_file_range(TEST_DEV, INO_WRITE, 4095, 4095, 2).unwrap();
    sync_file_range(TEST_DEV, INO_WRITE, 0, 4095, 4).unwrap();
    assert_eq!(&*hook.0.lock(), &[0]);
    assert!(PAGE_CACHE.lock().pages[&PageKey::new(TEST_DEV, INO_WRITE, 1)].dirty);
    let synced_all = sync_all().expect("page_cache: sync_all failed");
    assert!(synced_all >= 1);
    assert_eq!(&*hook.0.lock(), &[0, 1]);
    struct FailingWrite;
    impl PageWriteback for FailingWrite {
        fn write_page(&self, _: u64, _: &[u8; PAGE_SIZE]) -> Result<(), VfsError> {
            Err(VfsError::NoSpace)
        }
    }
    register_writeback(TEST_DEV, INO_WRITE, Arc::new(FailingWrite));
    assert!(mark_dirty(PageKey::new(TEST_DEV, INO_WRITE, 1)));
    sync_file_range(TEST_DEV, INO_WRITE, 4096, u64::MAX, 2).unwrap();
    sync_file_range(TEST_DEV, INO_WRITE, 0, 4095, 4).unwrap();
    assert_eq!(
        sync_file_range(TEST_DEV, INO_WRITE, 4096, u64::MAX, 1),
        Err(VfsError::NoSpace)
    );
    register_writeback(TEST_DEV, INO_WRITE, hook.clone());
    sync_file_range(TEST_DEV, INO_WRITE, 4096, u64::MAX, 7).unwrap();
    assert_eq!(&*hook.0.lock(), &[0, 1, 1]);
    unregister_writeback(TEST_DEV, INO_WRITE);
    let _ = invalidate_inode(TEST_DEV, INO_WRITE);

    // 4. `truncate_inode` drops tail pages and zeros boundary page tail.
    for idx in 0..3u64 {
        get_or_load(PageKey::new(TEST_DEV, INO_TRUNC, idx), |frame| {
            frame.fill(0xCC);
            Ok(PAGE_SIZE)
        })
        .expect("page_cache: truncate setup load failed");
    }
    truncate_inode(TEST_DEV, INO_TRUNC, PAGE_SIZE as u64 + 100);
    assert!(lookup(PageKey::new(TEST_DEV, INO_TRUNC, 2)).is_none());
    let boundary = lookup_retained(PageKey::new(TEST_DEV, INO_TRUNC, 1))
        .expect("page_cache: boundary page missing after truncate");
    let mut check = [0u8; PAGE_SIZE];
    boundary.copy_to(0, &mut check);
    drop(boundary);
    assert!(check[..100].iter().all(|&b| b == 0xCC));
    assert!(check[100..].iter().all(|&b| b == 0x00));
    let _ = invalidate_inode(TEST_DEV, INO_TRUNC);

    // 5. `reclaim_pages` with real PMM frame return verification and refcount pin protection.
    // Warm up slab metadata (both BTreeMap nodes and reclaim temporary Vecs) once so
    // PMM frame accounting reflects page-cache frames only.
    for idx in 0..16u64 {
        let _ = get_or_load(PageKey::new(TEST_DEV, INO_RECLAIM, idx), |frame| {
            frame.fill(idx as u8);
            Ok(PAGE_SIZE)
        })
        .expect("page_cache: warmup load failed");
    }
    let _ = reclaim_pages(16);
    let _ = invalidate_inode(TEST_DEV, INO_RECLAIM);

    let free_before_reclaim = pmm::stats().free;
    for idx in 0..16u64 {
        let _ = get_or_load(PageKey::new(TEST_DEV, INO_RECLAIM, idx), |frame| {
            frame.fill(idx as u8);
            Ok(PAGE_SIZE)
        })
        .expect("page_cache: reclaim test load failed");
    }
    let free_after_insert = pmm::stats().free;
    assert!(
        free_after_insert + 16 <= free_before_reclaim,
        "page_cache: inserting 16 pages did not consume 16 PMM frames"
    );

    // Hold a `CachedPage` on page 0 so refcount == 2 protects it from eviction.
    let pinned_handle = lookup_retained(PageKey::new(TEST_DEV, INO_RECLAIM, 0))
        .expect("page_cache: page 0 missing before reclaim");
    let reclaimed_1 = reclaim_pages(15);
    assert_eq!(reclaimed_1, 15, "page_cache: expected 15 reclaimed frames");
    assert!(
        lookup(PageKey::new(TEST_DEV, INO_RECLAIM, 0)).is_some(),
        "page_cache: refcounted page 0 was evicted while held"
    );
    drop(pinned_handle);

    let reclaimed_2 = reclaim_pages(1);
    assert_eq!(reclaimed_2, 1, "page_cache: expected final reclaimed frame");

    let free_after_reclaim = pmm::stats().free;
    assert!(
        free_after_reclaim >= free_after_insert + reclaimed_1 + reclaimed_2,
        "page_cache: reclaim_pages did not return freed frames to PMM"
    );

    // Final cleanup so zero test frames remain in the cache.
    let _ = invalidate_inode(TEST_DEV, INO_RECLAIM);
    if cached_before == 0 {
        assert_eq!(
            pmm::stats().free,
            free_before_reclaim,
            "page_cache: PMM frame leak detected in self-test"
        );
    }
    assert!(stats().cached_pages <= cached_before);
    assert_eq!(stats().dirty_pages, dirty_before);

    crate::verbose::log(format_args!(
        "mm: unified page cache & reclaim self-test passed"
    ));
}

/*
 *
 *       src/mm/page_cache/reclaim.rs
 *       Freeing cached pages when memory runs short, and the OOM killer
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! A clock hand sweeps the shards. A page that was used since the last pass is
//! spared once, one that was used repeatedly twice: a single pass over a large
//! file cannot displace the pages in regular use. Pages that are mapped or held
//! by anyone else are skipped, and so are dirty ones; when clean pages do not
//! suffice, some are written out first.
//!
//! The page cache leaves some free frames to everyone else, like Linux's zone
//! watermarks. Below `low`, a worker frees pages up to `high`; below `min`, the
//! task that wants a page for the cache has to free some itself.

use super::{
    Arc, CACHED_PAGES, Mapping, NODE_PAGES, RECLAIMED_PAGES, SHARDS, TABLE, Vec, VfsError, release,
    worker, writeback,
};
use crate::{
    mm::pmm,
    sched::{self, TaskRef, TaskState},
    signal::{self, SIGKILL, SIGKILL_MASK, Signal},
};
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

static OOM_KILLS: AtomicU64 = AtomicU64::new(0);
// Serialize selection and let the previous victim exit before killing another.
// A weak reference must not keep the victim's memory alive.
static VICTIM: crate::sync::Mutex<Option<sched::TaskWeak>> = crate::sync::Mutex::new(None);
/// Shard that the clock hand visits next.
static HAND: AtomicUsize = AtomicUsize::new(0);
/// A `Work::Reclaim` is queued or running.
static RECLAIMING: AtomicBool = AtomicBool::new(false);

/// Nodes examined per lock hold.
const SCAN: usize = 32;
/// Frames freed at a time by a task that needs one.
const DIRECT: usize = 32;

struct Watermarks {
    min: usize,
    low: usize,
    high: usize,
}

/// Linux's `min_free_kbytes` is 4 * sqrt(lowmem_kbytes), and the other marks
/// lie a quarter and a half above it.
fn watermarks() -> Watermarks {
    let kilobytes = pmm::stats().frames * 4;
    let min = (4 * kilobytes.isqrt()).clamp(128, 256 * 1024) / 4;
    Watermarks {
        min,
        low: min + min / 4,
        high: min + min / 2,
    }
}

pub(super) fn oom_kills() -> u64 {
    OOM_KILLS.load(Ordering::Relaxed)
}

/// Frames that are free or hold cached pages.
pub(super) fn usable_frames() -> u64 {
    pmm::stats().free as u64 + CACHED_PAGES.load(Ordering::Relaxed)
}

/// Whether readahead should leave the remaining frames alone.
pub(super) fn is_low() -> bool {
    pmm::stats().free < watermarks().low
}

/// Leave the minimum watermark for kernel allocations, including reclaim,
/// signal delivery and exit. Never enter reclaim with the mm locked.
pub(crate) fn alloc_user_frame() -> Result<u64, VfsError> {
    if under_pressure() {
        return Err(VfsError::NoMemory);
    }
    pmm::alloc(1).ok_or(VfsError::NoMemory)
}

pub(crate) fn under_pressure() -> bool {
    pmm::stats().free <= watermarks().min
}

/// A frame for the cache. May sleep.
pub(super) fn alloc_frame() -> Result<u64, VfsError> {
    let marks = watermarks();
    let free = pmm::stats().free;
    if free < marks.low {
        if !RECLAIMING.swap(true, Ordering::AcqRel) {
            worker::submit(worker::Work::Reclaim);
        }
        if free < marks.min {
            crate::mm::slab::shrink();
            reclaim_pages(DIRECT);
        }
    }
    pmm::alloc(1).ok_or(VfsError::NoMemory)
}

pub(super) fn background() {
    let high = watermarks().high;
    crate::mm::slab::shrink();
    loop {
        let free = pmm::stats().free;
        if free >= high || reclaim_pages(high - free) == 0 {
            break;
        }
    }
    RECLAIMING.store(false, Ordering::Release);
}

/// Move the clock hand over a shard and free up to `target` pages.
fn scan_shard(shard: usize, target: usize) -> usize {
    let mut frames: Vec<u64> = Vec::with_capacity(target.min(256));
    let mut emptied: Vec<Arc<Mapping>> = Vec::new();
    let mut position = 0;
    while frames.len() < target {
        let mut nodes = TABLE[shard].nodes.write();
        if position >= nodes.slots() {
            break;
        }
        let mut removed = Vec::new();
        for slot in position..(position + SCAN).min(nodes.slots()) {
            let Some((&key, node)) = nodes.at_mut(slot) else {
                continue;
            };
            let clean = node.present & *node.uptodate.get_mut() & !writeback::unclean(node);
            let referenced = *node.referenced.get_mut() & clean;
            *node.referenced.get_mut() &= !clean;
            let idle = clean & !referenced;
            let active = *node.active.get_mut() & idle;
            *node.active.get_mut() &= !active;
            let mut victims = writeback::unshared(node, idle & !active);
            // Not more than asked for.
            while victims.count_ones() as usize > target - frames.len() {
                victims &= victims - 1;
            }
            node.take(victims, &mut frames);
            if node.present == 0 {
                removed.push(key);
            }
            if frames.len() >= target {
                break;
            }
        }
        for key in removed {
            if let Some(node) = nodes.remove(&key) {
                node.mapping.nodes.lock().remove(&key.node);
                emptied.push(node.mapping.clone());
            }
        }
        position += SCAN;
    }
    release(&frames);
    for mapping in emptied {
        mapping.retire();
    }
    RECLAIMED_PAGES.fetch_add(frames.len() as u64, Ordering::Relaxed);
    frames.len()
}

/// Three rounds are enough to reach pages that were used repeatedly.
fn scan(target: usize) -> usize {
    let mut freed = 0;
    for _ in 0..3 * SHARDS {
        if freed >= target {
            break;
        }
        let shard = HAND.fetch_add(1, Ordering::Relaxed) % SHARDS;
        freed += scan_shard(shard, target - freed);
    }
    freed
}

/// Free up to `target` cached pages; returns how many. Writes dirty pages out
/// if there is no other way, so callers must be able to sleep and must not hold
/// locks that file systems need.
pub fn reclaim_pages(target: usize) -> usize {
    let _stall = sched::pressure::reclaim();
    let freed = scan(target);
    if freed >= target {
        return freed;
    }
    let wanted = ((target - freed) as u64).max(NODE_PAGES);
    if writeback::write_some(wanted) == 0 {
        return freed;
    }
    freed + scan(target - freed)
}

/// Scale signed badness as in Linux fs/proc/base.c:proc_oom_score.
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
    badness(task, total_pages).map_or(0, |(points, _)| {
        ((1000 + points * 1000 / total_pages as i64) * 2 / 3) as u64
    })
}

// Keep page precision for victim selection, including negative scores. The
// address space currently accounts resident pages, not swap or page tables.
fn badness(task: &TaskRef, total_pages: u64) -> Option<(i64, u64)> {
    let (space, adjustment) = {
        let t = task.lock();
        let adjustment = t.oom.lock().adjustment;
        if adjustment == -1000 || t.vfork_done.is_some() {
            return None;
        }
        (t.address_space()?, adjustment)
    };
    let rss = space.lock().resident_pages() as u64;
    Some((
        rss as i64 + i64::from(adjustment) * (total_pages / 1000) as i64,
        rss,
    ))
}

/// Invoke the kernel OOM killer to terminate the highest-scoring user process.
///
/// Never kills kernel threads, PID 1 / `init_pid`, or zombie/dead/already-dying
/// tasks. Sends `SIGKILL` to the chosen victim thread group, increments
/// `oom_kills`, logs a warning via `kwarn!`, and returns `Some(victim_tgid)`.
///
/// Must NOT be called while holding any task's `UserAddressSpace` lock.
pub fn oom_kill() -> Option<u64> {
    let init_pid = sched::init_pid();
    let total_pages = pmm::stats().frames.max(1) as u64;

    let mut victim = VICTIM.try_lock()?;
    if !under_pressure()
        || victim
            .as_ref()
            .and_then(sched::TaskWeak::upgrade)
            .is_some_and(|t| t.address_space().is_some())
    {
        return None;
    }
    // A streaming maximum needs no allocation per thread group. Repeated
    // threads of one group compare equal and only one SIGKILL is sent.
    let tasks = sched::all_tasks();
    let mut best = None;
    for task in &tasks {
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
        let Some((score, rss_pages)) = badness(task, total_pages) else {
            continue;
        };
        let rank = (score, rss_pages, st.tgid);
        if best.is_none_or(|(old, _, _)| rank > old) {
            best = Some((rank, task, st.comm));
        }
    }
    let ((victim_score, victim_rss, victim_tgid), chosen, victim_comm_raw) = best?;
    let mm = chosen.address_space()?;
    if !under_pressure() || !signal::send_to_process(victim_tgid, Signal::kernel(SIGKILL)) {
        return None;
    }
    *victim = Some(chosen.downgrade());
    // Linux __oom_kill_process: independent CLONE_VM peers also pin the mm.
    for peer in &tasks {
        let st = peer.stats();
        if st.user
            && st.tgid != victim_tgid
            && st.tgid != init_pid
            && st.tgid > 1
            && peer.lock().vfork_done.is_none()
            && peer
                .address_space()
                .is_some_and(|space| Arc::ptr_eq(&space, &mm))
        {
            signal::send_to_thread(peer, Signal::kernel(SIGKILL));
        }
    }

    OOM_KILLS.fetch_add(1, Ordering::Relaxed);

    let comm_len = victim_comm_raw
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(victim_comm_raw.len());
    let victim_comm = String::from_utf8_lossy(&victim_comm_raw[..comm_len]);
    crate::kwarn!(
        "oom: killed process {} ({}) rss={} kB badness={}",
        victim_tgid,
        victim_comm,
        victim_rss.saturating_mul(4),
        victim_score
    );
    Some(victim_tgid)
}

/// Free up to `target` pages; if there are none, kill a process for its memory.
pub fn reclaim_or_oom(target: usize) -> usize {
    let freed = crate::mm::slab::shrink() + reclaim_pages(target);
    if freed == 0 && target > 0 {
        let _ = oom_kill();
    }
    freed
}

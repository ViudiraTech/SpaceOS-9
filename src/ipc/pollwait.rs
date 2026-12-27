/*
 *
 *       src/ipc/pollwait.rs
 *       Targeted readiness wakeups for poll, select, epoll and blocking I/O
 *
 *       2026/10/31 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! A blocked task names the objects whose readiness it depends on, and a state
//! change wakes only the tasks that named that object. Waking every poller on
//! every event costs a context switch per open client per X11 request, which is
//! what made the desktop slow down with each additional window.
//!
//! Waiters are filed under the exact address of each object, in hashed buckets
//! with their own locks. Announcing a change to an object nobody waits for, by
//! far the most common case, reads one counter and takes no lock (Linux
//! `wq_has_sleeper`). An inode that does not announce its changes leaves the
//! default `Inode::poll_sources`, which rechecks every millisecond for just the
//! tasks actually waiting on that inode.

use crate::{sched::WaitQueueHead, sync::SpinLock};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

const TICK_MICROS: u64 = 1000;
/// Upper bound on a sleep, so a state change with no announcement is late rather
/// than lost forever.
const SAFETY_MICROS: u64 = 100_000;
const BUCKET_BITS: u32 = 8;

/// What a waiter depends on: announced objects, a deadline, or periodic checks.
#[derive(Default)]
pub struct PollSources {
    objects: Vec<usize>,
    tick: bool,
    deadline: Option<u64>,
}

impl PollSources {
    pub const fn new() -> Self {
        Self {
            objects: Vec::new(),
            tick: false,
            deadline: None,
        }
    }

    /// Depend on an object whose changes are announced through `wake_object`.
    pub fn object<T: ?Sized>(&mut self, object: *const T) {
        self.objects.push(object as *const () as usize);
    }

    /// Depend on state that nothing announces; recheck every millisecond.
    pub fn tick(&mut self) {
        self.tick = true;
    }

    /// Wake no later than `micros` on the uptime clock.
    pub fn expire_at(&mut self, micros: u64) {
        self.deadline = Some(self.deadline.map_or(micros, |current| current.min(micros)));
    }

    fn clear(&mut self) {
        self.objects.clear();
        self.tick = false;
        self.deadline = None;
    }
}

struct Waiter {
    woken: AtomicBool,
    deadline: AtomicU64,
    queue: WaitQueueHead,
}

/// Registered waiters, each under the address of an object it depends on.
#[repr(align(64))]
struct Bucket {
    /// `entries.len()`, readable without the lock.
    count: AtomicU32,
    entries: SpinLock<Vec<(usize, Arc<Waiter>)>>,
}

impl Bucket {
    const fn new() -> Self {
        Self {
            count: AtomicU32::new(0),
            entries: SpinLock::new(Vec::new()),
        }
    }

    fn insert(&self, key: usize, waiter: &Arc<Waiter>) {
        let mut entries = self.entries.lock();
        entries.push((key, waiter.clone()));
        self.count.store(entries.len() as u32, Ordering::SeqCst);
    }

    fn remove(&self, key: usize, waiter: &Arc<Waiter>) {
        let mut entries = self.entries.lock();
        if let Some(index) = entries
            .iter()
            .position(|(entry, other)| *entry == key && Arc::ptr_eq(other, waiter))
        {
            entries.swap_remove(index);
            self.count.store(entries.len() as u32, Ordering::Release);
        }
    }

    /// Wake the waiters filed under `key`, or all of them.
    ///
    /// The lock is not held while waking, so it nests inside any other.
    fn wake(&self, key: Option<usize>) {
        const BATCH: usize = 8;
        // Pairs with the one in `PollWait::arm`: either the waiter sees the
        // change that was made before this call, or this sees the waiter.
        fence(Ordering::SeqCst);
        if self.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        loop {
            let mut batch = [const { None::<Arc<Waiter>> }; BATCH];
            let mut found = 0;
            {
                let entries = self.entries.lock();
                for (entry, waiter) in entries.iter() {
                    if key.is_none_or(|key| key == *entry)
                        && !waiter.woken.swap(true, Ordering::SeqCst)
                    {
                        batch[found] = Some(waiter.clone());
                        found += 1;
                        if found == BATCH {
                            break;
                        }
                    }
                }
            }
            for waiter in batch.into_iter().flatten() {
                waiter.queue.wake_all();
            }
            // Those woken are marked now, so another pass finds the rest.
            if found < BATCH {
                return;
            }
        }
    }
}

static BUCKETS: [Bucket; 1 << BUCKET_BITS] = [const { Bucket::new() }; 1 << BUCKET_BITS];
/// Every registered waiter once, for events that concern all of them.
static EVERYONE: Bucket = Bucket::new();
static KICK: AtomicBool = AtomicBool::new(false);
/// Objects to announce from the next timer tick.
static KICKED: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

fn bucket(key: usize) -> &'static Bucket {
    // Fibonacci hashing: allocation addresses differ mostly in their middle bits.
    let hash = (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - BUCKET_BITS);
    &BUCKETS[hash as usize]
}

/// One blocking operation. The fast path allocates and registers nothing:
///
/// ```text
/// let mut wait = PollWait::new();
/// loop {
///     wait.arm(&sources);     // no-op until the first sleep()
///     if ready { return; }
///     wait.sleep();           // the first call only registers, then rechecks
/// }
/// ```
///
/// A state change published after `arm` always ends the following `sleep`.
/// A `PollWait` kept for the next operation on the same objects also keeps its
/// registrations, which makes that operation cheaper.
pub struct PollWait {
    waiter: Option<Arc<Waiter>>,
    /// Objects the waiter is filed under.
    registered: Vec<usize>,
    /// Buffer for `arm_with`.
    sources: PollSources,
}

impl PollWait {
    pub const fn new() -> Self {
        Self {
            waiter: None,
            registered: Vec::new(),
            sources: PollSources::new(),
        }
    }

    /// Whether `arm` has any effect, so callers can skip gathering sources.
    pub fn registered(&self) -> bool {
        self.waiter.is_some()
    }

    pub fn arm(&mut self, sources: &PollSources) {
        let Some(waiter) = &self.waiter else {
            return;
        };
        let now = crate::time::uptime_micros();
        let mut deadline = now.saturating_add(SAFETY_MICROS);
        if sources.tick {
            deadline = deadline.min(now.saturating_add(TICK_MICROS));
        }
        if let Some(requested) = sources.deadline {
            deadline = deadline.min(requested);
        }
        // `sleep` parks with this deadline; no tick scan is involved.
        waiter.deadline.store(deadline, Ordering::Release);

        // Mostly nothing has changed since the last time, or one object was
        // added or removed: leave what is common at both ends alone.
        let (old, new) = (&self.registered[..], &sources.objects[..]);
        let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let tail = old[head..]
            .iter()
            .rev()
            .zip(new[head..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        if head + tail != old.len() || old.len() != new.len() {
            for &key in &new[head..new.len() - tail] {
                bucket(key).insert(key, waiter);
            }
            for &key in &old[head..old.len() - tail] {
                bucket(key).remove(key, waiter);
            }
            self.registered.clear();
            self.registered.extend_from_slice(&sources.objects);
        }
        // Reading the old value makes visible what its writer announced.
        waiter.woken.swap(false, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// `arm` with sources gathered into a buffer that is reused.
    pub fn arm_with(&mut self, gather: impl FnOnce(&mut PollSources)) {
        if self.registered() {
            let mut sources = core::mem::take(&mut self.sources);
            sources.clear();
            gather(&mut sources);
            self.arm(&sources);
            self.sources = sources;
        }
    }

    /// `arm` for the common case of waiting on one object.
    pub fn arm_object<T: ?Sized>(&mut self, object: *const T) {
        self.arm_with(|sources| sources.object(object));
    }

    /// Sleep until an armed source announces a change, the armed deadline
    /// passes, or a signal arrives (signal delivery unparks the task).
    pub fn sleep(&mut self) {
        match &self.waiter {
            Some(waiter) => {
                let deadline = waiter.deadline.load(Ordering::Acquire);
                let _ = waiter.queue.wait_event(
                    || waiter.woken.load(Ordering::Acquire),
                    true,
                    (deadline != u64::MAX).then_some(deadline),
                );
            }
            None => {
                let waiter = Arc::new(Waiter {
                    woken: AtomicBool::new(false),
                    deadline: AtomicU64::new(u64::MAX),
                    queue: WaitQueueHead::new(),
                });
                EVERYONE.insert(0, &waiter);
                self.waiter = Some(waiter);
            }
        }
    }
}

impl Drop for PollWait {
    fn drop(&mut self) {
        if let Some(waiter) = self.waiter.take() {
            for &key in &self.registered {
                bucket(key).remove(key, &waiter);
            }
            EVERYONE.remove(0, &waiter);
        }
    }
}

/// Announce that `object` may have changed readiness. Callable from IRQ context,
/// but not while holding a scheduler lock; use `kick_object` where that is unknown.
pub fn wake_object<T: ?Sized>(object: *const T) {
    let key = object as *const () as usize;
    bucket(key).wake(Some(key));
}

/// Wake every waiter, for rare events whose affected objects are not known here.
pub fn wake_pollers() {
    EVERYONE.wake(None);
}

/// Request `wake_object` from the next timer tick. Safe in any context, as
/// signal delivery and the kernel log need it.
pub fn kick_object<T: ?Sized>(object: *const T) {
    let key = object as *const () as usize;
    fence(Ordering::SeqCst);
    if bucket(key).count.load(Ordering::Relaxed) == 0 {
        return;
    }
    let noted = KICKED.iter().any(|slot| {
        match slot.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => true,
            Err(other) => other == key,
        }
    });
    if !noted {
        KICK.store(true, Ordering::Release);
    }
}

/// Serve wakeups deferred by `kick_object`; called from one CPU's scheduler
/// tick. Deadlines are handled by the scheduler's timed park.
pub fn timer_tick(_now: u64) {
    for slot in &KICKED {
        if slot.load(Ordering::Acquire) != 0 {
            let key = slot.swap(0, Ordering::AcqRel);
            bucket(key).wake(Some(key));
        }
    }
    if !(KICK.load(Ordering::Acquire) && KICK.swap(false, Ordering::AcqRel)) {
        return;
    }
    wake_pollers();
}

/// Back off for blocking paths whose state changes rarely and are not announced.
pub fn block_briefly() {
    crate::sched::sleep_micros(TICK_MICROS);
}

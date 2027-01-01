/*
 *
 *       src/ipc/futex.rs
 *       Linux futex hash-bucket implementation (wait/wake/requeue/wake-op)
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! 256 cache-line-aligned futex hash buckets modeled after Linux
//! `kernel/futex/{core,waitwake,requeue}.c`.
//!
//! Shared mappings use the physical word address. Private mappings use
//! `(mm_root_phys, virtual_address)` obtained lock-free from the current task.
//!
//! Each waiter is an intrusive node on the waiting thread's kernel stack, so
//! nothing is allocated under a bucket lock. `Waiter::bucket` plays the role
//! of Linux `futex_q::lock_ptr`: it names the bucket holding the node, changes
//! when the waiter is requeued, and becomes `UNQUEUED` as the very last access
//! a waker makes to the node.
//!
//! Ordering of the lockless "bucket is empty" test in `wake_key`:
//!
//! ```text
//! waiter                          waker
//! waiters += 1   (A, full mb)     *uaddr = new
//! lock(bucket)                    full mb        (B)
//! if *uaddr != val: bail out      if waiters == 0: return
//! ```
//!
//! The counter must rise before the futex word is read. Raising it only when
//! the node is queued lets a waker store the word and see zero waiters in
//! between, which loses the wakeup.

use super::futex_op;
use crate::{
    sched::{self, TaskRef, WakeQueue},
    sync::{Guard, SpinLock},
    user::{UserAddressSpace, uaccess},
    vfs::abi,
};
use core::{
    cell::UnsafeCell,
    marker::PhantomPinned,
    ptr::null,
    sync::atomic::{AtomicU32, Ordering, fence},
};

const FUTEX_WAIT: u32 = 0;
const FUTEX_WAKE: u32 = 1;
const FUTEX_REQUEUE: u32 = 3;
const FUTEX_CMP_REQUEUE: u32 = 4;
const FUTEX_WAKE_OP: u32 = 5;
const FUTEX_WAIT_BITSET: u32 = 9;
const FUTEX_WAKE_BITSET: u32 = 10;

const FUTEX_PRIVATE_FLAG: u32 = 128;
const FUTEX_CLOCK_REALTIME: u32 = 256;

const BUCKET_COUNT: usize = 256;
/// `Waiter::bucket` of a node on no bucket: not queued yet, or woken.
const UNQUEUED: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key {
    space: u64,
    address: u64,
}

impl Key {
    #[inline]
    fn bucket(self) -> usize {
        // SplitMix64-style mixing over space root and word address.
        let mut h = self.space.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ self.address;
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        (h as usize) & (BUCKET_COUNT - 1)
    }
}

/// Fields only accessed with the lock of the bucket holding the node.
struct Links {
    previous: *const Waiter,
    next: *const Waiter,
    key: Key,
}

/// Linux `struct futex_q`, living on the waiting thread's kernel stack.
struct Waiter {
    links: UnsafeCell<Links>,
    bucket: AtomicU32,
    bitset: u32,
    task: TaskRef,
    /// Chains hold raw pointers to the node: it must not move while queued.
    _pinned: PhantomPinned,
}

impl Waiter {
    fn new(task: TaskRef, key: Key, bitset: u32) -> Self {
        Self {
            links: UnsafeCell::new(Links {
                previous: null(),
                next: null(),
                key,
            }),
            bucket: AtomicU32::new(UNQUEUED),
            bitset,
            task,
            _pinned: PhantomPinned,
        }
    }

    /// Whether a waker took the node off its bucket.
    #[inline]
    fn woken(&self) -> bool {
        self.bucket.load(Ordering::Acquire) == UNQUEUED
    }

    /// Linux `futex_unqueue`: leave the bucket. False when a waker was first,
    /// in which case the wakeup belongs to this waiter and must be reported.
    fn unqueue(&self) -> bool {
        loop {
            let index = self.bucket.load(Ordering::Acquire);
            if index == UNQUEUED {
                return false;
            }
            let bucket = &BUCKETS[index as usize];
            let mut chain = bucket.chain.lock();
            // A requeue may have moved the node before the lock was taken.
            if self.bucket.load(Ordering::Relaxed) != index {
                continue;
            }
            // SAFETY: the node is on this chain and its lock is held.
            unsafe { chain.remove(self) };
            self.bucket.store(UNQUEUED, Ordering::Relaxed);
            drop(chain);
            bucket.waiters.fetch_sub(1, Ordering::Release);
            return true;
        }
    }
}

/// FIFO list of queued waiters.
struct Chain {
    head: *const Waiter,
    tail: *const Waiter,
}

// SAFETY: every queued node outlives its membership (its owner leaves `wait`
// only once unqueued) and is only reached under the bucket lock.
unsafe impl Send for Chain {}

impl Chain {
    /// # Safety
    /// The node is on no chain, stays pinned until removed, and the caller
    /// holds this chain's lock.
    unsafe fn push(&mut self, node: *const Waiter) {
        // SAFETY: exclusive link access follows from the bucket lock.
        unsafe {
            let links = (*node).links.get();
            (*links).previous = self.tail;
            (*links).next = null();
            if self.tail.is_null() {
                self.head = node;
            } else {
                (*(*self.tail).links.get()).next = node;
            }
        }
        self.tail = node;
    }

    /// # Safety
    /// The node is on this chain and the caller holds its lock.
    unsafe fn remove(&mut self, node: *const Waiter) {
        // SAFETY: neighbours are queued on the same chain, hence alive.
        unsafe {
            let (previous, next) = {
                let links = &*(*node).links.get();
                (links.previous, links.next)
            };
            if previous.is_null() {
                self.head = next;
            } else {
                (*(*previous).links.get()).next = next;
            }
            if next.is_null() {
                self.tail = previous;
            } else {
                (*(*next).links.get()).previous = previous;
            }
        }
    }

    /// Visit the waiters queued on `key`, oldest first, until `visit` returns
    /// false. `visit` may unlink the node it is given.
    fn for_each_match(
        &mut self,
        key: Key,
        mut visit: impl FnMut(&mut Self, *const Waiter) -> bool,
    ) {
        let mut cursor = self.head;
        while !cursor.is_null() {
            // SAFETY: queued nodes are alive while the bucket lock is held.
            let (next, matches) = unsafe {
                let links = &*(*cursor).links.get();
                (links.next, links.key == key)
            };
            if matches && !visit(self, cursor) {
                return;
            }
            cursor = next;
        }
    }

    /// Linux `futex_wake_mark` over at most `count` matching waiters.
    fn wake(&mut self, key: Key, bitset: u32, count: u32, queue: &mut WakeQueue) -> u32 {
        let mut woken = 0;
        if count == 0 {
            return 0;
        }
        self.for_each_match(key, |chain, node| {
            // SAFETY: the node is queued here until `bucket` is released, after
            // which its owner may return and pop it off the stack. Hold the
            // task separately and touch nothing of the node afterwards.
            unsafe {
                if (*node).bitset & bitset == 0 {
                    return true;
                }
                let task = (*node).task.clone();
                chain.remove(node);
                (*node).bucket.store(UNQUEUED, Ordering::Release);
                queue.add(task);
            }
            woken += 1;
            woken < count
        });
        woken
    }
}

#[repr(C, align(64))]
struct Bucket {
    /// Waiters queued here or about to look at their futex word.
    waiters: AtomicU32,
    chain: SpinLock<Chain>,
}

static BUCKETS: [Bucket; BUCKET_COUNT] = [const {
    Bucket {
        waiters: AtomicU32::new(0),
        chain: SpinLock::new(Chain {
            head: null(),
            tail: null(),
        }),
    }
}; BUCKET_COUNT];

/// Linux `double_lock_hb`: one or two bucket locks taken in index order.
///
/// Fields drop in declaration order: the inner lock must go first because the
/// outer guard restores the caller's interrupt state.
struct BucketPair {
    inner: Option<Guard<'static, Chain>>,
    outer: Guard<'static, Chain>,
    outer_index: usize,
}

impl BucketPair {
    fn lock(a: usize, b: usize) -> Self {
        let (low, high) = (a.min(b), a.max(b));
        let outer = BUCKETS[low].chain.lock();
        let inner = (low != high).then(|| BUCKETS[high].chain.lock());
        Self {
            inner,
            outer,
            outer_index: low,
        }
    }

    fn chain(&mut self, index: usize) -> &mut Chain {
        match &mut self.inner {
            Some(inner) if index != self.outer_index => inner,
            _ => &mut self.outer,
        }
    }
}

fn key_for(address: u64, private: bool) -> Result<Key, i64> {
    if address & 3 != 0 {
        return Err(-abi::EINVAL);
    }
    if private {
        if !UserAddressSpace::valid_range(address, 4) {
            return Err(-abi::EFAULT);
        }
        let root = sched::with_current(|task| task.mm_root_phys()).unwrap_or(0);
        if root != 0 {
            return Ok(Key {
                space: root,
                address,
            });
        }
    }
    // Resolve lazy MAP_SHARED pages outside the bucket spinlock.
    if !private {
        uaccess::check(address, 4, false).map_err(|e| e.to_errno())?;
    }
    let space = uaccess::current_space().map_err(|error| error.to_errno())?;
    let space = space.lock();
    let (space_id, address) = space.futex_key(address, private).ok_or(-abi::EFAULT)?;
    Ok(Key {
        space: space_id,
        address,
    })
}

fn parse_timeout(pointer: u64, absolute: bool) -> Result<Option<u64>, i64> {
    if pointer == 0 {
        return Ok(None);
    }
    let timestamp = uaccess::read_value::<[u64; 2]>(pointer).map_err(|e| e.to_errno())?;
    let [seconds, nanos] = timestamp;
    if seconds > i64::MAX as u64 || nanos >= 1_000_000_000 {
        return Err(-abi::EINVAL);
    }
    let micros = seconds
        .saturating_mul(1_000_000)
        .saturating_add(nanos.div_ceil(1_000));
    let now = crate::time::uptime_micros();
    Ok(Some(if absolute {
        micros
    } else {
        now.saturating_add(micros)
    }))
}

/// Linux `futex_wait_setup`: queue `waiter` if the futex word still holds
/// `expected`. The word is read under the bucket lock without faulting; an
/// absent page is faulted in with the lock dropped and the check repeated.
fn queue_if_unchanged(
    waiter: &Waiter,
    private: bool,
    address: u64,
    expected: u32,
) -> Result<(), i64> {
    loop {
        // SAFETY: the node is not queued, so this thread owns its links.
        let index = unsafe { (*waiter.links.get()).key }.bucket();
        let bucket = &BUCKETS[index];
        bucket.waiters.fetch_add(1, Ordering::SeqCst); // (A)
        let mut chain = bucket.chain.lock();
        let value = uaccess::read_u32_nofault(address);
        if value == Ok(expected) {
            waiter.bucket.store(index as u32, Ordering::Relaxed);
            // SAFETY: `wait` keeps the node pinned until it is unqueued.
            unsafe { chain.push(waiter) };
            return Ok(());
        }
        drop(chain);
        bucket.waiters.fetch_sub(1, Ordering::Release);
        if value.is_ok() {
            return Err(-abi::EAGAIN);
        }
        uaccess::read_value::<u32>(address).map_err(|error| error.to_errno())?;
        if !private {
            // The page behind a shared futex may have been replaced.
            let key = key_for(address, private)?;
            // SAFETY: as above, the node is still private to this thread.
            unsafe { (*waiter.links.get()).key = key };
        }
    }
}

fn wait(
    private: bool,
    address: u64,
    expected: u32,
    timeout: u64,
    bitset: u32,
    absolute: bool,
    realtime: bool,
) -> i64 {
    let deadline = match parse_timeout(timeout, absolute) {
        Ok(deadline) => deadline,
        Err(error) => return error,
    };
    if bitset == 0 {
        return -abi::EINVAL;
    }
    let key = match key_for(address, private) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Some(current) = sched::current() else {
        return -abi::ESRCH;
    };
    let waiter = Waiter::new(current.clone(), key, bitset);
    sched::prepare_wait(&current);
    if let Err(error) = queue_if_unchanged(&waiter, private, address, expected) {
        return error;
    }
    sleep_queued(core::slice::from_ref(&waiter), deadline, realtime)
}

// Like Linux futex_unqueue_multiple, always detach every node, including
// when a wake races setup failure, interruption or timeout.
fn finish_wait(waiters: &[Waiter], mut result: i64) -> i64 {
    for (index, waiter) in waiters.iter().enumerate() {
        if !waiter.unqueue() {
            result = index as i64;
        }
    }
    result
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaitVector {
    value: u64,
    address: u64,
    flags: u32,
    reserved: u32,
}

// SAFETY: repr(C), integer fields only, no padding.
unsafe impl uaccess::UserPod for WaitVector {}

pub fn waitv(pointer: u64, count: u32, flags: u32, timeout: u64, clock: u32) -> i64 {
    const FUTEX_32: u32 = 2;
    if flags != 0 || !(1..=128).contains(&count) || pointer == 0 || (timeout != 0 && clock > 1) {
        return -abi::EINVAL;
    }
    let deadline = match parse_timeout(timeout, true) {
        Ok(deadline) => deadline,
        Err(error) => return error,
    };
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let mut entries = alloc::vec::Vec::with_capacity(count as usize);
    for i in 0..count {
        let Some(address) = pointer.checked_add(i as u64 * size_of::<WaitVector>() as u64) else {
            return -abi::EFAULT;
        };
        let entry = match uaccess::read_value::<WaitVector>(address) {
            Ok(entry) => entry,
            Err(error) => return error.to_errno(),
        };
        if entry.flags & !FUTEX_PRIVATE_FLAG != FUTEX_32
            || entry.reserved != 0
            || entry.value > u32::MAX as u64
        {
            return -abi::EINVAL;
        }
        entries.push(entry);
    }
    let mut waiters = alloc::vec::Vec::with_capacity(entries.len());
    for entry in &entries {
        let key = match key_for(entry.address, entry.flags & FUTEX_PRIVATE_FLAG != 0) {
            Ok(key) => key,
            Err(error) => return error,
        };
        waiters.push(Waiter::new(task.clone(), key, !0));
    }
    // Freeze the allocation before publishing any intrusive list pointers.
    let waiters = waiters.into_boxed_slice();
    sched::prepare_wait(&task);
    for (i, entry) in entries.iter().enumerate() {
        let private = entry.flags & FUTEX_PRIVATE_FLAG != 0;
        if let Err(error) =
            queue_if_unchanged(&waiters[i], private, entry.address, entry.value as u32)
        {
            return finish_wait(&waiters[..i], error);
        }
    }
    sleep_queued(&waiters, deadline, clock == 0)
}

fn sleep_queued(waiters: &[Waiter], deadline: Option<u64>, realtime: bool) -> i64 {
    // From here every return is preceded by the node leaving its bucket.
    loop {
        if waiters.iter().any(Waiter::woken) {
            return finish_wait(waiters, -abi::EAGAIN);
        }
        let now = deadline.map(|_| {
            if realtime {
                crate::time::realtime_micros()
            } else {
                crate::time::uptime_micros()
            }
        });
        // A wake that races the timeout or signal still counts as success, so
        // the waker's wakeup is not lost.
        if deadline.zip(now).is_some_and(|(end, now)| now >= end) {
            return finish_wait(waiters, -abi::ETIMEDOUT);
        }
        if crate::signal::pending_for_current() {
            return finish_wait(waiters, -abi::EINTR);
        }
        // Re-read a settable clock at least once a second.
        let park_until = if realtime {
            deadline.zip(now).map(|(end, now)| {
                crate::time::uptime_micros().saturating_add((end - now).min(1_000_000))
            })
        } else {
            deadline
        };
        sched::park(park_until);
    }
}

/// Wake at most `count` waiters on `key` whose bitsets intersect `bitset`.
pub fn wake_key(key: Key, bitset: u32, count: u32) -> u32 {
    let bucket = &BUCKETS[key.bucket()];
    // (B): order the caller's store to the futex word before this load.
    fence(Ordering::SeqCst);
    if bucket.waiters.load(Ordering::Relaxed) == 0 {
        return 0;
    }
    let mut queue = WakeQueue::new();
    let woken = bucket.chain.lock().wake(key, bitset, count, &mut queue);
    bucket.waiters.fetch_sub(woken, Ordering::Release);
    queue.wake();
    woken
}

/// Called after CLONE_CHILD_CLEARTID publishes zero so `pthread_join` waiters
/// observe it.
pub fn wake_cleared(root_physical: u64, address: u64, count: u32) {
    let _ = wake_key(
        Key {
            space: root_physical,
            address,
        },
        !0,
        count,
    );
}

/// Linux tests the wake count after waking, so counts below one wake one.
fn wake_count(count: u32) -> u32 {
    (count as i32).max(1) as u32
}

fn wake(private: bool, address: u64, count: u32, bitset: u32) -> i64 {
    if bitset == 0 {
        return -abi::EINVAL;
    }
    match key_for(address, private) {
        Ok(key) => wake_key(key, bitset, wake_count(count)) as i64,
        Err(error) => error,
    }
}

fn requeue(
    private: bool,
    address: u64,
    count: u32,
    requeue_count: u32,
    target_address: u64,
    compare: Option<u32>,
) -> i64 {
    if (count as i32) < 0 || (requeue_count as i32) < 0 {
        return -abi::EINVAL;
    }
    loop {
        let (key, target) = match (key_for(address, private), key_for(target_address, private)) {
            (Ok(key), Ok(target)) => (key, target),
            (Err(error), _) | (_, Err(error)) => return error,
        };
        let (from, to) = (key.bucket(), target.bucket());
        let mut queue = WakeQueue::new();
        // As in `queue_if_unchanged`: announce waiters on the target bucket
        // before looking at the futex word.
        BUCKETS[to].waiters.fetch_add(1, Ordering::SeqCst);
        let mut buckets = BucketPair::lock(from, to);
        if let Some(expected) = compare {
            let value = uaccess::read_u32_nofault(address);
            if value != Ok(expected) {
                drop(buckets);
                BUCKETS[to].waiters.fetch_sub(1, Ordering::Release);
                if value.is_ok() {
                    return -abi::EAGAIN;
                }
                if let Err(error) = uaccess::read_value::<u32>(address) {
                    return error.to_errno();
                }
                continue;
            }
        }
        let woken = buckets.chain(from).wake(key, !0, count, &mut queue);
        let mut moved = 0;
        while moved < requeue_count {
            let mut found = null();
            buckets.chain(from).for_each_match(key, |chain, node| {
                if from == to {
                    if key != target {
                        // SAFETY: links of a queued node, bucket lock held.
                        unsafe { (*(*node).links.get()).key = target };
                    }
                    moved += 1;
                    return moved < requeue_count;
                }
                // SAFETY: the node is on this chain and its lock is held.
                unsafe { chain.remove(node) };
                found = node;
                false
            });
            if found.is_null() {
                break;
            }
            // SAFETY: both bucket locks are held and the node is on no chain.
            unsafe {
                (*(*found).links.get()).key = target;
                buckets.chain(to).push(found);
                BUCKETS[to].waiters.fetch_add(1, Ordering::Relaxed);
                (*found).bucket.store(to as u32, Ordering::Release);
            }
            moved += 1;
        }
        drop(buckets);
        let left = if from == to { woken } else { woken + moved };
        BUCKETS[from].waiters.fetch_sub(left, Ordering::Release);
        BUCKETS[to].waiters.fetch_sub(1, Ordering::Release);
        queue.wake();
        return (woken + moved) as i64;
    }
}

/// `FUTEX_WAKE_OP`: atomically update `*address2`, wake up to `count` waiters
/// on `address`, then, if the old value of `*address2` satisfies the encoded
/// comparison, wake up to `count2` waiters on `address2`.
fn wake_op(
    private: bool,
    address: u64,
    count: u32,
    address2: u64,
    count2: u32,
    encoded: u32,
) -> i64 {
    let Some(operation) = futex_op::decode(encoded) else {
        return -abi::ENOSYS;
    };
    loop {
        let (key, key2) = match (key_for(address, private), key_for(address2, private)) {
            (Ok(key), Ok(key2)) => (key, key2),
            (Err(error), _) | (_, Err(error)) => return error,
        };
        let (b1, b2) = (key.bucket(), key2.bucket());
        let mut queue = WakeQueue::new();
        let mut buckets = BucketPair::lock(b1, b2);
        let Ok(old) = uaccess::atomic_update_u32_nofault(address2, |old| operation.apply(old))
        else {
            drop(buckets);
            // Linux `fault_in_user_writeable`: also breaks copy-on-write.
            if let Err(error) = uaccess::check(address2, 4, true) {
                return error.to_errno();
            }
            continue;
        };
        let first = buckets
            .chain(b1)
            .wake(key, !0, wake_count(count), &mut queue);
        let second = if operation.compare(old) {
            buckets
                .chain(b2)
                .wake(key2, !0, wake_count(count2), &mut queue)
        } else {
            0
        };
        drop(buckets);
        BUCKETS[b1].waiters.fetch_sub(first, Ordering::Release);
        BUCKETS[b2].waiters.fetch_sub(second, Ordering::Release);
        queue.wake();
        return (first + second) as i64;
    }
}

pub fn futex(address: u64, op: u32, value: u32, timeout: u64, address2: u64, value3: u32) -> i64 {
    let command = op & 0x7f;
    let flags = op & !0x7f;
    if flags & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME) != 0 {
        return -abi::EINVAL;
    }
    if flags & FUTEX_CLOCK_REALTIME != 0 && !matches!(command, FUTEX_WAIT_BITSET) {
        return -abi::ENOSYS;
    }
    let realtime = flags & FUTEX_CLOCK_REALTIME != 0;
    let private = flags & FUTEX_PRIVATE_FLAG != 0;
    match command {
        FUTEX_WAIT => wait(private, address, value, timeout, !0, false, realtime),
        FUTEX_WAIT_BITSET => wait(private, address, value, timeout, value3, true, realtime),
        FUTEX_WAKE => wake(private, address, value, !0),
        FUTEX_WAKE_BITSET => wake(private, address, value, value3),
        FUTEX_REQUEUE => requeue(private, address, value, timeout as u32, address2, None),
        FUTEX_CMP_REQUEUE => requeue(
            private,
            address,
            value,
            timeout as u32,
            address2,
            Some(value3),
        ),
        FUTEX_WAKE_OP => wake_op(private, address, value, address2, timeout as u32, value3),
        _ => -abi::ENOSYS,
    }
}

/*
 *
 *       src/sync.rs
 *       Fair ticket spinlocks, raw spinlocks, writer-preferring RwLock,
 *       SeqLock and optimistic-spinning sleeping Mutex
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering, fence},
};

use crate::arch;

#[cfg(not(target_endian = "little"))]
compile_error!("packed ticket layout assumes little-endian targets");

/// One turn of waiting for a spin lock, perhaps with interrupts masked. The
/// holder may be waiting for this CPU to invalidate its TLB, so do that here.
#[inline]
fn spin_relax() {
    #[cfg(target_arch = "x86_64")]
    arch::serve_tlb_requests();
    core::hint::spin_loop();
}

#[inline]
fn ticket_try_lock(tickets: &AtomicU64) -> bool {
    let cur = tickets.load(Ordering::Relaxed);
    let head = cur as u32;
    let tail = (cur >> 32) as u32;
    if head != tail {
        return false;
    }
    tickets
        .compare_exchange(
            cur,
            u64::from(head) | (u64::from(tail.wrapping_add(1)) << 32),
            Ordering::Acquire,
            Ordering::Relaxed,
        )
        .is_ok()
}

#[inline]
fn ticket_lock(tickets: &AtomicU64) {
    let mine = (tickets.fetch_add(1u64 << 32, Ordering::Relaxed) >> 32) as u32;
    // Fast-path uncontended acquire without extra fence on x86 TSO.
    while (tickets.load(Ordering::Acquire) as u32) != mine {
        spin_relax();
    }
}

#[inline]
fn ticket_unlock(tickets: &AtomicU64) {
    // SAFETY: only the current lock holder updates the low 32-bit `head` word.
    // On little-endian targets it occupies the first 4 bytes of `tickets`.
    unsafe {
        let head = &*(tickets.as_ptr() as *const AtomicU32);
        let next = head.load(Ordering::Relaxed).wrapping_add(1);
        head.store(next, Ordering::Release);
    }
}

/// IRQ-safe FIFO-fair ticket spin lock. Never sleep or allocate while held.
///
/// Lock order: virtual memory -> physical memory. A physical-memory holder
/// must not acquire any virtual-memory or slab lock. Slab -> physical memory
/// is allowed. Logging has its own terminal lock and must never call an
/// allocator while holding it. PCI config locks may enter VMM -> PMM; no code
/// may acquire a PCI config lock while holding VMM, PMM, or the slab locks.
pub struct SpinLock<T> {
    /// Low 32 bits = `head` (serving ticket), high 32 bits = `tail` (next ticket).
    tickets: AtomicU64,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for SpinLock<T> {}

// Disabled unless sched_trace was requested. No scheduler, allocation,
// or lock calls are allowed from these probes, including during AP boot.
pub(crate) static TRACE_SPIN: AtomicBool = AtomicBool::new(false);
pub(crate) static LONGEST_SPIN_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static LONGEST_MASKED_LOCK_NS: AtomicU64 = AtomicU64::new(0);
#[cold]
fn trace_clock() -> u64 {
    crate::time::uptime_nanos()
}
#[inline]
fn spin_start() -> u64 {
    if TRACE_SPIN.load(Ordering::Relaxed) {
        trace_clock()
    } else {
        0
    }
}
#[inline]
fn spin_sample(start: u64, max: &AtomicU64) {
    if start != 0 {
        record_spin(start, max);
    }
}
#[cold]
fn record_spin(start: u64, max: &AtomicU64) {
    let delta = crate::time::uptime_nanos().saturating_sub(start);
    if delta > max.load(Ordering::Relaxed) {
        max.fetch_max(delta, Ordering::Relaxed);
    }
}

pub struct Guard<'a, T> {
    masked_start: u64,
    lock: &'a SpinLock<T>,
    flags: u64,
    // Restoring interrupt state on another CPU would corrupt that CPU's state.
    _not_send: PhantomData<*mut ()>,
}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            tickets: AtomicU64::new(0),
            value: UnsafeCell::new(value),
        }
    }

    /// Raw pointer to the value, for fields documented as immutable after
    /// construction. Dereferencing anything else needs the lock.
    pub const fn as_ptr(&self) -> *mut T {
        self.value.get()
    }

    #[inline]
    pub fn lock(&self) -> Guard<'_, T> {
        let flags = arch::irq_save();
        let masked_start = spin_start();
        ticket_lock(&self.tickets);
        spin_sample(masked_start, &LONGEST_SPIN_NS);
        Guard {
            masked_start,
            lock: self,
            flags,
            _not_send: PhantomData,
        }
    }

    /// # Safety
    /// The caller owns a guard transferred with Guard::handoff on this CPU.
    /// No access to the protected value may remain when this is called.
    #[inline]
    pub unsafe fn unlock_handoff(&self) {
        ticket_unlock(&self.tickets);
    }

    #[inline]
    pub fn try_lock(&self) -> Option<Guard<'_, T>> {
        let flags = arch::irq_save();
        if ticket_try_lock(&self.tickets) {
            Some(Guard {
                masked_start: spin_start(),
                lock: self,
                flags,
                _not_send: PhantomData,
            })
        } else {
            arch::irq_restore(flags);
            None
        }
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the guard is the sole owner while the lock is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard is the sole owner while the lock is held.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        ticket_unlock(&self.lock.tickets);
        spin_sample(self.masked_start, &LONGEST_MASKED_LOCK_NS);
        arch::irq_restore(self.flags);
    }
}

impl<T> Guard<'_, T> {
    /// # Safety
    /// IRQs must already be masked. The incoming stack must release this exact
    /// lock before enabling IRQs. No guard or protected borrow may be used again.
    #[inline]
    pub unsafe fn handoff(self) {
        core::mem::forget(self);
    }
}

/// Non-IRQ-saving FIFO-fair ticket spinlock for callers that already guarantee
/// interrupt safety (e.g. IRQ-masked sections or strictly non-IRQ locks).
#[allow(dead_code)]
pub struct RawSpinLock<T> {
    tickets: AtomicU64,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for RawSpinLock<T> {}

pub struct RawGuard<'a, T> {
    lock: &'a RawSpinLock<T>,
}

#[allow(dead_code)]
impl<T> RawSpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            tickets: AtomicU64::new(0),
            value: UnsafeCell::new(value),
        }
    }

    #[inline]
    pub fn lock(&self) -> RawGuard<'_, T> {
        ticket_lock(&self.tickets);
        RawGuard { lock: self }
    }

    #[inline]
    pub fn try_lock(&self) -> Option<RawGuard<'_, T>> {
        ticket_try_lock(&self.tickets).then_some(RawGuard { lock: self })
    }
}

impl<T> Deref for RawGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for RawGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for RawGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        ticket_unlock(&self.lock.tickets);
    }
}

/// Writer-preferring IRQ-safe read-write lock (`qrwlock`-style fairness).
///
/// Layout of `state`:
/// - bit 31: writer holds lock
/// - bits 0..30: active reader count
/// `waiting_writers` blocks new readers while a writer is queued, preventing
/// writer starvation under heavy read traffic.
#[allow(dead_code)]
pub struct RwLock<T> {
    state: AtomicU32,
    waiting_writers: AtomicU32,
    value: UnsafeCell<T>,
}

const RW_WRITER: u32 = 1 << 31;
const RW_READER_MASK: u32 = !RW_WRITER;

unsafe impl<T: Send + Sync> Sync for RwLock<T> {}
unsafe impl<T: Send> Send for RwLock<T> {}

pub struct RwReadGuard<'a, T> {
    lock: &'a RwLock<T>,
    flags: u64,
    _not_send: PhantomData<*mut ()>,
}

pub struct RwWriteGuard<'a, T> {
    lock: &'a RwLock<T>,
    flags: u64,
    _not_send: PhantomData<*mut ()>,
}

#[allow(dead_code)]
impl<T> RwLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            state: AtomicU32::new(0),
            waiting_writers: AtomicU32::new(0),
            value: UnsafeCell::new(value),
        }
    }

    #[inline]
    pub fn read(&self) -> RwReadGuard<'_, T> {
        let flags = arch::irq_save();
        loop {
            if self.waiting_writers.load(Ordering::Acquire) == 0 {
                let s = self.state.load(Ordering::Relaxed);
                if s & RW_WRITER == 0 && (s & RW_READER_MASK) < RW_READER_MASK {
                    if self
                        .state
                        .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        return RwReadGuard {
                            lock: self,
                            flags,
                            _not_send: PhantomData,
                        };
                    }
                    continue;
                }
            }
            spin_relax();
        }
    }

    #[inline]
    pub fn try_read(&self) -> Option<RwReadGuard<'_, T>> {
        let flags = arch::irq_save();
        if self.waiting_writers.load(Ordering::Acquire) == 0 {
            let s = self.state.load(Ordering::Relaxed);
            if s & RW_WRITER == 0
                && (s & RW_READER_MASK) < RW_READER_MASK
                && self
                    .state
                    .compare_exchange(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return Some(RwReadGuard {
                    lock: self,
                    flags,
                    _not_send: PhantomData,
                });
            }
        }
        arch::irq_restore(flags);
        None
    }

    #[inline]
    pub fn write(&self) -> RwWriteGuard<'_, T> {
        let flags = arch::irq_save();
        self.waiting_writers.fetch_add(1, Ordering::AcqRel);
        loop {
            if self
                .state
                .compare_exchange_weak(0, RW_WRITER, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                self.waiting_writers.fetch_sub(1, Ordering::Release);
                return RwWriteGuard {
                    lock: self,
                    flags,
                    _not_send: PhantomData,
                };
            }
            while self.state.load(Ordering::Relaxed) != 0 {
                spin_relax();
            }
        }
    }

    #[inline]
    pub fn try_write(&self) -> Option<RwWriteGuard<'_, T>> {
        let flags = arch::irq_save();
        if self
            .state
            .compare_exchange(0, RW_WRITER, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(RwWriteGuard {
                lock: self,
                flags,
                _not_send: PhantomData,
            })
        } else {
            arch::irq_restore(flags);
            None
        }
    }
}

impl<T> Deref for RwReadGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> Drop for RwReadGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.state.fetch_sub(1, Ordering::Release);
        arch::irq_restore(self.flags);
    }
}

impl<T> Deref for RwWriteGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for RwWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for RwWriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.state.store(0, Ordering::Release);
        arch::irq_restore(self.flags);
    }
}

/// Linux-style sequence lock for tiny `Copy` payloads read overwhelmingly more
/// often than written (lock-free, cache-line clean reads).
#[allow(dead_code)]
pub struct SeqLock<T: Copy> {
    seq: AtomicU32,
    write_lock: SpinLock<()>,
    value: UnsafeCell<T>,
}

unsafe impl<T: Copy + Send> Sync for SeqLock<T> {}
unsafe impl<T: Copy + Send> Send for SeqLock<T> {}

#[allow(dead_code)]
impl<T: Copy> SeqLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            seq: AtomicU32::new(0),
            write_lock: SpinLock::new(()),
            value: UnsafeCell::new(value),
        }
    }

    #[inline]
    pub fn read_begin(&self) -> u32 {
        loop {
            let s = self.seq.load(Ordering::Acquire);
            if s & 1 == 0 {
                return s;
            }
            core::hint::spin_loop();
        }
    }

    #[inline]
    pub fn read_retry(&self, start: u32) -> bool {
        fence(Ordering::Acquire);
        self.seq.load(Ordering::Relaxed) != start
    }

    #[inline]
    pub fn read(&self) -> T {
        loop {
            let s = self.read_begin();
            // SAFETY: torn reads are rejected by read_retry below.
            let val = unsafe { core::ptr::read_volatile(self.value.get()) };
            if !self.read_retry(s) {
                return val;
            }
        }
    }

    #[inline]
    pub fn write(&self, f: impl FnOnce(&mut T)) {
        let _guard = self.write_lock.lock();
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1) | 1, Ordering::Release);
        fence(Ordering::Release);
        // SAFETY: sole writer holds `write_lock`.
        unsafe { f(&mut *self.value.get()) };
        fence(Ordering::Release);
        self.seq.store(s.wrapping_add(2) & !1, Ordering::Release);
    }
}

/// Sleeping mutual exclusion with Linux-style optimistic spinning on the
/// lock owner CPU before parking on the wait queue.
///
/// Only task context may contend on it, and no `SpinLock` may be held across
/// `lock()`. An uncontended lock never touches the scheduler, so early-boot
/// single-CPU callers are safe.
pub struct Mutex<T> {
    locked: AtomicBool,
    /// Owning logical CPU index (`-1` when unlocked or unknown during early boot).
    owner_cpu: AtomicI32,
    waiters: spin_once::Lazy<crate::sched::WaitQueue>,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for Mutex<T> {}
unsafe impl<T: Send> Send for Mutex<T> {}

pub struct MutexGuard<'a, T> {
    lock: &'a Mutex<T>,
    _not_send: PhantomData<*mut ()>,
}

const MUTEX_OPT_SPIN_LIMIT: u32 = 256;

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            owner_cpu: AtomicI32::new(-1),
            waiters: spin_once::Lazy::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Raw pointer to the value, for fields documented as immutable after
    /// construction. Dereferencing anything else needs the lock.
    pub const fn as_ptr(&self) -> *mut T {
        self.value.get()
    }

    #[inline]
    fn current_cpu_i32() -> i32 {
        arch::current_cpu_index().map_or(-1, |cpu| cpu as i32)
    }

    #[inline]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.owner_cpu
                .store(Self::current_cpu_i32(), Ordering::Release);
            return MutexGuard {
                lock: self,
                _not_send: PhantomData,
            };
        }
        self.lock_slow()
    }

    /// Take the mutex only if it is free. Never sleeps, so it is usable with a
    /// spinlock held.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        self.owner_cpu
            .store(Self::current_cpu_i32(), Ordering::Release);
        Some(MutexGuard {
            lock: self,
            _not_send: PhantomData,
        })
    }

    #[cold]
    fn lock_slow(&self) -> MutexGuard<'_, T> {
        let me_cpu = Self::current_cpu_i32();
        loop {
            // Linux optimistic spinning: while the owner is actively executing
            // on another CPU (and this CPU is not asked to reschedule), spin
            // briefly to avoid the park/wake round-trip.
            if me_cpu >= 0 {
                let mut spins = 0u32;
                while spins < MUTEX_OPT_SPIN_LIMIT {
                    let owner = self.owner_cpu.load(Ordering::Acquire);
                    if owner < 0 {
                        if self
                            .locked
                            .compare_exchange_weak(
                                false,
                                true,
                                Ordering::Acquire,
                                Ordering::Relaxed,
                            )
                            .is_ok()
                        {
                            self.owner_cpu.store(me_cpu, Ordering::Release);
                            return MutexGuard {
                                lock: self,
                                _not_send: PhantomData,
                            };
                        }
                    } else if owner == me_cpu || crate::sched::need_resched() {
                        break;
                    }
                    core::hint::spin_loop();
                    spins += 1;
                }
            }

            if self
                .locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                self.owner_cpu.store(me_cpu, Ordering::Release);
                return MutexGuard {
                    lock: self,
                    _not_send: PhantomData,
                };
            }

            self.waiters
                .get(crate::sched::WaitQueue::new)
                .wait_until(|| !self.locked.load(Ordering::Acquire));
        }
    }
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the guard is the sole owner while the mutex is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard is the sole owner while the mutex is held.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.owner_cpu.store(-1, Ordering::Release);
        self.lock.locked.store(false, Ordering::Release);
        if let Some(queue) = self.lock.waiters.try_get() {
            queue.wake_one();
        }
    }
}

/// One-time initialization without a dependency on the allocator being ready
/// at construction, so `Mutex::new` stays `const`.
mod spin_once {
    use core::{
        cell::UnsafeCell,
        sync::atomic::{AtomicU8, Ordering},
    };

    pub struct Lazy<T> {
        state: AtomicU8,
        value: UnsafeCell<Option<T>>,
    }

    unsafe impl<T: Send + Sync> Sync for Lazy<T> {}
    unsafe impl<T: Send> Send for Lazy<T> {}

    impl<T> Lazy<T> {
        pub const fn new() -> Self {
            Self {
                state: AtomicU8::new(0),
                value: UnsafeCell::new(None),
            }
        }

        pub fn get(&self, init: impl FnOnce() -> T) -> &T {
            if self
                .state
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // SAFETY: the 0->1 transition grants exclusive initialization.
                unsafe { *self.value.get() = Some(init()) };
                self.state.store(2, Ordering::Release);
            }
            while self.state.load(Ordering::Acquire) != 2 {
                core::hint::spin_loop();
            }
            // SAFETY: state 2 publishes an initialized, never-mutated value.
            unsafe { (*self.value.get()).as_ref().unwrap() }
        }

        #[inline]
        pub fn try_get(&self) -> Option<&T> {
            if self.state.load(Ordering::Acquire) == 2 {
                // SAFETY: as in `get`.
                unsafe { (*self.value.get()).as_ref() }
            } else {
                None
            }
        }
    }
}

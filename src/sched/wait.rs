/*
 *
 *       src/sched/wait.rs
 *       Wait queues: condition waits with interruptible and timed variants
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux `wait_queue_head` / `wait_event` semantics on top of the scheduler's
//! `prepare_wait` / `park` / `wake_task` primitives.
//!
//! A waiter runs `prepare_wait`, publishes itself on the queue, then checks its
//! condition and parks. A waker publishes the condition first and then wakes
//! queued tasks. Every interleaving ends the wait: a wake before `park` leaves
//! a token that makes `park` return, and a wake after it unparks the task.
//!
//! Conditions run with no scheduler lock held, so they may take ordinary
//! locks (for example the object's own state lock). They must not sleep.
//! Signals reach interruptible waiters directly: signal delivery calls
//! `wake_task` on the target thread.

use super::{TaskRef, park, prepare_wait, task::TaskLock, wake_task, wake_task_sync};
use crate::sync::SpinLock;
use alloc::{collections::VecDeque, sync::Arc};
use core::{
    ptr::{null, null_mut},
    sync::atomic::{AtomicU32, Ordering, fence},
};

/// Why a wait returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitResult {
    /// The condition became true.
    Ready,
    /// A signal is pending for the current task (interruptible waits only).
    Interrupted,
    /// The deadline passed before the condition became true.
    TimedOut,
}

struct Waiter {
    tid: u64,
    task: TaskRef,
}

/// Linux `wait_queue_head`. Const-constructible so global events can use a
/// `static` queue; per-object queues usually use the shared `WaitQueue`.
pub struct WaitQueueHead {
    waiters_count: AtomicU32,
    waiters: SpinLock<VecDeque<Waiter>>,
}

/// A reference-counted `WaitQueueHead` that objects can clone out of their
/// own locks before sleeping on it.
#[derive(Clone)]
pub struct WaitQueue(Arc<WaitQueueHead>);

impl WaitQueue {
    pub fn new() -> Self {
        Self(Arc::new(WaitQueueHead::new()))
    }
}

impl core::ops::Deref for WaitQueue {
    type Target = WaitQueueHead;

    fn deref(&self) -> &WaitQueueHead {
        &self.0
    }
}

impl WaitQueueHead {
    pub const fn new() -> Self {
        Self {
            waiters_count: AtomicU32::new(0),
            waiters: SpinLock::new(VecDeque::new()),
        }
    }

    /// Uninterruptible wait until `ready` holds.
    pub fn wait_until(&self, ready: impl FnMut() -> bool) {
        let _ = self.wait_event(ready, false, None);
    }

    /// Wait until `ready` holds or a signal is pending.
    pub fn wait_interruptible(&self, ready: impl FnMut() -> bool) -> WaitResult {
        self.wait_event(ready, true, None)
    }

    /// General form: optional signal interruption and an absolute deadline on
    /// the uptime clock in microseconds.
    pub fn wait_event(
        &self,
        ready: impl FnMut() -> bool,
        interruptible: bool,
        deadline: Option<u64>,
    ) -> WaitResult {
        self.wait_inner(ready, interruptible, deadline, false)
    }
    pub fn wait_io(&self, ready: impl FnMut() -> bool, deadline: Option<u64>) -> WaitResult {
        self.wait_inner(ready, false, deadline, true)
    }
    fn wait_inner(
        &self,
        mut ready: impl FnMut() -> bool,
        interruptible: bool,
        deadline: Option<u64>,
        io: bool,
    ) -> WaitResult {
        let Some(me) = super::current() else {
            // Before the scheduler runs there is nothing to switch to.
            while !ready() {
                core::hint::spin_loop();
            }
            return WaitResult::Ready;
        };
        let tid = me.tid();
        loop {
            prepare_wait(&me);
            self.enqueue(tid, &me);
            if ready() {
                self.dequeue(tid);
                return WaitResult::Ready;
            }
            if interruptible && crate::signal::pending_for_current() {
                return self.abandon(tid, WaitResult::Interrupted);
            }
            if deadline.is_some_and(|deadline| crate::time::uptime_micros() >= deadline) {
                return self.abandon(tid, WaitResult::TimedOut);
            }
            if io {
                me.lock().io_wait = true;
            }
            park(deadline);
            if io {
                me.lock().io_wait = false;
            }
        }
    }

    /// Wake the longest waiter. Returns whether there was one.
    pub fn wake_one(&self) -> bool {
        self.wake_one_with(wake_task)
    }

    fn wake_one_with(&self, wake: fn(&TaskRef) -> bool) -> bool {
        fence(Ordering::SeqCst);
        if self.waiters_count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let waiter = {
            let mut waiters = self.waiters.lock();
            let popped = waiters.pop_front();
            if popped.is_some() {
                self.waiters_count
                    .store(waiters.len() as u32, Ordering::Release);
            }
            popped
        };
        match waiter {
            Some(waiter) => {
                wake(&waiter.task);
                true
            }
            None => false,
        }
    }

    /// Wake every current waiter. Tasks that re-queue during this call are
    /// not woken again by it.
    pub fn wake_all(&self) -> usize {
        self.wake_all_with(wake_task)
    }

    /// Linux `wake_up_interruptible_sync`: like `wake_all`, hinting that the
    /// caller is about to sleep so a waiter may take over its CPU. For data
    /// handed to a reader (pipes, sockets), not for general events.
    pub fn wake_all_sync(&self) -> usize {
        self.wake_all_with(wake_task_sync)
    }

    fn wake_all_with(&self, wake: fn(&TaskRef) -> bool) -> usize {
        fence(Ordering::SeqCst);
        if self.waiters_count.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let batch = {
            let mut waiters = self.waiters.lock();
            let taken = core::mem::take(&mut *waiters);
            self.waiters_count.store(0, Ordering::Release);
            taken
        };
        let count = batch.len();
        for waiter in batch {
            wake(&waiter.task);
        }
        count
    }

    pub fn len(&self) -> usize {
        self.waiters_count.load(Ordering::Acquire) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn enqueue(&self, tid: u64, task: &TaskRef) {
        let mut waiters = self.waiters.lock();
        if !waiters.iter().any(|waiter| waiter.tid == tid) {
            waiters.push_back(Waiter {
                tid,
                task: task.clone(),
            });
            self.waiters_count
                .store(waiters.len() as u32, Ordering::SeqCst);
        }
    }

    /// Remove `tid`; false when a waker already took it off the queue.
    fn dequeue(&self, tid: u64) -> bool {
        let mut waiters = self.waiters.lock();
        match waiters.iter().position(|waiter| waiter.tid == tid) {
            Some(index) => {
                waiters.remove(index);
                self.waiters_count
                    .store(waiters.len() as u32, Ordering::Release);
                true
            }
            None => false,
        }
    }

    /// Leave without consuming the condition. If `wake_one` already picked
    /// this task, pass that wakeup on so another waiter does not miss it.
    fn abandon(&self, tid: u64, result: WaitResult) -> WaitResult {
        if !self.dequeue(tid) {
            self.wake_one();
        }
        result
    }
}

/// Linux `wake_q`: tasks collected under a lock and woken after it is dropped.
///
/// The list is threaded through `Task::wake_q_next`, so queueing any number of
/// tasks neither allocates nor fails. A task already on some queue is skipped:
/// its owner has yet to wake it and will do so after this point.
pub struct WakeQueue {
    head: *const TaskLock,
    tail: *const TaskLock,
}

/// Non-null end marker, so `wake_q_next == null` means "on no queue".
const WAKE_Q_TAIL: *mut TaskLock = core::ptr::without_provenance_mut(1);

impl WakeQueue {
    pub const fn new() -> Self {
        Self {
            head: null(),
            tail: null(),
        }
    }

    /// Queue `task`. Its wakeup condition must already be visible.
    pub fn add(&mut self, task: TaskRef) {
        // Pairs with the clearing store in `wake`: when the exchange fails,
        // the other queue's wakeup observes the caller's condition.
        fence(Ordering::SeqCst);
        if task
            .wake_q_next()
            .compare_exchange(
                null_mut(),
                WAKE_Q_TAIL,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }
        let raw = task.into_raw();
        if self.tail.is_null() {
            self.head = raw;
        } else {
            // SAFETY: the queue owns a reference to every task it links.
            unsafe {
                TaskRef::with_raw(self.tail, |tail| {
                    tail.wake_q_next().store(raw.cast_mut(), Ordering::Relaxed);
                })
            };
        }
        self.tail = raw;
    }

    /// Wake every queued task. Call without holding any spinlock.
    pub fn wake(&mut self) {
        let mut raw = core::mem::replace(&mut self.head, null());
        self.tail = null();
        while !raw.is_null() {
            // SAFETY: `add` transferred this reference to the queue.
            let task = unsafe { TaskRef::from_raw(raw) };
            let next = task.wake_q_next().swap(null_mut(), Ordering::SeqCst);
            wake_task(&task);
            raw = if next == WAKE_Q_TAIL {
                null()
            } else {
                next.cast_const()
            };
        }
    }
}

impl Drop for WakeQueue {
    fn drop(&mut self) {
        self.wake();
    }
}

/// Linux `struct completion`: a one-shot event that any number of tasks can
/// wait for. Used for vfork, where the parent sleeps until the child stops
/// borrowing its address space.
pub struct Completion {
    done: core::sync::atomic::AtomicBool,
    queue: WaitQueue,
}

impl Completion {
    pub fn new() -> Self {
        Self {
            done: core::sync::atomic::AtomicBool::new(false),
            queue: WaitQueue::new(),
        }
    }

    pub fn complete(&self) {
        self.done.store(true, core::sync::atomic::Ordering::Release);
        self.queue.wake_all();
    }

    pub fn is_done(&self) -> bool {
        self.done.load(core::sync::atomic::Ordering::Acquire)
    }

    pub fn wait(&self) {
        self.queue.wait_until(|| self.is_done());
    }
}

impl Default for Completion {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for WaitQueueHead {
    fn default() -> Self {
        Self::new()
    }
}

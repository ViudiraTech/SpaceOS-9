/*
 *
 *       src/mm/page_cache/worker.rs
 *       Kernel threads for I/O that nobody waits for
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Threads are started as work piles up, up to one per CPU, and then stay.
//! Until the boot CPU schedules, and if no thread can be started, the submitter
//! does the work itself: the boot code cannot wait for a thread.

use super::{readahead::Load, reclaim, writeback, writeback::WriteOut};
use crate::{
    sched::{self, WaitQueueHead},
    sync::SpinLock,
};
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicUsize, Ordering};

const MAX_THREADS: usize = 8;

pub(super) enum Work {
    Load(Load),
    Write(WriteOut),
    /// Bring the number of dirty pages down.
    Clean,
    /// Bring the number of free frames up.
    Reclaim,
}

impl Work {
    fn run(self) {
        match self {
            Self::Load(load) => {
                let _ = load.run();
            }
            Self::Write(write) => {
                write.run();
            }
            Self::Clean => writeback::clean(),
            Self::Reclaim => reclaim::background(),
        }
    }
}

static QUEUE: SpinLock<VecDeque<Work>> = SpinLock::new(VecDeque::new());
static WAIT: WaitQueueHead = WaitQueueHead::new();
static THREADS: AtomicUsize = AtomicUsize::new(0);
static IDLE: AtomicUsize = AtomicUsize::new(0);

pub(super) fn submit(work: Work) {
    if !sched::is_active() {
        work.run();
        return;
    }
    let waiting = {
        let mut queue = QUEUE.lock();
        queue.push_back(work);
        queue.len()
    };
    if waiting > IDLE.load(Ordering::SeqCst)
        && !start_thread()
        && THREADS.load(Ordering::SeqCst) == 0
    {
        while let Some(work) = next() {
            work.run();
        }
        return;
    }
    WAIT.wake_one();
}

fn next() -> Option<Work> {
    QUEUE.lock().pop_front()
}

fn start_thread() -> bool {
    let limit = crate::boot::cpu_count().clamp(1, MAX_THREADS);
    let counted = THREADS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |threads| {
        (threads < limit).then_some(threads + 1)
    });
    if counted.is_err() {
        return false;
    }
    if sched::spawn(serve, 0).is_err() {
        THREADS.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    true
}

fn serve() {
    loop {
        while let Some(work) = next() {
            work.run();
        }
        IDLE.fetch_add(1, Ordering::SeqCst);
        WAIT.wait_until(|| !QUEUE.lock().is_empty());
        IDLE.fetch_sub(1, Ordering::SeqCst);
    }
}

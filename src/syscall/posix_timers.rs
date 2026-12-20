/*
 *
 *       src/syscall/posix_timers.rs
 *       POSIX per-process interval timers (kernel/time/posix-timers.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{
    sched,
    signal::{self, Signal},
    sync::SpinLock,
    time,
    user::uaccess,
    vfs::abi,
};

const CLOCK_REALTIME: u32 = 0;
const CLOCK_MONOTONIC: u32 = 1;
const CLOCK_PROCESS_CPUTIME_ID: u32 = 2;
const CLOCK_THREAD_CPUTIME_ID: u32 = 3;
const CLOCK_MONOTONIC_RAW: u32 = 4;
const CLOCK_REALTIME_COARSE: u32 = 5;
const CLOCK_MONOTONIC_COARSE: u32 = 6;
const CLOCK_BOOTTIME: u32 = 7;
const CLOCK_REALTIME_ALARM: u32 = 8;
const CLOCK_BOOTTIME_ALARM: u32 = 9;
const CLOCK_TAI: u32 = 11;

const SIGEV_SIGNAL: i32 = 0;
const SIGEV_NONE: i32 = 1;
const SIGEV_THREAD_ID: i32 = 4;

const TIMER_ABSTIME: u32 = 1;
const NSEC_PER_SEC: u64 = 1_000_000_000;

#[derive(Clone, Copy)]
enum Notify {
    None,
    Signal { signo: u32, value: u64 },
    Thread { tid: u64, signo: u32, value: u64 },
}

#[derive(Clone)]
struct PosixTimer {
    clock: u32,
    thread_ltid: u64,
    notify: Notify,
    interval_ns: u64,
    /// Expiry timestamp in `clock`'s nanosecond domain; `0` means disarmed.
    expiry_ns: u64,
    overrun: i32,
}

static TIMERS: SpinLock<BTreeMap<(u64, i32), PosixTimer>> = SpinLock::new(BTreeMap::new());
static NEXT_TIMER_ID: SpinLock<BTreeMap<u64, i32>> = SpinLock::new(BTreeMap::new());
static FREE_TIMER_IDS: SpinLock<BTreeMap<u64, BTreeSet<i32>>> = SpinLock::new(BTreeMap::new());
static THREAD_STARTED: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static WAIT: sched::WaitQueueHead = sched::WaitQueueHead::new();

pub fn wake() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    WAIT.wake_all();
}

fn supported_clock(clock: i32) -> Result<u32, i64> {
    if clock < 0 {
        return Err(-abi::EINVAL);
    }
    match clock as u32 {
        CLOCK_REALTIME
        | CLOCK_MONOTONIC
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID
        | CLOCK_BOOTTIME
        | CLOCK_TAI => Ok(clock as u32),
        CLOCK_REALTIME_ALARM | CLOCK_BOOTTIME_ALARM => {
            if !sched::cap::current_capable(sched::cap::CAP_WAKE_ALARM) {
                return Err(-abi::EPERM);
            }
            Ok(clock as u32)
        }
        CLOCK_MONOTONIC_RAW | CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE => {
            Err(-abi::EOPNOTSUPP)
        }
        _ => Err(-abi::EINVAL),
    }
}

pub(crate) fn process_cputime_ns(tgid: u64) -> u64 {
    sched::tasks_in_group(tgid)
        .into_iter()
        .fold(0u64, |acc, task| {
            acc.saturating_add(task.stats().runtime_ns)
        })
}

fn timer_clock_now_ns(tgid: u64, thread_ltid: u64, clock: u32) -> u64 {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_ALARM => time::realtime_nanos(),
        CLOCK_TAI => time::tai_nanos(),
        CLOCK_PROCESS_CPUTIME_ID => process_cputime_ns(tgid),
        CLOCK_THREAD_CPUTIME_ID => {
            sched::find_by_ltid(thread_ltid).map_or(0, |t| t.stats().runtime_ns)
        }
        _ => time::uptime_nanos(),
    }
}

fn expiry_to_uptime_us(tgid: u64, thread_ltid: u64, clock: u32, expiry_ns: u64) -> u64 {
    let now_up_ns = time::uptime_nanos();
    let now_clk_ns = timer_clock_now_ns(tgid, thread_ltid, clock);
    if expiry_ns <= now_clk_ns {
        return now_up_ns / 1000;
    }
    let mut delta_ns = expiry_ns - now_clk_ns;
    // CPU-time clocks advance at variable rates (0 when idle, >1x with multiple threads).
    if matches!(clock, CLOCK_PROCESS_CPUTIME_ID | CLOCK_THREAD_CPUTIME_ID) {
        delta_ns = delta_ns.min(10_000_000);
    }
    now_up_ns.saturating_add(delta_ns).div_ceil(1000)
}

fn alloc_timer_id(tgid: u64) -> Result<i32, i64> {
    if let Some(reused) = FREE_TIMER_IDS
        .lock()
        .get_mut(&tgid)
        .and_then(BTreeSet::pop_first)
    {
        return Ok(reused);
    }
    let mut next_map = NEXT_TIMER_ID.lock();
    let entry = next_map.entry(tgid).or_insert(0);
    let timers = TIMERS.lock();
    let start = *entry;
    let mut candidate = start;
    loop {
        let next = if candidate == i32::MAX - 1 {
            0
        } else {
            candidate + 1
        };
        if !timers.contains_key(&(tgid, candidate)) {
            *entry = next;
            return Ok(candidate);
        }
        candidate = next;
        if candidate == start {
            return Err(-abi::EAGAIN);
        }
    }
}

fn free_timer_id(tgid: u64, id: i32) {
    FREE_TIMER_IDS.lock().entry(tgid).or_default().insert(id);
}

fn start_thread() {
    if THREAD_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = sched::spawn(
        || loop {
            let seen = GENERATION.load(Ordering::Acquire);
            let now_up_us = time::uptime_micros();
            let mut fired: Vec<(u64, i32, Notify, i32)> = Vec::new();
            let mut earliest: Option<u64> = None;
            {
                let mut timers = TIMERS.lock();
                for (&(tgid, id), timer) in timers.iter_mut() {
                    if timer.expiry_ns == 0 {
                        continue;
                    }
                    let now_ns = timer_clock_now_ns(tgid, timer.thread_ltid, timer.clock);
                    if timer.expiry_ns <= now_ns {
                        let overrun = if timer.interval_ns == 0 {
                            timer.expiry_ns = 0;
                            0
                        } else {
                            let missed = (now_ns - timer.expiry_ns) / timer.interval_ns;
                            timer.expiry_ns = timer.expiry_ns.saturating_add(
                                missed.saturating_add(1).saturating_mul(timer.interval_ns),
                            );
                            missed.min(i32::MAX as u64) as i32
                        };
                        timer.overrun = overrun;
                        fired.push((tgid, id, timer.notify, overrun));
                    }
                    if timer.expiry_ns != 0 {
                        let due_us = expiry_to_uptime_us(
                            tgid,
                            timer.thread_ltid,
                            timer.clock,
                            timer.expiry_ns,
                        );
                        earliest = Some(earliest.map_or(due_us, |cur| cur.min(due_us)));
                    }
                }
            }
            for (tgid, id, notify, overrun) in fired {
                match notify {
                    Notify::None => {}
                    Notify::Signal { signo, value } => {
                        let sig = Signal::timer(signo, id, overrun, value);
                        let _ = signal::send_to_process(tgid, sig);
                    }
                    Notify::Thread { tid, signo, value } => {
                        if let Some(target) = sched::find_by_ltid(tid)
                            && target.stats().tgid == tgid
                        {
                            let sig = Signal::timer(signo, id, overrun, value);
                            signal::send_to_thread(&target, sig);
                        } else {
                            TIMERS.lock().remove(&(tgid, id));
                        }
                    }
                }
            }
            if earliest.is_none_or(|due| due > now_up_us) {
                WAIT.wait_event(
                    || GENERATION.load(Ordering::Acquire) != seen,
                    false,
                    earliest,
                );
            }
        },
        0,
    );
}

fn read_itimerspec(ptr: u64) -> Result<(u64, u64), i64> {
    let raw: [u64; 4] = uaccess::read_value(ptr).map_err(|e| e.to_errno())?;
    let int_sec = raw[0] as i64;
    let int_nsec = raw[1];
    let val_sec = raw[2] as i64;
    let val_nsec = raw[3];
    if int_sec < 0 || int_nsec >= NSEC_PER_SEC || val_sec < 0 || val_nsec >= NSEC_PER_SEC {
        return Err(-abi::EINVAL);
    }
    let interval_ns = (int_sec as u64)
        .saturating_mul(NSEC_PER_SEC)
        .saturating_add(int_nsec);
    let value_ns = (val_sec as u64)
        .saturating_mul(NSEC_PER_SEC)
        .saturating_add(val_nsec);
    Ok((interval_ns, value_ns))
}

fn write_itimerspec(ptr: u64, tgid: u64, timer: &PosixTimer) -> Result<(), i64> {
    let remain = if timer.expiry_ns == 0 {
        0
    } else {
        timer
            .expiry_ns
            .saturating_sub(timer_clock_now_ns(tgid, timer.thread_ltid, timer.clock))
    };
    let raw = [
        timer.interval_ns / NSEC_PER_SEC,
        timer.interval_ns % NSEC_PER_SEC,
        remain / NSEC_PER_SEC,
        remain % NSEC_PER_SEC,
    ];
    uaccess::write_value(ptr, &raw).map_err(|e| e.to_errno())
}

pub fn cleanup_process(tgid: u64) {
    let had_any = {
        let mut timers = TIMERS.lock();
        let before = timers.len();
        timers.retain(|&(owner, _), _| owner != tgid);
        timers.len() != before
    };
    NEXT_TIMER_ID.lock().remove(&tgid);
    FREE_TIMER_IDS.lock().remove(&tgid);
    if had_any {
        wake();
    }
}

pub fn timer_create(clock_id: i32, sevp: u64, timer_id_ptr: u64) -> i64 {
    let clock = match supported_clock(clock_id) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let stats = task.stats();
    let tgid = stats.tgid;
    let thread_ltid = stats.ltid;
    let (sevp_value, sevp_signo, sevp_method, sevp_tid) = if sevp == 0 {
        (0u64, signal::SIGALRM as i32, SIGEV_SIGNAL, 0i32)
    } else {
        let value: u64 = match uaccess::read_value(sevp) {
            Ok(v) => v,
            Err(e) => return e.to_errno(),
        };
        let signo: i32 = match uaccess::read_value(sevp + 8) {
            Ok(v) => v,
            Err(e) => return e.to_errno(),
        };
        let method: i32 = match uaccess::read_value(sevp + 12) {
            Ok(v) => v,
            Err(e) => return e.to_errno(),
        };
        let tid: i32 = if method == SIGEV_THREAD_ID {
            match uaccess::read_value(sevp + 16) {
                Ok(v) => v,
                Err(e) => return e.to_errno(),
            }
        } else {
            0
        };
        (value, signo, method, tid)
    };
    let notify = match sevp_method {
        SIGEV_NONE => Notify::None,
        SIGEV_SIGNAL => {
            if !(1..=64).contains(&sevp_signo) {
                return -abi::EINVAL;
            }
            Notify::Signal {
                signo: sevp_signo as u32,
                value: sevp_value,
            }
        }
        SIGEV_THREAD_ID => {
            if !(1..=64).contains(&sevp_signo) || sevp_tid <= 0 {
                return -abi::EINVAL;
            }
            let Some(target) = sched::find_by_ltid(sevp_tid as u64) else {
                return -abi::EINVAL;
            };
            if target.stats().tgid != tgid {
                return -abi::EINVAL;
            }
            Notify::Thread {
                tid: sevp_tid as u64,
                signo: sevp_signo as u32,
                value: sevp_value,
            }
        }
        _ => return -abi::EINVAL,
    };
    let id = match alloc_timer_id(tgid) {
        Ok(id) => id,
        Err(e) => return e,
    };
    let notify = if sevp == 0 {
        Notify::Signal {
            signo: signal::SIGALRM,
            value: id as u64,
        }
    } else {
        notify
    };
    if let Err(e) = uaccess::write_value(timer_id_ptr, &id) {
        free_timer_id(tgid, id);
        return e.to_errno();
    }
    TIMERS.lock().insert(
        (tgid, id),
        PosixTimer {
            clock,
            thread_ltid,
            notify,
            interval_ns: 0,
            expiry_ns: 0,
            overrun: 0,
        },
    );
    0
}

pub fn timer_settime(timer_id: i32, flags: u32, new_value: u64, old_value: u64) -> i64 {
    if flags & !TIMER_ABSTIME != 0 {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let tgid = task.stats().tgid;
    let (interval_ns, value_ns) = match read_itimerspec(new_value) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (old_timer, should_wake) = {
        let mut timers = TIMERS.lock();
        let Some(timer) = timers.get_mut(&(tgid, timer_id)) else {
            return -abi::EINVAL;
        };
        let old = (old_value != 0).then(|| timer.clone());
        timer.interval_ns = interval_ns;
        timer.overrun = 0;
        if value_ns == 0 {
            timer.expiry_ns = 0;
        } else if flags & TIMER_ABSTIME != 0 {
            timer.expiry_ns = value_ns;
        } else {
            timer.expiry_ns =
                timer_clock_now_ns(tgid, timer.thread_ltid, timer.clock).saturating_add(value_ns);
        }
        (old, value_ns != 0)
    };
    if let Some(old) = old_timer
        && let Err(e) = write_itimerspec(old_value, tgid, &old)
    {
        return e;
    }
    if should_wake {
        start_thread();
    }
    wake();
    0
}

pub fn timer_gettime(timer_id: i32, curr_value: u64) -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let tgid = task.stats().tgid;
    let timer = {
        let timers = TIMERS.lock();
        match timers.get(&(tgid, timer_id)) {
            Some(t) => t.clone(),
            None => return -abi::EINVAL,
        }
    };
    match write_itimerspec(curr_value, tgid, &timer) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

pub fn timer_getoverrun(timer_id: i32) -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let tgid = task.stats().tgid;
    match TIMERS.lock().get(&(tgid, timer_id)) {
        Some(t) => i64::from(t.overrun),
        None => -abi::EINVAL,
    }
}

pub fn timer_delete(timer_id: i32) -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let tgid = task.stats().tgid;
    if TIMERS.lock().remove(&(tgid, timer_id)).is_none() {
        return -abi::EINVAL;
    }
    signal::remove_timer_signals(tgid, timer_id);
    free_timer_id(tgid, timer_id);
    wake();
    0
}

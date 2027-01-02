/*
 *
 *       src/syscall/linux.rs
 *       Linux ABI calls needed by dynamic userland, Xorg and desktop clients
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Layouts and error semantics follow the Linux man-pages project and
//! `include/uapi`. Calls that change nothing observable here, such as
//! scheduling policy on EEVDF, still validate arguments and report the state
//! Linux would report for `SCHED_OTHER` tasks.

use crate::{
    sched,
    sync::SpinLock,
    user::uaccess,
    vfs::{self, FdEntry, InodeKind, VfsError, abi},
};
use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};

fn status(value: Result<(), VfsError>) -> i64 {
    match value {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

fn path_at(dirfd: i32, pointer: u64) -> Result<vfs::AtPath, VfsError> {
    let mut name = uaccess::UserPath::new();
    let path = name.read(pointer)?;
    vfs::resolve_at_path(dirfd, path)
}

// ---------------------------------------------------------------- time

const CLOCK_REALTIME: u32 = 0;
const CLOCK_MONOTONIC: u32 = 1;
const CLOCK_PROCESS_CPUTIME: u32 = 2;
const CLOCK_THREAD_CPUTIME: u32 = 3;
const CLOCK_MONOTONIC_RAW: u32 = 4;
const CLOCK_REALTIME_COARSE: u32 = 5;
const CLOCK_MONOTONIC_COARSE: u32 = 6;
const CLOCK_BOOTTIME: u32 = 7;
const CLOCK_TAI: u32 = 11;
const TIMER_ABSTIME: u32 = 1;

/// Current reading of `clock` in nanoseconds.
pub fn clock_now(clock: u32) -> Result<u64, VfsError> {
    Ok(match clock {
        CLOCK_REALTIME | 8 => crate::time::realtime_nanos(),
        CLOCK_REALTIME_COARSE => crate::time::realtime_micros() * 1000,
        CLOCK_TAI => crate::time::tai_nanos(),
        CLOCK_MONOTONIC_COARSE => crate::time::uptime_micros() * 1000,
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_BOOTTIME | 9 => crate::time::uptime_nanos(),
        CLOCK_PROCESS_CPUTIME => {
            let task = sched::current().ok_or(VfsError::InvalidArgument)?;
            super::posix_timers::process_cputime_ns(task.stats().tgid)
        }
        CLOCK_THREAD_CPUTIME => {
            let task = sched::current().ok_or(VfsError::InvalidArgument)?;
            task.stats().runtime_ns
        }
        _ => return Err(VfsError::InvalidArgument),
    })
}

pub fn clock_gettime(clock: u32, pointer: u64) -> i64 {
    let now = match clock_now(clock) {
        Ok(now) => now,
        Err(error) => return error.to_errno(),
    };
    status(uaccess::write_value(
        pointer,
        &[now / 1_000_000_000, now % 1_000_000_000],
    ))
}

pub fn clock_getres(clock: u32, pointer: u64) -> i64 {
    if let Err(error) = clock_now(clock) {
        return error.to_errno();
    }
    if pointer == 0 {
        return 0;
    }
    let res_ns = if matches!(clock, CLOCK_REALTIME_COARSE | CLOCK_MONOTONIC_COARSE) {
        1000u64
    } else {
        1u64
    };
    status(uaccess::write_value(pointer, &[0u64, res_ns]))
}

pub fn clock_settime(clock: u32, pointer: u64) -> i64 {
    if clock != CLOCK_REALTIME {
        return -abi::EINVAL;
    }
    if !sched::cap::current_capable(sched::cap::CAP_SYS_TIME) {
        return -abi::EPERM;
    }
    let time: [u64; 2] = match uaccess::read_value(pointer) {
        Ok(time) => time,
        Err(error) => return error.to_errno(),
    };
    if time[1] >= 1_000_000_000 {
        return -abi::EINVAL;
    }
    status(crate::time::set_realtime_nanos(
        time[0]
            .saturating_mul(1_000_000_000)
            .saturating_add(time[1]),
    ))
}

pub fn settimeofday(pointer: u64) -> i64 {
    if pointer == 0 {
        return 0;
    }
    if !sched::cap::current_capable(sched::cap::CAP_SYS_TIME) {
        return -abi::EPERM;
    }
    let time: [u64; 2] = match uaccess::read_value(pointer) {
        Ok(time) => time,
        Err(error) => return error.to_errno(),
    };
    if time[1] >= 1_000_000 {
        return -abi::EINVAL;
    }
    status(crate::time::set_realtime_nanos(
        time[0]
            .saturating_mul(1_000_000_000)
            .saturating_add(time[1] * 1000),
    ))
}

pub fn adjtimex(pointer: u64) -> i64 {
    let mut tx: crate::time::KernelTimex = match uaccess::read_value(pointer) {
        Ok(tx) => tx,
        Err(error) => return error.to_errno(),
    };
    let can_write = sched::cap::current_capable(sched::cap::CAP_SYS_TIME);
    let state = match crate::time::adjtimex(&mut tx, can_write) {
        Ok(state) => state,
        Err(error) => return error.to_errno(),
    };
    if let Err(error) = uaccess::write_value(pointer, &tx) {
        return error.to_errno();
    }
    i64::from(state)
}

/// Linux `sys_clock_adjtime` (kernel/time/posix-timers.c).
pub fn clock_adjtime(clock: i32, pointer: u64) -> i64 {
    if clock == CLOCK_REALTIME as i32 {
        return adjtimex(pointer);
    }
    if !matches!(clock, 1..=9 | 11) {
        return -abi::EINVAL;
    }
    -abi::EOPNOTSUPP
}

pub fn gettimeofday(pointer: u64, timezone: u64) -> i64 {
    let now = crate::time::realtime_micros();
    if pointer != 0
        && let Err(error) = uaccess::write_value(pointer, &[now / 1_000_000, now % 1_000_000])
    {
        return error.to_errno();
    }
    if timezone != 0 {
        return status(uaccess::write_value(timezone, &[0u32, 0u32]));
    }
    0
}

pub fn time(pointer: u64) -> i64 {
    let now = crate::time::realtime_micros() / 1_000_000;
    if pointer != 0
        && let Err(error) = uaccess::write_value(pointer, &now)
    {
        return error.to_errno();
    }
    now as i64
}

pub fn clock_nanosleep(clock: u32, flags: u32, request: u64, remaining: u64) -> i64 {
    if flags & !TIMER_ABSTIME != 0 {
        return -abi::EINVAL;
    }
    if !matches!(
        clock,
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME | CLOCK_PROCESS_CPUTIME
    ) {
        return -abi::EINVAL;
    }
    let time: [u64; 2] = match uaccess::read_value(request) {
        Ok(time) => time,
        Err(error) => return error.to_errno(),
    };
    if time[0] > i64::MAX as u64 || time[1] >= 1_000_000_000 {
        return -abi::EINVAL;
    }
    let requested = time[0]
        .saturating_mul(1_000_000_000)
        .saturating_add(time[1]);
    // Both clocks use uptime directly. Never rebase an absolute deadline
    // on a second clock sample after a possible preemption.
    let deadline = if flags & TIMER_ABSTIME == 0 {
        crate::time::uptime_nanos()
            .saturating_add(requested)
            .div_ceil(1000)
    } else if matches!(clock, CLOCK_MONOTONIC | CLOCK_BOOTTIME) {
        requested.div_ceil(1000)
    } else {
        let Ok(now) = clock_now(clock) else {
            return -abi::EINVAL;
        };
        crate::time::uptime_micros().saturating_add(requested.saturating_sub(now).div_ceil(1000))
    };
    loop {
        let now = crate::time::uptime_micros();
        if now >= deadline {
            return 0;
        }
        if crate::signal::pending_for_current() {
            if flags & TIMER_ABSTIME == 0 && remaining != 0 {
                let left = (deadline - now) * 1000;
                let _ =
                    uaccess::write_value(remaining, &[left / 1_000_000_000, left % 1_000_000_000]);
            }
            return -abi::EINTR;
        }
        // Signal delivery unparks the task, so EINTR is reported at once.
        sched::park(Some(deadline));
    }
}

/// `times(2)`: clock ticks at the Linux user-visible `CLK_TCK` of 100.
pub fn times(pointer: u64) -> i64 {
    let ticks = crate::time::uptime_micros() / 10_000;
    if pointer != 0 {
        let Some(task) = sched::current() else {
            return -abi::ESRCH;
        };
        sched::sync_accounting();
        let usage = task.process_usage();
        let children = task.child_usage();
        let tms = [
            usage.user_ns / 10_000_000,
            usage.system_ns / 10_000_000,
            children.user_ns / 10_000_000,
            children.system_ns / 10_000_000,
        ];
        if let Err(error) = uaccess::write_value(pointer, &tms) {
            return error.to_errno();
        }
    }
    ticks as i64
}

pub fn getrusage(who: i32, pointer: u64) -> i64 {
    const RUSAGE_SELF: i32 = 0;
    const RUSAGE_CHILDREN: i32 = -1;
    const RUSAGE_THREAD: i32 = 1;
    if !matches!(who, RUSAGE_SELF | RUSAGE_CHILDREN | RUSAGE_THREAD) {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    sched::sync_accounting();
    let usage = match who {
        RUSAGE_CHILDREN => task.child_usage(),
        RUSAGE_THREAD => task.thread_usage(),
        _ => task.process_usage(),
    };
    status(uaccess::write_value(pointer, &usage.linux_rusage()))
}

pub fn sysinfo(pointer: u64) -> i64 {
    let stats = crate::mm::pmm::stats();
    let mut raw = [0u8; 112];
    let mut offset = 0;
    let mut put = |value: u64| {
        raw[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        offset += 8;
    };
    put(crate::time::uptime_micros() / 1_000_000);
    for load in sched::linux_loads() {
        put(load);
    }
    put(stats.frames as u64 * 4096);
    put(stats.free as u64 * 4096);
    put(0);
    put(0);
    let (total, free) = crate::block::zram::swap_stats();
    put(total * 1024);
    put(free * 1024);
    let procs = sched::all_tasks_count() as u16;
    raw[80..82].copy_from_slice(&procs.to_le_bytes());
    raw[104..108].copy_from_slice(&1u32.to_le_bytes());
    status(uaccess::write(pointer, &raw))
}

// ------------------------------------------------------------------ rlimit

const RLIM_INFINITY: u64 = u64::MAX;
const RLIM_NLIMITS: usize = 16;
const RLIMIT_STACK: usize = 3;
const RLIMIT_NOFILE: usize = 7;

pub(crate) fn soft_limit(tgid: u64, index: usize) -> u64 {
    LIMITS
        .lock()
        .get(&tgid)
        .map_or_else(|| default_limits()[index][0], |l| l[index][0])
}
fn default_limits() -> [[u64; 2]; RLIM_NLIMITS] {
    let mut limits = [[RLIM_INFINITY; 2]; RLIM_NLIMITS];
    limits[RLIMIT_STACK] = [8 * 1024 * 1024, RLIM_INFINITY];
    // INR_OPEN_CUR / INR_OPEN_MAX, as Linux starts init with.
    limits[RLIMIT_NOFILE] = [1024, 4096];
    limits[4] = [0, RLIM_INFINITY]; // RLIMIT_CORE
    limits[6] = [crate::sched::resources::default_nproc(); 2];
    limits[8] = [65536, 65536]; // RLIMIT_MEMLOCK
    limits[14] = [0, 0]; // RLIMIT_RTPRIO
    limits[13] = [0, 0]; // RLIMIT_NICE
    limits
}

static LIMITS: SpinLock<BTreeMap<u64, [[u64; 2]; RLIM_NLIMITS]>> = SpinLock::new(BTreeMap::new());

/// Copy resource limits to a new process, as fork does.
pub fn inherit_limits(parent: u64, child: u64) {
    let mut limits = LIMITS.lock();
    if let Some(&table) = limits.get(&parent) {
        limits.insert(child, table);
    }
}

pub fn drop_limits(tgid: u64) {
    LIMITS.lock().remove(&tgid);
}

/// Format Linux `/proc/<pid>/limits` table for `tgid`.
pub(crate) fn rss_limit(tgid: u64) -> u64 {
    LIMITS
        .lock()
        .get(&tgid)
        .map_or(RLIM_INFINITY, |table| table[5][0])
}

pub fn format_proc_limits(tgid: u64) -> String {
    use alloc::format;
    let table = LIMITS
        .lock()
        .get(&tgid)
        .copied()
        .unwrap_or_else(default_limits);
    let names = [
        ("Max cpu time", "seconds"),
        ("Max file size", "bytes"),
        ("Max data size", "bytes"),
        ("Max stack size", "bytes"),
        ("Max core file size", "bytes"),
        ("Max resident set", "bytes"),
        ("Max processes", "processes"),
        ("Max open files", "files"),
        ("Max locked memory", "bytes"),
        ("Max address space", "bytes"),
        ("Max file locks", "locks"),
        ("Max pending signals", "signals"),
        ("Max msgqueue size", "bytes"),
        ("Max nice priority", ""),
        ("Max realtime priority", ""),
        ("Max realtime timeout", "us"),
    ];
    let mut out = String::from(
        "Limit                     Soft Limit           Hard Limit           Units     \n",
    );
    for (i, (label, unit)) in names.iter().enumerate() {
        let [soft, hard] = table[i];
        let s = if soft == RLIM_INFINITY {
            String::from("unlimited")
        } else {
            format!("{soft}")
        };
        let h = if hard == RLIM_INFINITY {
            String::from("unlimited")
        } else {
            format!("{hard}")
        };
        out.push_str(&format!("{label:<26}{s:<21}{h:<21}{unit}\n"));
    }
    out
}

pub fn prlimit64(pid: u64, resource: u32, new_limit: u64, old_limit: u64) -> i64 {
    let resource = resource as usize;
    if resource >= RLIM_NLIMITS {
        return -abi::EINVAL;
    }
    let Some(current) = sched::current() else {
        return -abi::ESRCH;
    };
    let target = if pid == 0 {
        current.stats().tgid
    } else {
        if sched::find_tgid(pid).is_none() {
            return -abi::ESRCH;
        }
        pid
    };
    let proposed: Option<[u64; 2]> = if new_limit != 0 {
        match uaccess::read_value(new_limit) {
            Ok(limit) => Some(limit),
            Err(error) => return error.to_errno(),
        }
    } else {
        None
    };
    if let Some(limit) = proposed
        && limit[0] > limit[1]
    {
        return -abi::EINVAL;
    }
    let previous = {
        let mut limits = LIMITS.lock();
        let table = limits.entry(target).or_insert_with(default_limits);
        let previous = table[resource];
        if let Some(limit) = proposed {
            if limit[1] > previous[1] && current.credentials().euid != 0 {
                return -abi::EPERM;
            }
            // Linux do_prlimit(): no NOFILE limit above fs.nr_open.
            if resource == RLIMIT_NOFILE && limit[1] > vfs::fd::nr_open() as u64 {
                return -abi::EPERM;
            }
            table[resource] = limit;
        }
        previous
    };
    if old_limit != 0 {
        return status(uaccess::write_value(old_limit, &previous));
    }
    0
}

pub(crate) fn core_limit(tgid: u64) -> u64 {
    LIMITS.lock().get(&tgid).map_or(0, |limits| limits[4][0])
}
pub(crate) fn mark_core_helper(tgid: u64) {
    LIMITS.lock().entry(tgid).or_insert_with(default_limits)[4] = [1, 1];
}

pub(super) fn memlock_limit() -> u64 {
    if sched::cap::current_capable(sched::cap::CAP_IPC_LOCK) {
        return u64::MAX;
    }
    let Some(current) = sched::current() else {
        return 0;
    };
    let tgid = current.stats().tgid;
    LIMITS
        .lock()
        .get(&tgid)
        .map_or_else(|| default_limits()[8][0], |table| table[8][0])
}

pub fn current_stack_limit() -> u64 {
    let default = default_limits()[RLIMIT_STACK][0];
    let Some(current) = sched::current() else {
        return default;
    };
    let tgid = current.stats().tgid;
    LIMITS
        .lock()
        .get(&tgid)
        .map_or(default, |table| table[RLIMIT_STACK][0])
}

/// The calling process's `RLIMIT_NOFILE` soft limit; unbounded for kernel
/// threads, which have no descriptor table of their own.
pub fn current_nofile_limit() -> usize {
    let Some(current) = sched::current() else {
        return usize::MAX;
    };
    let tgid = current.stats().tgid;
    let soft = LIMITS.lock().get(&tgid).map_or_else(
        || default_limits()[RLIMIT_NOFILE][0],
        |table| table[RLIMIT_NOFILE][0],
    );
    usize::try_from(soft).unwrap_or(usize::MAX)
}

pub fn getrlimit(resource: u32, pointer: u64) -> i64 {
    prlimit64(0, resource, 0, pointer)
}

pub fn setrlimit(resource: u32, pointer: u64) -> i64 {
    prlimit64(0, resource, pointer, 0)
}

// --------------------------------------------------------------- scheduling

const SCHED_OTHER: u32 = 0;
const SCHED_BATCH: u32 = 3;
const SCHED_IDLE: u32 = 5;

fn policy_task(pid: u64) -> Option<sched::TaskRef> {
    if pid == 0 {
        sched::current()
    } else {
        sched::ns::current_ns_proxy()
            .pid
            .vpid_to_global(pid)
            .and_then(sched::find_by_ltid)
    }
}

const ATTR_V0: usize = 48;
const ATTR_V1: usize = 56;
const RESET_ON_FORK: u32 = 0x4000_0000;

pub fn sched_getattr(pid: u64, ptr: u64, size: u64, flags: u64) -> i64 {
    let size = size as u32 as usize;
    if ptr == 0 || (pid as i32) < 0 || flags as u32 != 0 || !(ATTR_V0..=4096).contains(&size) {
        return -abi::EINVAL;
    }
    let Some(task) = policy_task(pid as u32 as u64) else {
        return -abi::ESRCH;
    };
    let mut buf = [0u8; ATTR_V1];
    let len = size.min(ATTR_V1);
    {
        let t = task.lock();
        buf[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        buf[4..8].copy_from_slice(&(t.policy & !RESET_ON_FORK).to_ne_bytes());
        buf[8..16].copy_from_slice(&u64::from(t.policy & RESET_ON_FORK != 0).to_ne_bytes());
        buf[16..20].copy_from_slice(&t.nice.to_ne_bytes());
        buf[20..24].copy_from_slice(&t.rt_priority.to_ne_bytes());
        if t.rt_priority == 0 {
            buf[24..32].copy_from_slice(&sched::fair_slice_ns(t.requested_ns).to_ne_bytes());
        }
    }
    if size > len {
        let Some(tail) = ptr.checked_add(len as u64) else {
            return -abi::EFAULT;
        };
        static ZERO: [u8; 4096] = [0; 4096];
        if let Err(e) = uaccess::write(tail, &ZERO[..size - len]) {
            return e.to_errno();
        }
    }
    status(uaccess::write(ptr, &buf[..len]))
}

pub fn sched_setattr(pid: u64, ptr: u64, flags: u64) -> i64 {
    if ptr == 0 || (pid as i32) < 0 || flags as u32 != 0 {
        return -abi::EINVAL;
    }
    let size = match uaccess::read_value::<u32>(ptr) {
        Ok(0) => ATTR_V0,
        Ok(n) => n as usize,
        Err(e) => return e.to_errno(),
    };
    let bad_size = || {
        let _ = uaccess::write_value(ptr, &(ATTR_V1 as u32));
        -abi::E2BIG
    };
    if !(ATTR_V0..=4096).contains(&size) {
        return bad_size();
    }
    let buf = match uaccess::read_vec(ptr, size, 4096) {
        Ok(v) => v,
        Err(e) => return e.to_errno(),
    };
    if buf.iter().skip(ATTR_V1).any(|&b| b != 0) {
        return bad_size();
    }
    let policy = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
    let attr_flags = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
    let nice = i32::from_ne_bytes(buf[16..20].try_into().unwrap()).clamp(-20, 19);
    let priority = u32::from_ne_bytes(buf[20..24].try_into().unwrap());
    let runtime = u64::from_ne_bytes(buf[24..32].try_into().unwrap());
    if (policy as i32) < 0 || attr_flags & !0x7f != 0 {
        return -abi::EINVAL;
    }
    if attr_flags & 0x60 != 0 {
        return if size < ATTR_V1 {
            -abi::EINVAL
        } else {
            -abi::EOPNOTSUPP
        };
    }
    change_policy(
        pid as u32 as u64,
        policy,
        priority,
        nice,
        runtime,
        attr_flags,
    )
}

// Bits internal to this helper, never accepted as user sched_flags.
const KEEP_POLICY: u64 = 8;
const KEEP_PARAMS: u64 = 16;
const KEEP_RESET: u64 = 1 << 32;
const KEEP_NICE: u64 = 1 << 33;

fn change_policy(
    pid: u64,
    mut policy: u32,
    mut priority: u32,
    mut nice: i32,
    mut runtime: u64,
    flags: u64,
) -> i64 {
    if (pid as i32) < 0 {
        return -abi::EINVAL;
    }
    let Some(task) = policy_task(pid) else {
        return -abi::ESRCH;
    };
    let Some(caller) = sched::current() else {
        return -abi::ESRCH;
    };
    let owner = task.credentials();
    let privileged = sched::cap::ns_capable(&task.ns_proxy().user, sched::cap::CAP_SYS_NICE);
    let euid = caller.credentials().euid;
    let tgid = task.lock().tgid;
    let nice_limit = soft_limit(tgid, 13);
    let rt_limit = soft_limit(tgid, 14);
    {
        let mut t = task.lock();
        let old = t.policy & !RESET_ON_FORK;
        if flags & KEEP_POLICY != 0 {
            policy = old;
        }
        if flags & KEEP_PARAMS != 0 {
            priority = t.rt_priority;
        }
        if flags & (KEEP_PARAMS | KEEP_NICE) != 0 || matches!(policy, 1 | 2) {
            nice = t.nice;
            runtime = t.requested_ns;
        }
        let reset = if flags & KEEP_RESET != 0 {
            t.policy & RESET_ON_FORK
        } else if flags & 1 != 0 {
            RESET_ON_FORK
        } else {
            0
        };
        match policy {
            SCHED_OTHER | SCHED_BATCH | SCHED_IDLE if priority == 0 => {}
            1 | 2 if (1..=99).contains(&priority) => {
                if !sched::rt_enabled() {
                    return -abi::EPERM;
                }
            }
            6 => return -abi::EPERM,
            _ => return -abi::EINVAL,
        }
        if !privileged
            && (![owner.uid, owner.euid].contains(&euid)
                || (t.policy & RESET_ON_FORK != 0 && reset == 0)
                || (priority != 0
                    && ((policy != old && rt_limit == 0)
                        || (priority > t.rt_priority && u64::from(priority) > rt_limit)))
                || ((nice < t.nice || (old == SCHED_IDLE && policy != SCHED_IDLE))
                    && (20 - nice) as u64 > nice_limit))
        {
            return -abi::EPERM;
        }
        if priority != t.rt_priority || policy != old {
            if priority != 0 {
                t.rotate_rt();
            }
            t.rr_left = sched::RR_NS;
        }
        t.policy = policy | reset;
        t.rt_priority = priority;
        t.nice = nice;
        t.requested_ns = if runtime == 0 {
            0
        } else {
            sched::fair_slice_ns(runtime)
        };
    }
    sched::refresh_policy(&task);
    0
}

pub fn sched_getscheduler(pid: u64) -> i64 {
    if (pid as i32) < 0 {
        return -abi::EINVAL;
    }
    policy_task(pid).map_or(-abi::ESRCH, |task| i64::from(task.lock().policy))
}

pub fn sched_setscheduler(pid: u64, policy: u32, param: u64) -> i64 {
    if (policy as i32) < 0 || param == 0 {
        return -abi::EINVAL;
    }
    let priority = match uaccess::read_value::<u32>(param) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    change_policy(
        pid,
        policy & !RESET_ON_FORK,
        priority,
        0,
        0,
        KEEP_NICE | u64::from(policy & RESET_ON_FORK != 0),
    )
}

pub fn sched_getparam(pid: u64, param: u64) -> i64 {
    if (pid as i32) < 0 || param == 0 {
        return -abi::EINVAL;
    }
    let Some(task) = policy_task(pid) else {
        return -abi::ESRCH;
    };
    let priority = task.lock().rt_priority;
    status(uaccess::write_value(param, &priority))
}

pub fn sched_setparam(pid: u64, param: u64) -> i64 {
    if param == 0 {
        return -abi::EINVAL;
    }
    let priority = match uaccess::read_value::<u32>(param) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    change_policy(pid, 0, priority, 0, 0, KEEP_POLICY | KEEP_NICE | KEEP_RESET)
}

pub fn sched_get_priority_limit(policy: u32) -> i64 {
    match policy {
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => 0,
        1 | 2 => 1,
        _ => -abi::EINVAL,
    }
}

pub fn sched_get_priority_max(policy: u32) -> i64 {
    match policy {
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => 0,
        1 | 2 => 99,
        _ => -abi::EINVAL,
    }
}

pub fn sched_rr_get_interval(pid: u64, pointer: u64) -> i64 {
    if (pid as i32) < 0 {
        return -abi::EINVAL;
    }
    let Some(task) = policy_task(pid) else {
        return -abi::ESRCH;
    };
    let slice = {
        let t = task.lock();
        match t.policy & !RESET_ON_FORK {
            1 => 0,
            2 => sched::RR_NS,
            _ => sched::fair_slice_ns(t.requested_ns),
        }
    };
    status(uaccess::write_value(pointer, &[0u64, slice]))
}

pub fn getcpu(cpu: u64, node: u64) -> i64 {
    let current = crate::smp::current_cpu() as u32;
    if cpu != 0
        && let Err(error) = uaccess::write_value(cpu, &current)
    {
        return error.to_errno();
    }
    if node != 0 {
        return status(uaccess::write_value(node, &0u32));
    }
    0
}

const PRIO_PROCESS: u32 = 0;
const PRIO_PGRP: u32 = 1;
const PRIO_USER: u32 = 2;

fn priority_targets(which: u32, who: u64) -> Result<Vec<sched::TaskRef>, i64> {
    let current = sched::current().ok_or(-abi::ESRCH)?;
    let tasks: Vec<sched::TaskRef> = match which {
        PRIO_PROCESS => {
            let id = if who == 0 { current.stats().tgid } else { who };
            sched::tasks_in_group(id)
        }
        PRIO_PGRP => {
            let group = if who == 0 { current.stats().pgid } else { who };
            sched::all_tasks()
                .into_iter()
                .filter(|task| task.stats().pgid == group)
                .collect()
        }
        PRIO_USER => {
            let user = if who == 0 {
                current.credentials().uid
            } else {
                sched::ns::uid_from_user(who as u32).ok_or(-abi::ESRCH)?
            };
            sched::all_tasks()
                .into_iter()
                .filter(|task| task.credentials().uid == user)
                .collect()
        }
        _ => return Err(-abi::EINVAL),
    };
    if tasks.is_empty() {
        Err(-abi::ESRCH)
    } else {
        Ok(tasks)
    }
}

/// The raw syscall returns `20 - nice` so that errors stay distinguishable.
pub fn getpriority(which: u32, who: u64) -> i64 {
    match priority_targets(which, who) {
        Ok(tasks) => {
            let lowest = tasks
                .iter()
                .map(|task| task.stats().nice)
                .min()
                .unwrap_or(0);
            i64::from(20 - lowest)
        }
        Err(error) => error,
    }
}

pub fn setpriority(which: u32, who: u64, value: i32) -> i64 {
    let tasks = match priority_targets(which, who) {
        Ok(tasks) => tasks,
        Err(error) => return error,
    };
    let nice = value.clamp(-20, 19);
    let current = sched::current().unwrap().credentials();
    let privileged = |task: &sched::TaskRef| {
        sched::cap::ns_capable(&task.ns_proxy().user, sched::cap::CAP_SYS_NICE)
    };
    for task in tasks {
        // `set_one_prio`: one's own tasks, and never to raise the priority.
        let owner = task.credentials();
        if ![owner.uid, owner.euid].contains(&current.euid) && !privileged(&task) {
            return -abi::EPERM;
        }
        if nice < task.stats().nice && !privileged(&task) {
            return -abi::EACCES;
        }
        task.set_nice(nice);
        sched::refresh_policy(&task);
    }
    0
}

// Linux block/ioprio.c & include/uapi/linux/ioprio.h.
const IOPRIO_WHO_PROCESS: i32 = 1;
const IOPRIO_WHO_PGRP: i32 = 2;
const IOPRIO_WHO_USER: i32 = 3;
const IOPRIO_CLASS_SHIFT: u32 = 13;
const IOPRIO_CLASS_MASK: u16 = 7;
const IOPRIO_LEVEL_MASK: u16 = 7;
const IOPRIO_CLASS_NONE: u16 = 0;
const IOPRIO_CLASS_RT: u16 = 1;
const IOPRIO_CLASS_BE: u16 = 2;
const IOPRIO_CLASS_IDLE: u16 = 3;

fn ioprio_targets(which: i32, who: i32) -> Result<Vec<sched::TaskRef>, i64> {
    let current = sched::current().ok_or(-abi::ESRCH)?;
    let tasks: Vec<sched::TaskRef> = match which {
        IOPRIO_WHO_PROCESS => {
            if who == 0 {
                alloc::vec![current]
            } else if who < 0 {
                return Err(-abi::ESRCH);
            } else {
                let id = who as u64;
                match sched::find_by_ltid(id) {
                    Some(task) => alloc::vec![task],
                    None => return Err(-abi::ESRCH),
                }
            }
        }
        IOPRIO_WHO_PGRP => {
            if who < 0 {
                return Err(-abi::ESRCH);
            }
            let group = if who == 0 {
                current.stats().pgid
            } else {
                who as u64
            };
            sched::all_tasks()
                .into_iter()
                .filter(|task| task.stats().pgid == group)
                .collect()
        }
        IOPRIO_WHO_USER => {
            let user = if who == 0 {
                current.credentials().uid
            } else {
                sched::ns::uid_from_user(who as u32).ok_or(-abi::ESRCH)?
            };
            sched::all_tasks()
                .into_iter()
                .filter(|task| task.credentials().uid == user)
                .collect()
        }
        _ => return Err(-abi::EINVAL),
    };
    if tasks.is_empty() {
        Err(-abi::ESRCH)
    } else {
        Ok(tasks)
    }
}

pub fn ioprio_set(which: i32, who: i32, ioprio: i32) -> i64 {
    if ioprio < 0 || ioprio > i32::from(u16::MAX) {
        return -abi::EINVAL;
    }
    let prio = ioprio as u16;
    let class = (prio >> IOPRIO_CLASS_SHIFT) & IOPRIO_CLASS_MASK;
    let level = prio & IOPRIO_LEVEL_MASK;
    match class {
        IOPRIO_CLASS_NONE => {
            if level != 0 {
                return -abi::EINVAL;
            }
        }
        IOPRIO_CLASS_RT => {
            if !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN)
                && !sched::cap::current_capable(sched::cap::CAP_SYS_NICE)
            {
                return -abi::EPERM;
            }
        }
        IOPRIO_CLASS_BE | IOPRIO_CLASS_IDLE => {}
        _ => return -abi::EINVAL,
    }
    let tasks = match ioprio_targets(which, who) {
        Ok(tasks) => tasks,
        Err(error) => return error,
    };
    let current = sched::current().unwrap();
    let privileged = sched::cap::current_capable(sched::cap::CAP_SYS_NICE);
    let cur_creds = current.credentials();
    for task in tasks {
        let tgt_uid = task.credentials().uid;
        if !privileged && cur_creds.euid != tgt_uid && cur_creds.uid != tgt_uid {
            return -abi::EPERM;
        }
        task.set_ioprio(prio);
    }
    0
}

pub fn ioprio_get(which: i32, who: i32) -> i64 {
    let tasks = match ioprio_targets(which, who) {
        Ok(tasks) => tasks,
        Err(error) => return error,
    };
    // Only WHO_PROCESS exposes the raw unset value. For groups Linux
    // compares the effective priority, including the I/O hint bits.
    tasks
        .iter()
        .map(|task| {
            let raw = task.ioprio();
            if which != IOPRIO_WHO_PROCESS && raw >> IOPRIO_CLASS_SHIFT == IOPRIO_CLASS_NONE {
                (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT)
                    | ((task.stats().nice.clamp(-20, 19) + 20) / 5) as u16
            } else {
                raw
            }
        })
        .min()
        .map_or(-abi::ESRCH, i64::from)
}

// ------------------------------------------------------------- filesystem

pub fn renameat2(old_dir: i32, old_path: u64, new_dir: i32, new_path: u64, flags: u32) -> i64 {
    const RENAME_NOREPLACE: u32 = 1;
    if flags & !RENAME_NOREPLACE != 0 {
        return -abi::EINVAL;
    }
    status((|| {
        let old = path_at(old_dir, old_path)?;
        let new = path_at(new_dir, new_path)?;
        vfs::rename_abs(&old, &new, flags & RENAME_NOREPLACE != 0)
    })())
}

pub fn linkat(old_dir: i32, old_path: u64, new_dir: i32, new_path: u64, flags: u32) -> i64 {
    const AT_SYMLINK_FOLLOW: u32 = 0x400;
    const AT_EMPTY_PATH: u32 = 0x1000;
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
        return -abi::EINVAL;
    }
    status((|| {
        let old = if flags & AT_EMPTY_PATH != 0 && uaccess::string(old_path, 1).is_err() {
            super::get_open_file(old_dir)?.file.abs_path.as_str().into()
        } else {
            path_at(old_dir, old_path)?
        };
        let new = path_at(new_dir, new_path)?;
        vfs::link_abs(&old, &new, flags & AT_SYMLINK_FOLLOW != 0)
    })())
}

/// Timestamps to set, or to leave alone if `None`.
struct Times {
    atime: Option<(i64, i64)>,
    mtime: Option<(i64, i64)>,
    /// Both are the current time, which takes less permission.
    touch: bool,
}

fn read_timespecs(pointer: u64) -> Result<Times, VfsError> {
    const UTIME_NOW: i64 = 0x3FFF_FFFF;
    const UTIME_OMIT: i64 = 0x3FFF_FFFE;
    let now = (crate::time::realtime_micros() / 1_000_000) as i64;
    if pointer == 0 {
        return Ok(Times {
            atime: Some((now, 0)),
            mtime: Some((now, 0)),
            touch: true,
        });
    }
    let raw: [i64; 4] = uaccess::read_value(pointer)?;
    let decode = |seconds: i64, nanos: i64| -> Result<Option<(i64, i64)>, VfsError> {
        match nanos {
            UTIME_OMIT => Ok(None),
            UTIME_NOW => Ok(Some((now, 0))),
            0..=999_999_999 => Ok(Some((seconds, nanos))),
            _ => Err(VfsError::InvalidArgument),
        }
    };
    Ok(Times {
        atime: decode(raw[0], raw[1])?,
        mtime: decode(raw[2], raw[3])?,
        touch: raw[1] == UTIME_NOW && raw[3] == UTIME_NOW,
    })
}

/// Set the times and report them as `fsnotify_change()` does: both times
/// are `IN_ATTRIB`, the access time alone `IN_ACCESS`, the modification
/// time alone `IN_MODIFY`; with neither nothing changes.
fn set_times_notify(
    inode: &alloc::sync::Arc<dyn vfs::Inode>,
    path: &str,
    Times {
        atime,
        mtime,
        touch,
    }: Times,
) -> Result<(), VfsError> {
    use crate::ipc::inotify::{IN_ACCESS, IN_ATTRIB, IN_MODIFY};
    let mask = match (atime.is_some(), mtime.is_some()) {
        (true, true) => IN_ATTRIB,
        (true, false) => IN_ACCESS,
        (false, true) => IN_MODIFY,
        (false, false) => return Ok(()),
    };
    vfs::permission::set_times(&**inode, atime, mtime, touch)?;
    crate::ipc::inotify::notify_inode(path, mask, &**inode);
    Ok(())
}

pub fn utimensat(dirfd: i32, pointer: u64, times: u64, flags: u32) -> i64 {
    if flags & !(abi::AT_SYMLINK_NOFOLLOW | 0x1000) != 0 {
        return -abi::EINVAL;
    }
    status((|| {
        let times = read_timespecs(times)?;
        // "Nothing to do, we must not even check the path."
        if times.atime.is_none() && times.mtime.is_none() {
            return Ok(());
        }
        let (inode, path) = if pointer == 0 {
            let entry = super::get_open_file(dirfd)?;
            (entry.file.inode.clone(), entry.file.abs_path.clone())
        } else {
            super::fsops::resolve(
                dirfd,
                pointer,
                flags & abi::AT_EMPTY_PATH != 0,
                flags & abi::AT_SYMLINK_NOFOLLOW == 0,
            )?
        };
        set_times_notify(&inode, &path, times)
    })())
}

pub fn futimesat(dirfd: i32, pointer: u64, times: u64) -> i64 {
    status((|| {
        let times = if times == 0 {
            read_timespecs(0)?
        } else {
            let raw: [i64; 4] = uaccess::read_value(times)?;
            if raw[1] >= 1_000_000 || raw[3] >= 1_000_000 {
                return Err(VfsError::InvalidArgument);
            }
            Times {
                atime: Some((raw[0], raw[1] * 1000)),
                mtime: Some((raw[2], raw[3] * 1000)),
                touch: false,
            }
        };
        let path = path_at(dirfd, pointer)?;
        let (inode, resolved) = vfs::lookup_abs(&path, true)?;
        set_times_notify(&inode, &resolved, times)
    })())
}

pub fn utime(pointer: u64, times: u64) -> i64 {
    status((|| {
        let times = if times == 0 {
            read_timespecs(0)?
        } else {
            let raw: [i64; 2] = uaccess::read_value(times)?;
            Times {
                atime: Some((raw[0], 0)),
                mtime: Some((raw[1], 0)),
                touch: false,
            }
        };
        let path = path_at(abi::AT_FDCWD, pointer)?;
        let (inode, resolved) = vfs::lookup_abs(&path, true)?;
        set_times_notify(&inode, &resolved, times)
    })())
}

pub fn fchdir(fd: i32) -> i64 {
    status((|| {
        let entry = super::get_open_file(fd)?;
        if entry.file.inode.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        vfs::permission::permission(&*entry.file.inode, vfs::permission::MAY_EXEC)?;
        vfs::set_current_cwd(entry.file.abs_path.clone());
        Ok(())
    })())
}

/// Linux `do_sys_truncate()`: a negative length is `EINVAL` before the path
/// is even looked up ("sorry, but loff_t says...").
pub fn truncate(pointer: u64, length: u64) -> i64 {
    if (length as i64) < 0 {
        return -abi::EINVAL;
    }
    status((|| {
        let path = path_at(abi::AT_FDCWD, pointer)?;
        let (inode, resolved) = vfs::lookup_abs(&path, true)?;
        match inode.metadata()?.kind {
            InodeKind::Directory => return Err(VfsError::IsADirectory),
            InodeKind::Regular => {}
            _ => return Err(VfsError::InvalidArgument),
        }
        if vfs::path_read_only(&resolved) {
            return Err(VfsError::ReadOnlyFs);
        }
        vfs::permission::permission(&*inode, vfs::permission::MAY_WRITE)?;
        let _writer = vfs::WriteAccess::new(&inode)?;
        vfs::permission::remove_privileges(&*inode, &core::sync::atomic::AtomicU64::new(0))?;
        inode.truncate(length)?;
        crate::ipc::inotify::notify(&resolved, crate::ipc::inotify::IN_MODIFY);
        Ok(())
    })())
}

pub fn fdatasync(fd: i32) -> i64 {
    status(super::get_open_file(fd).and_then(|entry| entry.file.inode.sync()))
}

pub fn syncfs(fd: i32) -> i64 {
    status((|| {
        let entry = super::get_open_file(fd)?;
        if let Some(result) = entry.file.inode.sync_filesystem() {
            return result;
        }
        vfs::find_mount(&entry.file.abs_path)?.0.fs.sync()
    })())
}

// Advisory locks: one holder set per inode, released with the description.
const LOCK_SH: u32 = 1;
const LOCK_EX: u32 = 2;
const LOCK_NB: u32 = 4;
const LOCK_UN: u32 = 8;

struct FlockState {
    exclusive: Option<u64>,
    shared: Vec<u64>,
}

static FLOCKS: SpinLock<BTreeMap<(u64, u64), FlockState>> = SpinLock::new(BTreeMap::new());
/// Bumped whenever a lock is released or downgraded; blocked flock callers
/// sleep on FLOCK_WAIT until it moves and then re-check the table.
static FLOCK_GENERATION: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static FLOCK_WAIT: sched::WaitQueueHead = sched::WaitQueueHead::new();

fn flock_changed() {
    FLOCK_GENERATION.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    FLOCK_WAIT.wake_all();
}

/// `flock(2)`. Ownership is the open file description, as on Linux.
pub fn flock(fd: i32, operation: u32) -> i64 {
    let entry = match super::get_open_file(fd) {
        Ok(entry) => entry,
        Err(error) => return error.to_errno(),
    };
    let meta = match entry.file.inode.metadata() {
        Ok(meta) => meta,
        Err(error) => return error.to_errno(),
    };
    let key = (meta.dev, meta.ino);
    let owner = alloc::sync::Arc::as_ptr(&entry.file) as u64;
    let mode = operation & !LOCK_NB;
    if !matches!(mode, LOCK_SH | LOCK_EX | LOCK_UN) {
        return -abi::EINVAL;
    }
    loop {
        let seen = FLOCK_GENERATION.load(core::sync::atomic::Ordering::Acquire);
        // Converting or dropping our own lock may admit other waiters.
        let mut released = false;
        let acquired = {
            let mut locks = FLOCKS.lock();
            let state = locks.entry(key).or_insert(FlockState {
                exclusive: None,
                shared: Vec::new(),
            });
            if state.exclusive == Some(owner) {
                state.exclusive = None;
                released = true;
            }
            let held = state.shared.len();
            state.shared.retain(|&holder| holder != owner);
            released |= state.shared.len() != held;
            match mode {
                LOCK_UN => {
                    if state.exclusive.is_none() && state.shared.is_empty() {
                        locks.remove(&key);
                    }
                    true
                }
                LOCK_SH if state.exclusive.is_none() => {
                    state.shared.push(owner);
                    entry.file.track_flock(key);
                    true
                }
                LOCK_EX if state.exclusive.is_none() && state.shared.is_empty() => {
                    state.exclusive = Some(owner);
                    entry.file.track_flock(key);
                    true
                }
                _ => false,
            }
        };
        if released {
            flock_changed();
        }
        if acquired {
            return 0;
        }
        if operation & LOCK_NB != 0 {
            return -abi::EAGAIN;
        }
        let result = FLOCK_WAIT.wait_interruptible(|| {
            FLOCK_GENERATION.load(core::sync::atomic::Ordering::Acquire) != seen
        });
        if result == sched::WaitResult::Interrupted {
            return -abi::EINTR;
        }
    }
}

/// Called when an open file description holding a lock is destroyed.
pub fn flock_release(key: (u64, u64), owner: u64) {
    {
        let mut table = RECORD_LOCKS.lock();
        if let Some(locks) = table.get_mut(&key) {
            locks.retain(|l| l.owner != owner);
            if locks.is_empty() {
                table.remove(&key);
            }
        }
    }
    let mut locks = FLOCKS.lock();
    if let Some(state) = locks.get_mut(&key) {
        if state.exclusive == Some(owner) {
            state.exclusive = None;
        }
        state.shared.retain(|&holder| holder != owner);
        if state.exclusive.is_none() && state.shared.is_empty() {
            locks.remove(&key);
        }
    }
    drop(locks);
    flock_changed();
}

fn read_iovec(pointer: u64, count: u64) -> Result<Vec<abi::IoVec>, VfsError> {
    if count > 1024 {
        return Err(VfsError::InvalidArgument);
    }
    let mut vectors = Vec::with_capacity(count as usize);
    for index in 0..count {
        vectors.push(uaccess::read_value::<abi::IoVec>(pointer + index * 16)?);
    }
    Ok(vectors)
}

pub fn preadv(fd: i32, pointer: u64, count: u64, offset: u64) -> i64 {
    if (offset as i64) < 0 {
        return -abi::EINVAL;
    }
    let result = (|| -> Result<usize, VfsError> {
        let entry = super::get_open_file(fd)?;
        let mut total = 0usize;
        for vector in read_iovec(pointer, count)? {
            let length = vector.iov_len as usize;
            if length == 0 {
                continue;
            }
            let mut buffer = vec![0u8; length];
            let read = entry.file.pread(offset + total as u64, &mut buffer)?;
            uaccess::write(vector.iov_base as u64, &buffer[..read])?;
            total += read;
            if read < length {
                break;
            }
        }
        Ok(total)
    })();
    match result {
        Ok(total) => total as i64,
        Err(error) => error.to_errno(),
    }
}

pub fn pwritev(fd: i32, pointer: u64, count: u64, offset: u64) -> i64 {
    if (offset as i64) < 0 {
        return -abi::EINVAL;
    }
    let result = (|| -> Result<usize, VfsError> {
        let entry = super::get_open_file(fd)?;
        let mut total = 0usize;
        for vector in read_iovec(pointer, count)? {
            let length = vector.iov_len as usize;
            if length == 0 {
                continue;
            }
            let buffer = uaccess::read_vec(vector.iov_base as u64, length, usize::MAX)?;
            let written = entry.file.pwrite(offset + total as u64, &buffer)?;
            total += written;
            if written < length {
                break;
            }
        }
        Ok(total)
    })();
    match result {
        Ok(total) => total as i64,
        Err(error) => error.to_errno(),
    }
}

const RWF_DSYNC: u32 = 0x02;
const RWF_SYNC: u32 = 0x04;

pub fn preadv2(fd: i32, pointer: u64, count: u64, offset: u64, _pos_h: u64, flags: u32) -> i64 {
    if flags & !(RWF_DSYNC | RWF_SYNC) != 0 {
        return -abi::EOPNOTSUPP;
    }
    if offset != u64::MAX {
        return preadv(fd, pointer, count, offset);
    }
    let result = (|| -> Result<usize, VfsError> {
        let entry = super::get_open_file(fd)?;
        let mut total = 0usize;
        for vector in read_iovec(pointer, count)? {
            let length = vector.iov_len as usize;
            if length == 0 {
                continue;
            }
            let mut buffer = vec![0u8; length];
            let read = entry.file.read(&mut buffer)?;
            uaccess::write(vector.iov_base as u64, &buffer[..read])?;
            total += read;
            if read < length {
                break;
            }
        }
        Ok(total)
    })();
    match result {
        Ok(total) => total as i64,
        Err(error) => error.to_errno(),
    }
}

pub fn pwritev2(fd: i32, pointer: u64, count: u64, offset: u64, _pos_h: u64, flags: u32) -> i64 {
    if flags & !(RWF_DSYNC | RWF_SYNC) != 0 {
        return -abi::EOPNOTSUPP;
    }
    let written = if offset != u64::MAX {
        pwritev(fd, pointer, count, offset)
    } else {
        let result = (|| -> Result<usize, VfsError> {
            let entry = super::get_open_file(fd)?;
            let mut total = 0usize;
            for vector in read_iovec(pointer, count)? {
                let length = vector.iov_len as usize;
                if length == 0 {
                    continue;
                }
                let buffer = uaccess::read_vec(vector.iov_base as u64, length, usize::MAX)?;
                let n = entry.file.write(&buffer)?;
                total += n;
                if n < length {
                    break;
                }
            }
            Ok(total)
        })();
        match result {
            Ok(total) => total as i64,
            Err(error) => error.to_errno(),
        }
    };
    if written >= 0 && flags & (RWF_DSYNC | RWF_SYNC) != 0 {
        if let Ok(entry) = super::get_open_file(fd)
            && let Err(error) = entry.file.inode.sync()
        {
            return error.to_errno();
        }
    }
    written
}

/// Mode 0 preallocates by zero-writing any hole inside the range; punch and
/// collapse modes are refused instead of silently keeping the old data.
pub fn fallocate(fd: i32, mode: u32, offset: i64, length: i64) -> i64 {
    const FALLOC_FL_KEEP_SIZE: u32 = 1;
    if offset < 0 || length <= 0 {
        return -abi::EINVAL;
    }
    if mode & !FALLOC_FL_KEEP_SIZE != 0 {
        return -abi::EOPNOTSUPP;
    }
    status((|| {
        let entry = super::get_open_file(fd)?;
        if !entry.file.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        let meta = entry.file.inode.metadata()?;
        if meta.kind != InodeKind::Regular {
            return Err(VfsError::IllegalSeek);
        }
        let end = (offset as u64)
            .checked_add(length as u64)
            .ok_or(VfsError::NoSpace)?;
        if end > meta.size && mode & FALLOC_FL_KEEP_SIZE == 0 {
            entry.file.truncate(end)?;
        }
        // vfs_fallocate(): fsnotify_modify() on success.
        entry.file.fsnotify(crate::ipc::inotify::IN_MODIFY);
        Ok(())
    })())
}

const POSIX_FADV_NORMAL: i32 = 0;
const POSIX_FADV_RANDOM: i32 = 1;
const POSIX_FADV_SEQUENTIAL: i32 = 2;
const POSIX_FADV_WILLNEED: i32 = 3;
const POSIX_FADV_DONTNEED: i32 = 4;
const POSIX_FADV_NOREUSE: i32 = 5;
/// Upper bound on bytes one WILLNEED request pulls into the page cache, so
/// a "whole file" hint on a huge file cannot monopolise the caller.
const FADVISE_WILLNEED_MAX: u64 = 16 << 20;

/// The `struct file` a read-ahead hint applies to: `fdget()` refuses
/// O_PATH descriptors just like a closed one.
fn advice_file(fd: i32) -> Result<FdEntry, VfsError> {
    let entry = super::get_open_file(fd)?;
    if entry.file.flags() & abi::O_PATH != 0 {
        return Err(VfsError::BadFileDescriptor);
    }
    Ok(entry)
}

/// Linux `generic_fadvise()` for SpaceKernel files.
///
/// FIFOs are `ESPIPE`; a negative length or unknown advice is `EINVAL`.
/// Only regular files sit in the unified page cache, so only they act on
/// the hint: WILLNEED reads `[offset, offset + len)` (len 0 = to EOF,
/// bounded by `FADVISE_WILLNEED_MAX`) through the file's own read path,
/// which populates the page cache like `force_page_cache_readahead()`.
/// Every other file behaves like Linux's `noop_backing_dev_info` case: the
/// advice is validated and then ignored. NORMAL/RANDOM/SEQUENTIAL/NOREUSE
/// tune per-file readahead state SpaceKernel does not keep, and DONTNEED
/// only ever drops clean, unmapped pages, which the LRU reclaims anyway;
/// all are accepted without side effects, as hints are allowed to be.
fn vfs_fadvise(entry: &FdEntry, offset: i64, len: i64, advice: i32) -> Result<(), VfsError> {
    let meta = entry.file.inode.metadata()?;
    if meta.kind == InodeKind::Fifo {
        return Err(VfsError::IllegalSeek);
    }
    if len < 0 {
        return Err(VfsError::InvalidArgument);
    }
    if !matches!(
        advice,
        POSIX_FADV_NORMAL
            | POSIX_FADV_RANDOM
            | POSIX_FADV_SEQUENTIAL
            | POSIX_FADV_WILLNEED
            | POSIX_FADV_DONTNEED
            | POSIX_FADV_NOREUSE
    ) {
        return Err(VfsError::InvalidArgument);
    }
    if advice != POSIX_FADV_WILLNEED || meta.kind != InodeKind::Regular || offset < 0 {
        return Ok(());
    }
    let start = offset as u64;
    if start >= meta.size || !entry.file.can_read() {
        return Ok(());
    }
    let end = if len == 0 {
        meta.size
    } else {
        start.saturating_add(len as u64).min(meta.size)
    };
    let end = end.min(start.saturating_add(FADVISE_WILLNEED_MAX));
    let mut buffer = vec![0u8; 64 * 1024];
    let mut position = start;
    while position < end {
        let chunk = ((end - position) as usize).min(buffer.len());
        match entry.file.pread(position, &mut buffer[..chunk]) {
            Ok(0) => break,
            Ok(read) => position += read as u64,
            // Read-ahead is best effort: an I/O error surfaces on the real read.
            Err(_) => break,
        }
    }
    Ok(())
}

/// fadvise64(2) / fadvise64_64: `ksys_fadvise64_64()`.
pub fn fadvise64(fd: i32, offset: i64, len: i64, advice: i32) -> i64 {
    status((|| vfs_fadvise(&advice_file(fd)?, offset, len, advice))())
}

/// readahead(2): `ksys_readahead()`. The descriptor must be open for
/// reading, and only regular files and block devices support read-ahead.
pub fn readahead(fd: i32, offset: i64, count: usize) -> i64 {
    status((|| {
        let entry = advice_file(fd)?;
        if !entry.file.can_read() {
            return Err(VfsError::BadFileDescriptor);
        }
        let kind = entry.file.inode.metadata()?.kind;
        if !matches!(kind, InodeKind::Regular | InodeKind::BlockDevice) {
            return Err(VfsError::InvalidArgument);
        }
        // `count` is a size_t passed to vfs_fadvise() as loff_t, so a huge
        // count turns negative and fails there with EINVAL, as on Linux.
        vfs_fadvise(&entry, offset, count as i64, POSIX_FADV_WILLNEED)
    })())
}

pub fn statx(dirfd: i32, pointer: u64, flags: u32, _mask: u32, buffer: u64) -> i64 {
    const AT_EMPTY_PATH: u32 = 0x1000;
    const STATX_BASIC_STATS: u32 = 0x7FF;
    const STATX_MNT_ID: u32 = 0x1000;
    const STATX_MNT_ID_UNIQUE: u32 = 0x4000;
    const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
    status((|| {
        let path = if pointer == 0 {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(VfsError::Fault);
            }
            String::new()
        } else {
            uaccess::string(pointer, 4096)?
        };
        let (inode, abs_path) = if path.is_empty() {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(VfsError::NotFound);
            }
            let entry = super::get_open_file(dirfd)?;
            (entry.file.inode.clone(), entry.file.abs_path.clone())
        } else {
            let full = vfs::resolve_at_path(dirfd, &path)?;
            vfs::lookup_abs(&full, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?
        };
        let mut meta = inode.metadata()?;
        let mount_info = vfs::find_mount(&abs_path).ok();
        let (mnt_id, is_mount_root) = if let Some((mount, subpath)) = &mount_info {
            if meta.dev == 1 {
                meta.dev = vfs::mount_dev_id(mount);
            }
            (mount.id, subpath.is_empty())
        } else {
            (0, false)
        };
        let stat = abi::LinuxStat::from(meta);
        let mut raw = [0u8; 256];
        let stx_mask = STATX_BASIC_STATS
            | if mnt_id != 0 {
                STATX_MNT_ID | STATX_MNT_ID_UNIQUE
            } else {
                0
            };
        raw[0..4].copy_from_slice(&stx_mask.to_le_bytes());
        raw[4..8].copy_from_slice(&(meta.blksize as u32).to_le_bytes());
        let attrs = if is_mount_root {
            STATX_ATTR_MOUNT_ROOT
        } else {
            0
        };
        raw[8..16].copy_from_slice(&attrs.to_le_bytes());
        raw[16..20].copy_from_slice(&meta.nlink.max(1).to_le_bytes());
        raw[20..24].copy_from_slice(&sched::ns::uid_to_user(meta.uid).to_le_bytes());
        raw[24..28].copy_from_slice(&sched::ns::gid_to_user(meta.gid).to_le_bytes());
        raw[28..30].copy_from_slice(&(stat.st_mode as u16).to_le_bytes());
        raw[32..40].copy_from_slice(&meta.ino.to_le_bytes());
        raw[40..48].copy_from_slice(&meta.size.to_le_bytes());
        raw[48..56].copy_from_slice(&meta.blocks.to_le_bytes());
        raw[56..64].copy_from_slice(&STATX_ATTR_MOUNT_ROOT.to_le_bytes());
        let mut put_time = |offset: usize, seconds: i64, nanos: i64| {
            raw[offset..offset + 8].copy_from_slice(&seconds.to_le_bytes());
            raw[offset + 8..offset + 12].copy_from_slice(&(nanos as u32).to_le_bytes());
        };
        put_time(64, meta.atime, meta.atime_nsec);
        put_time(96, meta.ctime, meta.ctime_nsec);
        put_time(112, meta.mtime, meta.mtime_nsec);
        raw[128..132].copy_from_slice(&(abi::major(meta.rdev) as u32).to_le_bytes());
        raw[132..136].copy_from_slice(&(abi::minor(meta.rdev) as u32).to_le_bytes());
        raw[136..140].copy_from_slice(&(abi::major(meta.dev) as u32).to_le_bytes());
        raw[140..144].copy_from_slice(&(abi::minor(meta.dev) as u32).to_le_bytes());
        raw[144..152].copy_from_slice(&mnt_id.to_le_bytes());
        uaccess::write(buffer, &raw)
    })())
}

pub fn close_range(first: u32, last: u32, flags: u32) -> i64 {
    const CLOSE_RANGE_CLOEXEC: u32 = 4;
    const CLOSE_RANGE_UNSHARE: u32 = 2;
    if flags & !(CLOSE_RANGE_CLOEXEC | CLOSE_RANGE_UNSHARE) != 0 || first > last {
        return -abi::EINVAL;
    }
    let table = vfs::current_fd_table();
    let mut closed = Vec::new();
    let mut table = table.write();
    // Nothing at or above the table's high-water mark can be open.
    let end = (last as usize).saturating_add(1).min(table.len());
    for fd in first as usize..end {
        if table.get(fd).is_none() {
            continue;
        }
        if flags & CLOSE_RANGE_CLOEXEC != 0 {
            let _ = table.set_cloexec(fd, true);
        } else {
            closed.extend(table.close(fd));
        }
    }
    drop(table);
    0
}

pub fn capget(header: u64, data: u64) -> i64 {
    crate::sched::cap::sys_capget(header, data)
}

pub fn capset(header: u64, data: u64) -> i64 {
    crate::sched::cap::sys_capset(header, data)
}

pub fn personality(persona: u64) -> i64 {
    const PER_LINUX: u64 = 0;
    if persona != 0xFFFF_FFFF && persona & 0xFF != PER_LINUX {
        return -abi::EINVAL;
    }
    PER_LINUX as i64
}

/// Without lazily-switched memory contexts every kernel entry is already a full
/// barrier, but the commands still need a real IPI-free ordering point.
pub fn membarrier(command: u32, flags: u32) -> i64 {
    const GLOBAL: u32 = 1;
    const PRIVATE: u32 = 8;
    const REGISTER: u32 = 16;
    const GET_REGISTRATIONS: u32 = 512;
    if flags != 0 {
        return -abi::EINVAL;
    }
    if command == 0 {
        return i64::from(GLOBAL | PRIVATE | REGISTER | GET_REGISTRATIONS);
    }
    let space = match uaccess::current_space() {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    match command {
        GET_REGISTRATIONS => {
            if space.lock().private_barrier {
                REGISTER as i64
            } else {
                0
            }
        }
        REGISTER => {
            space.lock().private_barrier = true;
            0
        }
        PRIVATE if !space.lock().private_barrier => -abi::EPERM,
        GLOBAL | PRIVATE => {
            if sched::memory_barrier() {
                0
            } else {
                -abi::EAGAIN
            }
        }
        _ => -abi::EINVAL,
    }
}

// ------------------------------------------------------------------- xattrs

fn lookup_xattr_inode(
    path_ptr: u64,
    follow: bool,
) -> Result<(alloc::sync::Arc<dyn vfs::Inode>, alloc::string::String), VfsError> {
    let path = uaccess::string(path_ptr, 4096)?;
    let full = vfs::resolve_at_path(abi::AT_FDCWD, &path)?;
    vfs::lookup_abs(&full, follow)
}

/// `fsnotify_xattr()`: a changed extended attribute reports `IN_ATTRIB`.
fn xattr_changed(inode: &alloc::sync::Arc<dyn vfs::Inode>, path: &str) {
    crate::ipc::inotify::notify_inode(path, crate::ipc::inotify::IN_ATTRIB, &**inode);
}

fn setxattr_on_inode(
    inode: &alloc::sync::Arc<dyn vfs::Inode>,
    path: &str,
    name_ptr: u64,
    value_ptr: u64,
    size: u64,
    flags: u32,
) -> Result<(), VfsError> {
    let name = uaccess::string(name_ptr, 256)?;
    if name.is_empty() || size > 65536 {
        return Err(VfsError::InvalidArgument);
    }
    let value = if size == 0 {
        alloc::vec::Vec::new()
    } else {
        uaccess::read_vec(value_ptr, size as usize, 65536)?
    };
    vfs::permission::setxattr(&**inode, &name, &value, flags)?;
    xattr_changed(inode, path);
    Ok(())
}

fn getxattr_on_inode(
    inode: &alloc::sync::Arc<dyn vfs::Inode>,
    name_ptr: u64,
    value_ptr: u64,
    size: u64,
) -> Result<usize, VfsError> {
    let name = uaccess::string(name_ptr, 256)?;
    if name.is_empty() {
        return Err(VfsError::InvalidArgument);
    }
    let value = vfs::permission::getxattr(&**inode, &name)?;
    if size == 0 {
        return Ok(value.len());
    }
    if (size as usize) < value.len() {
        return Err(VfsError::Range);
    }
    uaccess::write(value_ptr, &value)?;
    Ok(value.len())
}

fn listxattr_on_inode(
    inode: &alloc::sync::Arc<dyn vfs::Inode>,
    list_ptr: u64,
    size: u64,
) -> Result<usize, VfsError> {
    let names = vfs::permission::listxattr(&**inode)?;
    let mut flat = alloc::vec::Vec::new();
    for name in names {
        flat.extend_from_slice(name.as_bytes());
        flat.push(0);
    }
    if size == 0 {
        return Ok(flat.len());
    }
    if (size as usize) < flat.len() {
        return Err(VfsError::Range);
    }
    uaccess::write(list_ptr, &flat)?;
    Ok(flat.len())
}

fn removexattr_on_inode(
    inode: &alloc::sync::Arc<dyn vfs::Inode>,
    path: &str,
    name_ptr: u64,
) -> Result<(), VfsError> {
    let name = uaccess::string(name_ptr, 256)?;
    if name.is_empty() {
        return Err(VfsError::InvalidArgument);
    }
    vfs::permission::removexattr(&**inode, &name)?;
    xattr_changed(inode, path);
    Ok(())
}

pub fn setxattr(path: u64, name: u64, value: u64, size: u64, flags: u32, follow: bool) -> i64 {
    status((|| {
        let (inode, path) = lookup_xattr_inode(path, follow)?;
        setxattr_on_inode(&inode, &path, name, value, size, flags)
    })())
}

pub fn fsetxattr(fd: i32, name: u64, value: u64, size: u64, flags: u32) -> i64 {
    status((|| {
        let file = super::get_open_file(fd)?;
        setxattr_on_inode(
            &file.file.inode,
            &file.file.abs_path,
            name,
            value,
            size,
            flags,
        )
    })())
}

pub fn getxattr(path: u64, name: u64, value: u64, size: u64, follow: bool) -> i64 {
    match (|| {
        let (inode, _) = lookup_xattr_inode(path, follow)?;
        getxattr_on_inode(&inode, name, value, size)
    })() {
        Ok(n) => n as i64,
        Err(e) => e.to_errno(),
    }
}

pub fn fgetxattr(fd: i32, name: u64, value: u64, size: u64) -> i64 {
    match (|| {
        let file = super::get_open_file(fd)?;
        getxattr_on_inode(&file.file.inode, name, value, size)
    })() {
        Ok(n) => n as i64,
        Err(e) => e.to_errno(),
    }
}

pub fn listxattr(path: u64, list: u64, size: u64, follow: bool) -> i64 {
    match (|| {
        let (inode, _) = lookup_xattr_inode(path, follow)?;
        listxattr_on_inode(&inode, list, size)
    })() {
        Ok(n) => n as i64,
        Err(e) => e.to_errno(),
    }
}

pub fn flistxattr(fd: i32, list: u64, size: u64) -> i64 {
    match (|| {
        let file = super::get_open_file(fd)?;
        listxattr_on_inode(&file.file.inode, list, size)
    })() {
        Ok(n) => n as i64,
        Err(e) => e.to_errno(),
    }
}

pub fn removexattr(path: u64, name: u64, follow: bool) -> i64 {
    status((|| {
        let (inode, path) = lookup_xattr_inode(path, follow)?;
        removexattr_on_inode(&inode, &path, name)
    })())
}

pub fn fremovexattr(fd: i32, name: u64) -> i64 {
    status((|| {
        let file = super::get_open_file(fd)?;
        removexattr_on_inode(&file.file.inode, &file.file.abs_path, name)
    })())
}

// ------------------------------------------------------------------ select

const FD_SETSIZE: usize = 1024;

struct PollSlot {
    fd: i32,
    read: bool,
    write: bool,
    except: bool,
}

fn select_core(
    nfds: i32,
    read_set: u64,
    write_set: u64,
    except_set: u64,
    deadline: Option<u64>,
) -> Result<(i64, u64), VfsError> {
    if nfds < 0 {
        return Err(VfsError::InvalidArgument);
    }
    let nfds = (nfds as usize).min(FD_SETSIZE);
    let bytes = nfds.div_ceil(64) * 8;
    let load = |pointer: u64| -> Result<Vec<u8>, VfsError> {
        if pointer == 0 {
            Ok(vec![0; bytes])
        } else {
            uaccess::read_vec(pointer, bytes, 128)
        }
    };
    let read_bits = load(read_set)?;
    let write_bits = load(write_set)?;
    let except_bits = load(except_set)?;
    let test = |map: &[u8], fd: usize| map[fd / 8] & (1 << (fd % 8)) != 0;
    let mut slots = Vec::new();
    for fd in 0..nfds {
        let (read, write, except) = (
            test(&read_bits, fd),
            test(&write_bits, fd),
            test(&except_bits, fd),
        );
        if read || write || except {
            slots.push(PollSlot {
                fd: fd as i32,
                read,
                write,
                except,
            });
        }
    }
    let mut wait = crate::ipc::pollwait::PollWait::new();
    loop {
        if wait.registered() {
            let mut sources = crate::ipc::pollwait::PollSources::new();
            if let Some(deadline) = deadline {
                sources.expire_at(deadline);
            }
            let table = vfs::current_fd_table();
            let table = table.read();
            for slot in &slots {
                if let Some(entry) = table.get(slot.fd as usize) {
                    entry.file.inode.poll_sources(&mut sources);
                }
            }
            drop(table);
            wait.arm(&sources);
        }
        let mut out_read = vec![0u8; bytes];
        let mut out_write = vec![0u8; bytes];
        let mut out_except = vec![0u8; bytes];
        let mut ready = 0;
        for slot in &slots {
            let table = vfs::current_fd_table();
            let events = match table.read().get(slot.fd as usize) {
                Some(FdEntry { file, .. }) => file.inode.poll(),
                None => return Err(VfsError::BadFileDescriptor),
            };
            const POLLIN: u32 = 1;
            const POLLPRI: u32 = 2;
            const POLLOUT: u32 = 4;
            const POLLERR: u32 = 8;
            const POLLHUP: u32 = 16;
            let fd = slot.fd as usize;
            if slot.read && events & (POLLIN | POLLHUP | POLLERR) != 0 {
                out_read[fd / 8] |= 1 << (fd % 8);
                ready += 1;
            }
            if slot.write && events & (POLLOUT | POLLERR) != 0 {
                out_write[fd / 8] |= 1 << (fd % 8);
                ready += 1;
            }
            if slot.except && events & POLLPRI != 0 {
                out_except[fd / 8] |= 1 << (fd % 8);
                ready += 1;
            }
        }
        let now = crate::time::uptime_micros();
        let expired = deadline.is_some_and(|deadline| now >= deadline);
        if ready != 0 || expired {
            if read_set != 0 {
                uaccess::write(read_set, &out_read)?;
            }
            if write_set != 0 {
                uaccess::write(write_set, &out_write)?;
            }
            if except_set != 0 {
                uaccess::write(except_set, &out_except)?;
            }
            let left = deadline.map_or(0, |deadline| deadline.saturating_sub(now));
            return Ok((ready, left));
        }
        if crate::signal::pending_for_current() {
            return Err(VfsError::Interrupted);
        }
        wait.sleep();
    }
}

pub fn select(nfds: i32, read_set: u64, write_set: u64, except_set: u64, timeout: u64) -> i64 {
    let deadline = if timeout == 0 {
        None
    } else {
        let value: [i64; 2] = match uaccess::read_value(timeout) {
            Ok(value) => value,
            Err(error) => return error.to_errno(),
        };
        if value[0] < 0 || !(0..1_000_000).contains(&value[1]) {
            return -abi::EINVAL;
        }
        Some(
            crate::time::uptime_micros()
                .saturating_add((value[0] as u64).saturating_mul(1_000_000))
                .saturating_add(value[1] as u64),
        )
    };
    match select_core(nfds, read_set, write_set, except_set, deadline) {
        Ok((ready, left)) => {
            if timeout != 0 {
                let _ = uaccess::write_value(timeout, &[left / 1_000_000, left % 1_000_000]);
            }
            ready
        }
        Err(error) => error.to_errno(),
    }
}

pub fn pselect6(
    nfds: i32,
    read_set: u64,
    write_set: u64,
    except_set: u64,
    timeout: u64,
    signal_info: u64,
) -> i64 {
    let deadline = if timeout == 0 {
        None
    } else {
        let value: [i64; 2] = match uaccess::read_value(timeout) {
            Ok(value) => value,
            Err(error) => return error.to_errno(),
        };
        if value[0] < 0 || !(0..1_000_000_000).contains(&value[1]) {
            return -abi::EINVAL;
        }
        Some(
            crate::time::uptime_micros()
                .saturating_add((value[0] as u64).saturating_mul(1_000_000))
                .saturating_add((value[1] as u64).div_ceil(1000)),
        )
    };
    if signal_info != 0 {
        // pselect6 packs { const sigset_t *set; size_t size; } for six-argument ABIs.
        let info: [u64; 2] = match uaccess::read_value(signal_info) {
            Ok(info) => info,
            Err(error) => return error.to_errno(),
        };
        if info[0] != 0 {
            if info[1] != 8 {
                return -abi::EINVAL;
            }
            match uaccess::read_value::<u64>(info[0]) {
                Ok(mask) => crate::signal::install_wait_mask(mask),
                Err(error) => return error.to_errno(),
            }
        }
    }
    match select_core(nfds, read_set, write_set, except_set, deadline) {
        Ok((ready, left)) => {
            if timeout != 0 {
                let _ = uaccess::write_value(timeout, &[left / 1_000_000, left % 1_000_000 * 1000]);
            }
            ready
        }
        Err(error) => error.to_errno(),
    }
}

// -------------------------------------------------------------------- futex

pub fn set_robust_list(head: u64, length: u64) -> i64 {
    if length != 24 {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    task.set_robust_list(head);
    0
}

pub fn get_robust_list(pid: u64, head: u64, length: u64) -> i64 {
    let task = if pid == 0 {
        sched::current()
    } else {
        sched::find_by_ltid(pid)
    };
    let Some(task) = task else {
        return -abi::ESRCH;
    };
    if let Err(error) = uaccess::write_value(head, &task.robust_list()) {
        return error.to_errno();
    }
    status(uaccess::write_value(length, &24u64))
}

// ----------------------------------------------------------------- reboot

pub fn reboot(magic1: u32, magic2: u32, command: u32) -> i64 {
    const MAGIC1: u32 = 0xFEE1_DEAD;
    const CMD_RESTART: u32 = 0x0123_4567;
    const CMD_HALT: u32 = 0xCDEF_0123;
    const CMD_POWER_OFF: u32 = 0x4321_FEDC;
    const CMD_CAD_ON: u32 = 0x89AB_CDEF;
    const CMD_CAD_OFF: u32 = 0;
    if magic1 != MAGIC1 || !matches!(magic2, 672274793 | 85072278 | 369367448 | 537993216) {
        return -abi::EINVAL;
    }
    if sched::current().is_some_and(|task| task.credentials().euid != 0) {
        return -abi::EPERM;
    }
    match command {
        CMD_CAD_ON | CMD_CAD_OFF => 0,
        CMD_RESTART | CMD_HALT | CMD_POWER_OFF => {
            vfs::sync_all();
            crate::kinfo!("reboot: filesystems synced, command {:#x}", command);
            crate::arch::system_reset(command == CMD_RESTART)
        }
        _ => -abi::EINVAL,
    }
}

/// Linux *xattrat(2). Only get/set take an extensible struct xattr_args.
pub fn xattrat(nr: u64, args: [u64; 6]) -> i64 {
    use super::numbers::{SYS_LISTXATTRAT, SYS_REMOVEXATTRAT, SYS_SETXATTRAT};
    let [fd, path, flags, name, ptr, len] = args;
    let result = (|| -> Result<usize, VfsError> {
        let flags = flags as u32;
        if flags & !(abi::AT_EMPTY_PATH | abi::AT_SYMLINK_NOFOLLOW) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, resolved) = super::fsops::resolve(
            fd as i32,
            path,
            flags & abi::AT_EMPTY_PATH != 0,
            flags & abi::AT_SYMLINK_NOFOLLOW == 0,
        )?;
        if nr == SYS_LISTXATTRAT {
            return listxattr_on_inode(&inode, name, ptr);
        }
        if nr == SYS_REMOVEXATTRAT {
            return removexattr_on_inode(&inode, &resolved, name).map(|_| 0);
        }
        if len < 16 {
            return Err(VfsError::InvalidArgument);
        }
        if len > 4096 {
            return Err(VfsError::TooBig);
        }
        let bytes = uaccess::read_vec(ptr, len as usize, 4096)?;
        if bytes[16..].iter().any(|b| *b != 0) {
            return Err(VfsError::TooBig);
        }
        let value = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        let size = u32::from_ne_bytes(bytes[8..12].try_into().unwrap()) as u64;
        let mode = u32::from_ne_bytes(bytes[12..16].try_into().unwrap());
        if nr == SYS_SETXATTRAT {
            if mode & !3 != 0 {
                return Err(VfsError::InvalidArgument);
            }
            setxattr_on_inode(&inode, &resolved, name, value, size, mode).map(|_| 0)
        } else if mode != 0 {
            Err(VfsError::InvalidArgument)
        } else {
            getxattr_on_inode(&inode, name, value, size)
        }
    })();
    result.map_or_else(|e| e.to_errno(), |n| n as i64)
}

// Linux F_OFD_* byte range locks. The owner is the open description, so
// dup and fork share it. flock(2) locks use a separate conflict domain.
#[derive(Clone, Copy)]
struct RangeLock {
    owner: u64,
    start: u64,
    end: u64, // exclusive, u64::MAX denotes through EOF
    write: bool,
}

static RECORD_LOCKS: SpinLock<BTreeMap<(u64, u64), Vec<RangeLock>>> =
    SpinLock::new(BTreeMap::new());

pub fn record_lock(entry: &FdEntry, cmd: u32, arg: u64) -> i64 {
    let process = cmd < 36;
    let cmd = if process { cmd + 31 } else { cmd };
    status((|| {
        let mut data = uaccess::read_vec(arg, 32, 32)?;
        let kind = u16::from_ne_bytes(data[0..2].try_into().unwrap());
        let whence = u16::from_ne_bytes(data[2..4].try_into().unwrap());
        let start = i64::from_ne_bytes(data[8..16].try_into().unwrap());
        let len = i64::from_ne_bytes(data[16..24].try_into().unwrap());
        if (!process && data[24..28] != [0; 4]) || kind > 2 || (cmd == 36 && kind == 2) {
            return Err(VfsError::InvalidArgument);
        }
        let file = &entry.file;
        if cmd != 36 && ((kind == 0 && !file.can_read()) || (kind == 1 && !file.can_write())) {
            return Err(VfsError::BadFileDescriptor);
        }
        let meta = file.inode.metadata()?;
        let base = match whence {
            0 => 0,
            1 => file.offset(),
            2 => meta.size,
            _ => return Err(VfsError::InvalidArgument),
        };
        let left = i128::from(base) + i128::from(start);
        let right = left + i128::from(len);
        if left.min(right) < 0 {
            return Err(VfsError::InvalidArgument);
        }
        if left.max(right) > i128::from(i64::MAX) + 1 {
            return Err(VfsError::Overflow);
        }
        let start = left.min(right) as u64;
        let end = if len == 0 {
            u64::MAX
        } else {
            left.max(right) as u64
        };
        // OpenFile pointers are aligned. Odd keys identify process owners.
        let owner = if process {
            (u64::from(crate::signal::current_pid()) << 1) | 1
        } else {
            alloc::sync::Arc::as_ptr(file) as u64
        };
        let key = (meta.dev, meta.ino);
        let overlaps = |l: &RangeLock| l.start < end && start < l.end;
        loop {
            let seen = FLOCK_GENERATION.load(core::sync::atomic::Ordering::Acquire);
            let mut table = RECORD_LOCKS.lock();
            let conflict = table.get(&key).and_then(|locks| {
                locks
                    .iter()
                    .find(|l| l.owner != owner && overlaps(l) && (kind == 1 || l.write))
                    .copied()
            });
            if cmd == 36 {
                drop(table);
                if let Some(lock) = conflict {
                    data[..2].copy_from_slice(&(lock.write as u16).to_ne_bytes());
                    data[2..4].fill(0);
                    data[8..16].copy_from_slice(&lock.start.to_ne_bytes());
                    let size = if lock.end == u64::MAX {
                        0
                    } else {
                        lock.end - lock.start
                    };
                    data[16..24].copy_from_slice(&size.to_ne_bytes());
                    let pid = if lock.owner & 1 != 0 {
                        (lock.owner >> 1) as i32
                    } else {
                        -1
                    };
                    data[24..28].copy_from_slice(&pid.to_ne_bytes());
                } else {
                    data[..2].copy_from_slice(&2u16.to_ne_bytes());
                }
                return uaccess::write(arg, &data);
            }
            if kind == 2 || conflict.is_none() {
                let locks = table.entry(key).or_default();
                let mut next = Vec::new();
                for l in locks.drain(..) {
                    if l.owner != owner || !overlaps(&l) {
                        next.push(l);
                        continue;
                    }
                    if l.start < start {
                        next.push(RangeLock { end: start, ..l });
                    }
                    if l.end > end {
                        next.push(RangeLock { start: end, ..l });
                    }
                }
                if kind != 2 {
                    next.push(RangeLock {
                        owner,
                        start,
                        end,
                        write: kind == 1,
                    });
                    if !process {
                        file.track_flock(key);
                    }
                }
                next.sort_unstable_by_key(|l| l.start);
                if next.is_empty() {
                    table.remove(&key);
                } else {
                    *locks = next;
                }
                drop(table);
                flock_changed();
                return Ok(());
            }
            drop(table);
            if cmd == 37 {
                return Err(VfsError::WouldBlock);
            }
            if FLOCK_WAIT.wait_interruptible(|| {
                FLOCK_GENERATION.load(core::sync::atomic::Ordering::Acquire) != seen
            }) == sched::WaitResult::Interrupted
            {
                return Err(VfsError::Interrupted);
            }
        }
    })())
}

pub fn has_record_locks() -> bool {
    !RECORD_LOCKS.lock().is_empty()
}

pub fn release_process_locks(pid: u64, key: Option<(u64, u64)>) {
    let mut changed = false;
    RECORD_LOCKS.lock().retain(|k, locks| {
        if key.is_none_or(|key| key == *k) {
            let n = locks.len();
            locks.retain(|l| l.owner != ((pid << 1) | 1));
            changed |= locks.len() != n;
        }
        !locks.is_empty()
    });
    if changed {
        flock_changed();
    }
}

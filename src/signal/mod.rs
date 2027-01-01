/*
 *
 *       src/signal/mod.rs
 *       Linux POSIX signal state, queues, delivery and system calls
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Process-directed and thread-directed signal state.  Dispositions live in a
//! `SignalState` shared by CLONE_SIGHAND threads; the pending queue, blocked mask
//! and alternate stack are per thread.  Standard signals coalesce, real-time
//! signals queue in order.
//!
//! Delivery happens at the two user-return boundaries that have a complete
//! register frame: syscall exit and the timer interrupt stub.  The handler is
//! entered by rewriting that frame, and `rt_sigreturn` restores it.

use crate::{
    arch::TrapFrame,
    sched,
    sync::SpinLock,
    user::uaccess,
    vfs::{VfsError, abi},
};
use alloc::vec::Vec;

pub const SIGHUP: u32 = 1;
pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGILL: u32 = 4;
pub const SIGTRAP: u32 = 5;
pub const SIGABRT: u32 = 6;
pub const SIGBUS: u32 = 7;
pub const SIGFPE: u32 = 8;
pub const SIGKILL: u32 = 9;
pub const SIGUSR1: u32 = 10;
pub const SIGSEGV: u32 = 11;
pub const SIGUSR2: u32 = 12;
pub const SIGPIPE: u32 = 13;
pub const SIGALRM: u32 = 14;
pub const SIGTERM: u32 = 15;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;
pub const SIGTSTP: u32 = 20;
pub const SIGTTIN: u32 = 21;
pub const SIGTTOU: u32 = 22;
pub const SIGWINCH: u32 = 28;
pub const SIGSYS: u32 = 31;
pub const SIGRTMIN: u32 = 32;
pub const SIGRTMAX: u32 = 64;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

pub const SA_NOCLDSTOP: u64 = 1;
pub const SA_NOCLDWAIT: u64 = 2;
pub const SA_SIGINFO: u64 = 4;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_KNOWN: u64 = SA_NOCLDSTOP
    | SA_NOCLDWAIT
    | SA_SIGINFO
    | SA_ONSTACK
    | SA_RESTART
    | SA_NODEFER
    | SA_RESETHAND
    | SA_RESTORER;

pub const SS_ONSTACK: u32 = 1;
pub const SS_DISABLE: u32 = 2;
pub const MINSIGSTKSZ: u64 = 2048;

pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
/// `si_code` of the SIGSYS from a seccomp filter.
pub const SYS_SECCOMP: i32 = 1;
pub const SI_TIMER: i32 = -2;
pub const SI_TKILL: i32 = -6;

const SIG_BLOCK: u64 = 0;
const SIG_UNBLOCK: u64 = 1;
const SIG_SETMASK: u64 = 2;

const SIGSET_SIZE: u64 = 8;
pub const SIGKILL_MASK: u64 = 1 << (SIGKILL - 1);
pub const SIGSTOP_MASK: u64 = 1 << (SIGSTOP - 1);

#[derive(Clone, Copy, Debug)]
pub struct Signal {
    pub(crate) timer_seq: u64,
    pub number: u32,
    pub code: i32,
    pub pid: u32,
    pub uid: u32,
    pub value: u64,
}

impl Signal {
    /// kill(2) and friends: Linux `prepare_kill_siginfo()` records the sender's
    /// tgid and real uid with `si_code = SI_USER`.
    pub fn user(number: u32, sender: u32) -> Self {
        Self {
            number,
            code: SI_USER,
            timer_seq: 0,
            pid: sender,
            uid: current_uid(),
            value: 0,
        }
    }

    /// tkill(2)/tgkill(2): Linux `do_tkill()` builds the same siginfo as
    /// kill(2) but with `si_code = SI_TKILL`. glibc relies on this: its
    /// SIGSETXID and SIGCANCEL handlers ignore any signal whose `si_code` is
    /// not `SI_TKILL` or whose `si_pid` is not the own process, so setuid()
    /// family calls in threaded programs (Xorg) would otherwise wait forever.
    pub fn tkill(number: u32, sender: u32) -> Self {
        Self {
            code: SI_TKILL,
            ..Self::user(number, sender)
        }
    }

    pub fn kernel(number: u32) -> Self {
        Self {
            number,
            code: SI_KERNEL,
            timer_seq: 0,
            pid: 0,
            uid: 0,
            value: 0,
        }
    }

    pub fn fault(number: u32, code: i32, addr: u64) -> Self {
        Self {
            number,
            code,
            timer_seq: 0,
            pid: 0,
            uid: 0,
            value: addr,
        }
    }

    /// A call that a seccomp filter refused: its number, the address after it
    /// and the 16 bits of data that the filter returned.
    fn seccomp(syscall: u32, ip: u64, data: u32) -> Self {
        Self {
            number: SIGSYS,
            code: SYS_SECCOMP,
            timer_seq: 0,
            pid: syscall,
            uid: data,
            value: ip,
        }
    }

    fn is_seccomp(&self) -> bool {
        self.number == SIGSYS && self.code == SYS_SECCOMP
    }

    /// POSIX interval timer expiration (`si_code = SI_TIMER`). On 64-bit Linux
    /// `_sifields._timer` places `si_tid` at 16, `si_overrun` at 20, and
    /// `si_sigval` at 24, matching `pid`, `uid`, and `value` in `write_siginfo`.
    pub fn timer(number: u32, timer_id: i32, timer_seq: u64, value: u64) -> Self {
        Self {
            timer_seq,
            number,
            code: SI_TIMER,
            pid: timer_id as u32,
            uid: 0,
            value,
        }
    }
}

/// A synchronous hardware fault raised by the current thread.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    pub number: u32,
    pub si_code: i32,
    pub address: u64,
    /// CR2, trap number and error code for `sigcontext`.
    #[cfg(target_arch = "x86_64")]
    pub trap: [u64; 3],
}

/// `si_code` of a page fault the address space refused: SEGV_ACCERR when the
/// address is mapped with other permissions, else SEGV_MAPERR.
pub fn segv_code(address: u64) -> i32 {
    let mapped =
        uaccess::current_space().is_ok_and(|space| space.lock().range_mapped(address & !4095, 1));
    if mapped { 2 } else { 1 }
}

#[derive(Clone, Copy, Debug)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl SigAction {
    pub const fn default() -> Self {
        Self {
            handler: SIG_DFL,
            flags: 0,
            restorer: 0,
            mask: 0,
        }
    }
}

/// `struct sighand_struct`: dispositions and the process-wide pending queue.
pub struct SignalState {
    actions: SpinLock<[SigAction; 65]>,
    shared: SpinLock<Vec<Signal>>,
    // Linux's signal->group_exec_task: while an exec is de-threading, a fatal
    // signal makes the receiving sibling exit itself instead of zapping the
    // whole group.
    exec_leader: SpinLock<Option<u64>>,
    /// Linux `signal->group_exit_code` with `SIGNAL_GROUP_EXIT`: set by the
    /// first exit_group(2) or fatal signal in the thread group; every thread
    /// then exits with it, so wait(2) reports why the process ended instead
    /// of the SIGKILL used internally to stop the other threads.
    group_exit: SpinLock<Option<i32>>,
    /// Bumped whenever a child of this process exits, stops or continues;
    /// wait4/waitid sleep on `child_wait` until it moves.
    child_events: core::sync::atomic::AtomicU64,
    child_wait: sched::WaitQueue,
    /// Linux `signalfd_wqh`: bumped and woken on every signal queued to any
    /// thread of the process, blocked or not.
    signal_events: core::sync::atomic::AtomicU64,
    signal_wait: sched::WaitQueue,
}

impl SignalState {
    /// Sequence number of child state changes, read before scanning children.
    pub fn child_events(&self) -> u64 {
        self.child_events
            .load(core::sync::atomic::Ordering::Acquire)
    }

    /// Sleep until a child event after `seen`, or a signal is pending.
    pub fn wait_child_event(&self, seen: u64) -> sched::WaitResult {
        self.child_wait
            .wait_interruptible(|| self.child_events() != seen)
    }

    /// Sequence number of queued signals, read before checking for one.
    pub fn signal_events(&self) -> u64 {
        self.signal_events
            .load(core::sync::atomic::Ordering::Acquire)
    }

    /// Sleep until a signal is queued after `seen`, or one is deliverable.
    pub fn wait_signal_event(&self, seen: u64) -> sched::WaitResult {
        self.signal_wait
            .wait_interruptible(|| self.signal_events() != seen)
    }

    fn signal_queued(&self) {
        self.signal_events
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        self.signal_wait.wake_all();
    }

    fn child_changed(&self) {
        self.child_events
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        self.child_wait.wake_all();
    }

    pub fn new() -> Self {
        Self {
            actions: SpinLock::new([SigAction::default(); 65]),
            shared: SpinLock::new(Vec::new()),
            exec_leader: SpinLock::new(None),
            group_exit: SpinLock::new(None),
            child_events: core::sync::atomic::AtomicU64::new(0),
            child_wait: sched::WaitQueue::new(),
            signal_events: core::sync::atomic::AtomicU64::new(0),
            signal_wait: sched::WaitQueue::new(),
        }
    }

    pub fn fork_copy(&self) -> Self {
        let actions = *self.actions.lock();
        Self {
            actions: SpinLock::new(actions),
            shared: SpinLock::new(Vec::new()),
            exec_leader: SpinLock::new(None),
            group_exit: SpinLock::new(None),
            child_events: core::sync::atomic::AtomicU64::new(0),
            child_wait: sched::WaitQueue::new(),
            signal_events: core::sync::atomic::AtomicU64::new(0),
            signal_wait: sched::WaitQueue::new(),
        }
    }

    /// Start a group exit with wait status `status` unless one is already
    /// under way; returns the status every thread of the group exits with.
    pub fn start_group_exit(&self, status: i32) -> i32 {
        *self.group_exit.lock().get_or_insert(status)
    }

    pub fn exec_leader(&self) -> Option<u64> {
        *self.exec_leader.lock()
    }

    pub fn set_exec_leader(&self, leader: Option<u64>) {
        *self.exec_leader.lock() = leader;
    }

    pub fn shared_pending(&self) -> crate::sync::Guard<'_, Vec<Signal>> {
        self.shared.lock()
    }

    pub fn action(&self, number: u32) -> SigAction {
        self.actions.lock()[number as usize]
    }

    pub fn set_action(&self, number: u32, action: SigAction) {
        self.actions.lock()[number as usize] = action;
    }

    /// `(SigIgn, SigCgt)` for `/proc/<pid>/status`, built like Linux's
    /// `collect_sigign_sigcatch()`: SIG_IGN dispositions go in the first mask,
    /// every other non-default handler in the second.
    pub fn disposition_masks(&self) -> (u64, u64) {
        let actions = self.actions.lock();
        let mut ignored = 0;
        let mut caught = 0;
        for number in 1..=SIGRTMAX {
            match actions[number as usize].handler {
                SIG_DFL => {}
                SIG_IGN => ignored |= signal_bit(number),
                _ => caught |= signal_bit(number),
            }
        }
        (ignored, caught)
    }

    /// Mask of the process-wide pending queue (`ShdPnd`).
    pub fn shared_pending_mask(&self) -> u64 {
        self.shared
            .lock()
            .iter()
            .fold(0, |mask, signal| mask | signal_bit(signal.number))
    }
}

impl Default for SignalState {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-thread signal state (`struct signal_struct` parts that are not shared).
#[derive(Clone)]
pub struct ThreadSignals {
    pub pending: Vec<Signal>,
    pub blocked: u64,
    pub altstack_sp: u64,
    pub altstack_size: u64,
    pub altstack_flags: u32,
    pub on_altstack: bool,
    pub stopped: bool,
    pub stop_signal: u32,
    /// Linux `saved_sigmask`: mask to return to after a wait that replaced it.
    pub sigsuspend_restore: Option<u64>,
    /// CR2, trap number and error code of the last synchronous fault, which
    /// Linux keeps in `thread_struct` and copies into every `sigcontext`.
    #[cfg(target_arch = "x86_64")]
    pub trap: [u64; 3],
}

impl ThreadSignals {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            blocked: 0,
            altstack_sp: 0,
            altstack_size: 0,
            altstack_flags: SS_DISABLE,
            on_altstack: false,
            stopped: false,
            stop_signal: 0,
            sigsuspend_restore: None,
            #[cfg(target_arch = "x86_64")]
            trap: [0; 3],
        }
    }

    pub fn pending_mask(&self) -> u64 {
        self.pending
            .iter()
            .fold(0u64, |mask, signal| mask | signal_bit(signal.number))
    }
}

impl Default for ThreadSignals {
    fn default() -> Self {
        Self::new()
    }
}

pub fn signal_bit(number: u32) -> u64 {
    if number == 0 || number > SIGRTMAX {
        return 0;
    }
    1u64 << (number - 1)
}

fn enqueue(queue: &mut Vec<Signal>, signal: Signal) {
    if signal.timer_seq == 0
        && signal.number < SIGRTMIN
        && queue.iter().any(|queued| queued.number == signal.number)
    {
        return;
    }
    queue.push(signal);
}

/// Lowest-numbered standard signal first; real-time signals stay FIFO.
fn take_narrowest(queue: &mut Vec<Signal>, blocked: u64) -> Option<Signal> {
    let mut best: Option<usize> = None;
    for (index, signal) in queue.iter().enumerate() {
        if signal_bit(signal.number) & blocked != 0 {
            continue;
        }
        if signal.number >= SIGRTMIN {
            if best.is_none() {
                best = Some(index);
            }
            continue;
        }
        match best {
            Some(current) if queue[current].number <= signal.number => {}
            _ => best = Some(index),
        }
    }
    best.map(|index| queue.remove(index))
}

pub fn remove_timer_signals(tgid: u64, timer_id: Option<i32>) {
    let keep = |sig: &Signal| sig.timer_seq == 0 || timer_id.is_some_and(|id| sig.pid != id as u32);
    let tasks = sched::tasks_in_group(tgid);
    if let Some(first) = tasks.first() {
        first.signals().shared_pending().retain(keep);
    }
    for task in tasks {
        task.thread_signals().lock().pending.retain(keep);
    }
}

pub fn send_to_thread(task: &sched::TaskRef, signal: Signal) {
    if signal.number == 0 || signal.number as u64 > SIGRTMAX as u64 {
        return;
    }
    let thread = task.thread_signals();
    let mut state = thread.lock();
    enqueue(&mut state.pending, signal);
    task.set_tif(sched::task::TIF_SIGPENDING);
    drop(state);
    crate::ipc::kick_object(alloc::sync::Arc::as_ptr(&thread));
    // Linux signal_wake_up: end an interruptible wait of the target now, or
    // make a CPU running it in user mode enter the kernel and see the flag.
    if !sched::wake_task(task) {
        sched::kick_task(task);
    }
    task.signals().signal_queued();
}

pub fn send_to_process(pid: u64, signal: Signal) -> bool {
    let members = sched::tasks_in_group(pid);
    if members.is_empty() {
        return false;
    }
    let target_ns = members[0].ns_proxy().pid.clone();
    let forced = target_ns.level > 0
        && matches!(signal.number, SIGKILL | SIGSTOP)
        && (signal.code == SI_KERNEL || target_ns.nr(current_pid() as u64) == 0);
    if (pid == sched::init_pid() || (target_ns.level > 0 && target_ns.is_init_process(pid)))
        && pid != 0
        && !forced
    {
        // Linux SIGNAL_UNKILLABLE: init only receives signals it handles.
        let leader = members
            .iter()
            .find(|member| {
                let stats = member.stats();
                stats.ltid == stats.tgid
            })
            .unwrap_or(&members[0]);
        let action = leader.signals().action(signal.number);
        // A blocked signal remains observable via signalfd even with
        // default disposition. Preserve init's immunity on delivery.
        let blocked = leader.thread_signals().lock().blocked & signal_bit(signal.number) != 0;
        if (action.handler == SIG_DFL && !(blocked && signal.number == SIGCHLD))
            || signal.number == SIGKILL
            || signal.number == SIGSTOP
            || signal.number == SIGCONT
        {
            return true;
        }
    }
    if signal.number == SIGCONT {
        // SIGCONT is not blockable and resumes every thread even when it is
        // parked in the default stop action.
        for member in &members {
            let thread = member.thread_signals();
            {
                let mut state = thread.lock();
                state.stopped = false;
                state.stop_signal = 0;
            }
            send_to_thread(member, signal);
        }
        let leader = members
            .iter()
            .find(|member| {
                let stats = member.stats();
                stats.ltid == stats.tgid
            })
            .cloned()
            .unwrap_or_else(|| members[0].clone());
        let stats = leader.stats();
        {
            let mut task = leader.lock();
            task.stop_signal = 0;
            task.stop_reported = false;
            task.continue_pending = true;
        }
        notify_parent_event(stats.ppid, stats.tgid, CLD_CONTINUED, SIGCONT as i32);
        return true;
    }
    if is_stop_signal(signal.number) {
        // Process-directed stop applies to every thread in the group.
        for member in &members {
            send_to_thread(member, signal);
        }
        return true;
    }
    let bit = signal_bit(signal.number);
    for member in &members {
        let state = member.thread_signals();
        if state.lock().blocked & bit == 0 {
            send_to_thread(member, signal);
            return true;
        }
    }
    // Every thread blocks it: leave it in the shared queue for a future mask
    // change to observe.
    let shared = members[0].signals();
    let mut queue = shared.shared_pending();
    enqueue(&mut queue, signal);
    for member in &members {
        member.set_tif(sched::task::TIF_SIGPENDING);
    }
    drop(queue);
    crate::ipc::kick_object(alloc::sync::Arc::as_ptr(&shared));
    shared.signal_queued();
    true
}

/// Raise SIGPIPE for a failed write on a pipe/socket in the current process.
pub fn raise_sigpipe() {
    if let Some(task) = sched::current() {
        let stats = task.stats();
        if stats.user {
            let _ = send_to_process(stats.tgid, Signal::kernel(SIGPIPE));
        }
    }
}

/// Deliver a kernel-generated signal to a process group (TTY control).
pub fn send_to_pgrp(pgid: u64, number: u32) -> bool {
    if number == 0 || number > SIGRTMAX {
        return false;
    }
    send_to_group(pgid, Signal::kernel(number))
}

/// True when a masked signal is pending for the current thread or its group.
pub fn pending_masked(mask: u64) -> bool {
    let Some(task) = sched::current() else {
        return false;
    };
    let thread = task.thread_signals();
    if thread
        .lock()
        .pending
        .iter()
        .any(|signal| signal_bit(signal.number) & mask != 0)
    {
        return true;
    }
    task.signals()
        .shared_pending()
        .iter()
        .any(|signal| signal_bit(signal.number) & mask != 0)
}

/// Dequeue the lowest matching signal from the thread queue, then the shared
/// queue.  Used by signalfd.
pub fn take_pending_masked(mask: u64) -> Option<Signal> {
    let task = sched::current()?;
    dequeue(&task, Some(!mask))
}

fn dequeue(task: &sched::TaskRef, mask: Option<u64>) -> Option<Signal> {
    let thread = task.thread_signals();
    loop {
        let mut state = thread.lock();
        let blocked = mask.unwrap_or(state.blocked);
        let signal = take_narrowest(&mut state.pending, blocked);
        drop(state);
        let mut signal =
            signal.or_else(|| take_narrowest(&mut task.signals().shared_pending(), blocked))?;
        // No signal lock may be held while sampling scheduler CPU clocks.
        if signal.timer_seq == 0
            || crate::syscall::posix_timers::delivered(task.stats().tgid, &mut signal)
        {
            return Some(signal);
        }
    }
}

/// `rt_sigtimedwait(2)`: synchronously dequeue one of `set`.
pub fn rt_sigtimedwait(set: u64, info: u64, timeout: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != SIGSET_SIZE {
        return -abi::EINVAL;
    }
    let mask = match uaccess::read_value::<u64>(set) {
        Ok(mask) => mask & !(SIGKILL_MASK | SIGSTOP_MASK),
        Err(error) => return error.to_errno(),
    };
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
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    loop {
        // Signal delivery wakes this task after queueing, so the dequeue
        // below always observes a signal whose wakeup ends the park.
        sched::prepare_wait(&task);
        if let Some(signal) = take_pending_masked(mask) {
            if info != 0 {
                let mut raw = [0u8; 128];
                write_siginfo(&mut raw, &signal);
                if let Err(error) = uaccess::write(info, &raw) {
                    return error.to_errno();
                }
            }
            return i64::from(signal.number);
        }
        if deadline.is_some_and(|deadline| crate::time::uptime_micros() >= deadline) {
            return -abi::EAGAIN;
        }
        if pending_for_current() {
            return -abi::EINTR;
        }
        sched::park(deadline);
    }
}

/// True when the signal is blocked or its disposition is SIG_IGN for `task`.
pub fn signal_ignored(task: &sched::TaskRef, number: u32) -> bool {
    if task.thread_signals().lock().blocked & signal_bit(number) != 0 {
        return true;
    }
    task.signals().action(number).handler == SIG_IGN
}

/// POSIX orphaned process group: no member has a parent in a different
/// process group of the same session.
pub fn pgrp_orphaned(pgid: u64, sid: u64) -> bool {
    let tasks = sched::tasks();
    let members: Vec<_> = tasks
        .iter()
        .filter(|task| {
            let stats = task.stats();
            stats.user && stats.pgid == pgid && stats.sid == sid
        })
        .collect();
    if members.is_empty() {
        return true;
    }
    for member in members {
        let ppid = member.stats().ppid;
        if let Some(parent) = tasks.iter().find(|task| {
            let stats = task.stats();
            stats.user && stats.tgid == ppid
        }) {
            let parent_stats = parent.stats();
            if parent_stats.sid == sid && parent_stats.pgid != pgid {
                return false;
            }
        }
    }
    true
}

fn is_stop_signal(number: u32) -> bool {
    matches!(number, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

/// Wake wait4/waitid callers in process `ppid` after a child state change.
fn wake_child_waiters(ppid: u64) {
    if let Some(parent) = sched::find_tgid(ppid) {
        parent.signals().child_changed();
    }
}

pub(crate) fn notify_parent_event(ppid: u64, pid: u64, code: i32, status: i32) {
    if ppid == 0 {
        return;
    }
    wake_child_waiters(ppid);
    let pid = sched::find_tgid(ppid).map_or(pid, |p| p.ns_proxy().pid.nr(pid));
    let signal = Signal {
        timer_seq: 0,
        number: SIGCHLD,
        code,
        pid: pid as u32,
        uid: 0,
        value: status as u32 as u64,
    };
    let _ = send_to_process(ppid, signal);
}

pub fn current_pid() -> u32 {
    sched::current()
        .map(|task| task.stats().tgid as u32)
        .unwrap_or(0)
}

/// Real uid of the sending task (`si_uid`), 0 for kernel context.
pub fn current_uid() -> u32 {
    sched::current()
        .map(|task| task.credentials().uid)
        .unwrap_or(0)
}

fn may_signal(target: &sched::TaskRef, number: u32) -> bool {
    let Some(sender) = sched::current() else {
        return true;
    };
    let src = sender.credentials();
    let dst = target.credentials();
    sender.tgid() == target.tgid()
        || [dst.uid, dst.suid]
            .iter()
            .any(|u| *u == src.euid || *u == src.uid)
        || sched::cap::ns_capable(&target.ns_proxy().user, sched::cap::CAP_KILL)
        || (number == SIGCONT && sender.stats().sid == target.stats().sid)
}

fn send_to_group(pgid: u64, signal: Signal) -> bool {
    let mut delivered = false;
    for task in sched::tasks() {
        let stats = task.stats();
        if stats.pgid == pgid && stats.ltid != 0 && stats.ltid == stats.tgid {
            delivered |= send_to_process(stats.tgid, signal);
        }
    }
    delivered
}

pub fn kill(pid: i64, sig: u64) -> i64 {
    if sig > SIGRTMAX as u64 {
        return -abi::EINVAL;
    }
    if pid == i32::MIN as i64 {
        return -abi::ESRCH;
    }
    let proxy = sched::ns::current_ns_proxy();
    let sender = current_pid() as u64;
    let pgid = sched::current().map_or(0, |t| t.stats().pgid);
    let mut result = -abi::ESRCH;
    for target in sched::tasks() {
        let stats = target.stats();
        if !stats.user || (pid <= 0 && stats.ltid != stats.tgid) {
            continue;
        }
        let Some(local) = proxy.pid.global_to_vpid(stats.ltid) else {
            continue;
        };
        let selected = match pid {
            -1 => local > 1 && stats.tgid != sender,
            0 => stats.pgid == pgid,
            n if n < 0 => proxy.pid.nr(stats.pgid) == n.unsigned_abs(),
            n => local == n as u64,
        };
        if !selected {
            continue;
        }
        if !may_signal(&target, sig as u32) {
            if result != 0 {
                result = -abi::EPERM
            }
            continue;
        }
        let from = target.ns_proxy().pid.nr(sender);
        if sig == 0 || send_to_process(stats.tgid, Signal::user(sig as u32, from as u32)) {
            result = 0;
        }
        if pid > 0 {
            break;
        }
    }
    result
}

pub fn tkill(tid: u64, sig: u64) -> i64 {
    send_tid(None, tid, sig)
}

pub fn tgkill(tgid: u64, tid: u64, sig: u64) -> i64 {
    if tgid == 0 || tgid > i32::MAX as u64 {
        return -abi::EINVAL;
    }
    send_tid(Some(tgid), tid, sig)
}

fn send_tid(tgid: Option<u64>, tid: u64, sig: u64) -> i64 {
    if sig > SIGRTMAX as u64 || tid == 0 || tid > i32::MAX as u64 {
        return -abi::EINVAL;
    }
    let proxy = sched::ns::current_ns_proxy();
    let Some(task) = proxy.pid.vpid_to_global(tid).and_then(sched::find_by_ltid) else {
        return -abi::ESRCH;
    };
    if tgid.is_some_and(|id| proxy.pid.nr(task.tgid()) != id) {
        return -abi::ESRCH;
    }
    if !may_signal(&task, sig as u32) {
        return -abi::EPERM;
    }
    let target = task.ns_proxy();
    let sender = target.pid.nr(current_pid() as u64) as u32;
    if sig != 0
        && !(target.pid.is_init_process(task.tgid())
            && task.signals().action(sig as u32).handler == SIG_DFL
            && !(sender == 0 && target.pid.level > 0 && matches!(sig as u32, SIGKILL | SIGSTOP)))
    {
        send_to_thread(&task, Signal::tkill(sig as u32, sender));
    }
    0
}

// ---- shared signal-frame byte helpers --------------------------------------

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn get_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

pub(crate) fn write_siginfo(bytes: &mut [u8], signal: &Signal) {
    put_u32(bytes, 0, signal.number);
    put_u32(bytes, 4, 0);
    put_u32(bytes, 8, signal.code as u32);
    if signal.is_seccomp() {
        // `_sigsys`: address, number and architecture.
        put_u32(bytes, 4, signal.uid);
        put_u64(bytes, 16, signal.value);
        put_u32(bytes, 24, signal.pid);
        put_u32(bytes, 28, crate::seccomp::AUDIT_ARCH);
    } else if signal.code == SI_TIMER {
        put_u32(bytes, 16, signal.pid);
        put_u32(bytes, 20, sched::ns::uid_to_user(signal.uid));
        put_u64(bytes, 24, signal.value);
    } else if matches!(signal.number, SIGSEGV | SIGBUS | SIGILL | SIGFPE | SIGTRAP) {
        // Linux 64-bit siginfo_t._sifields._sigfault._addr sits at offset 16.
        put_u64(bytes, 16, signal.value);
    } else {
        put_u32(bytes, 16, signal.pid);
        put_u32(bytes, 20, sched::ns::uid_to_user(signal.uid));
        if signal.number == SIGCHLD {
            // _sigchld.si_status occupies the first four bytes of the union
            // after pid/uid.
            put_u32(bytes, 24, signal.value as u32);
        } else {
            put_u64(bytes, 24, signal.value);
        }
    }
}

// ---- signal frame layout (x86_64) -----------------------------------------

#[cfg(target_arch = "x86_64")]
mod x86_64 {
    use super::*;

    pub const FRAME_PRETCODE: usize = 0;
    pub const FRAME_UCONTEXT: usize = 8;
    pub const UCONTEXT_FLAGS: usize = 0;
    pub const UCONTEXT_LINK: usize = 8;
    pub const UCONTEXT_STACK: usize = 16;
    pub const UCONTEXT_MCONTEXT: usize = 40;
    pub const UCONTEXT_SIGMASK: usize = 296;
    pub const UCONTEXT_SIZE: usize = 304;
    pub const FRAME_SIGINFO: usize = FRAME_UCONTEXT + UCONTEXT_SIZE;
    /// With the frame placed at 64n - 8, this offset keeps the FPU image on a
    /// 64-byte boundary as XSAVE requires.
    pub const FRAME_FPSTATE: usize = 456;
    pub const FRAME_BASE: usize = FRAME_FPSTATE + 512;
    /// System V x86-64: leaf functions may use 128 bytes below RSP without
    /// moving it, and that memory must survive an asynchronous signal.
    pub const RED_ZONE: u64 = 128;
    pub const SIGCONTEXT_SIZE: usize = 256;

    const SC_R8: usize = 0;
    const SC_R9: usize = 8;
    const SC_R10: usize = 16;
    const SC_R11: usize = 24;
    const SC_R12: usize = 32;
    const SC_R13: usize = 40;
    const SC_R14: usize = 48;
    const SC_R15: usize = 56;
    const SC_RDI: usize = 64;
    const SC_RSI: usize = 72;
    const SC_RBP: usize = 80;
    const SC_RBX: usize = 88;
    const SC_RDX: usize = 96;
    const SC_RAX: usize = 104;
    const SC_RCX: usize = 112;
    const SC_RSP: usize = 120;
    const SC_RIP: usize = 128;
    const SC_EFLAGS: usize = 136;
    const SC_CS: usize = 144;
    const SC_GS: usize = 146;
    const SC_FS: usize = 148;
    const SC_SS: usize = 150;
    const SC_ERR: usize = 152;
    const SC_TRAPNO: usize = 160;
    const SC_OLDMASK: usize = 168;
    const SC_CR2: usize = 176;
    const SC_FPSTATE: usize = 184;

    #[derive(Clone, Copy, Default)]
    pub struct UserRegs {
        pub r15: u64,
        pub r14: u64,
        pub r13: u64,
        pub r12: u64,
        pub rbp: u64,
        pub rbx: u64,
        pub r11: u64,
        pub rcx: u64,
        pub r9: u64,
        pub r8: u64,
        pub r10: u64,
        pub rdx: u64,
        pub rsi: u64,
        pub rdi: u64,
        pub rax: u64,
        pub rsp: u64,
        pub rip: u64,
        pub flags: u64,
    }

    impl UserRegs {
        pub fn from_trap(frame: &TrapFrame) -> Self {
            Self {
                r15: frame.gpr.r15,
                r14: frame.gpr.r14,
                r13: frame.gpr.r13,
                r12: frame.gpr.r12,
                rbp: frame.gpr.rbp,
                rbx: frame.gpr.rbx,
                r11: frame.gpr.r11,
                rcx: frame.gpr.rcx,
                r9: frame.gpr.r9,
                r8: frame.gpr.r8,
                r10: frame.gpr.r10,
                rdx: frame.gpr.rdx,
                rsi: frame.gpr.rsi,
                rdi: frame.gpr.rdi,
                rax: frame.gpr.rax,
                rsp: frame.rsp,
                rip: frame.rip,
                flags: frame.flags,
            }
        }

        pub fn to_trap(self, frame: &mut TrapFrame) {
            frame.gpr.r15 = self.r15;
            frame.gpr.r14 = self.r14;
            frame.gpr.r13 = self.r13;
            frame.gpr.r12 = self.r12;
            frame.gpr.rbp = self.rbp;
            frame.gpr.rbx = self.rbx;
            frame.gpr.r11 = self.r11;
            frame.gpr.rcx = self.rcx;
            frame.gpr.r9 = self.r9;
            frame.gpr.r8 = self.r8;
            frame.gpr.r10 = self.r10;
            frame.gpr.rdx = self.rdx;
            frame.gpr.rsi = self.rsi;
            frame.gpr.rdi = self.rdi;
            frame.gpr.rax = self.rax;
            frame.rsp = self.rsp;
            frame.rip = self.rip;
            frame.flags = self.flags;
        }
    }

    pub fn setup_frame(
        task: &sched::TaskRef,
        regs: &mut UserRegs,
        signal: Signal,
        action: SigAction,
        blocked: u64,
    ) -> Result<(), VfsError> {
        let thread = task.thread_signals();
        let (stack_pointer, stack_size, stack_flags, on_stack) = {
            let state = thread.lock();
            (
                state.altstack_sp,
                state.altstack_size,
                state.altstack_flags,
                state.on_altstack,
            )
        };
        let use_altstack = action.flags & SA_ONSTACK != 0
            && stack_flags & SS_DISABLE == 0
            && stack_pointer != 0
            && stack_size >= MINSIGSTKSZ
            && !on_stack;
        let base_sp = if use_altstack {
            stack_pointer.saturating_add(stack_size)
        } else {
            regs.rsp.saturating_sub(RED_ZONE)
        };

        let mut fpu = [0u8; 4096];
        let fpu_len = task.fpu_image(&mut fpu).min(4096);
        let frame_size = (FRAME_FPSTATE + fpu_len.max(512) + 63) & !63;
        if base_sp <= (frame_size as u64 + 4096) {
            return Err(VfsError::Fault);
        }
        // The handler is entered as if called: RSP points at the return address
        // (`pretcode`), so RSP + 8 must be 16-byte aligned.
        let frame_address = ((base_sp - frame_size as u64) & !63) - 8;
        let mut frame = alloc::vec![0u8; frame_size];

        put_u64(&mut frame, FRAME_PRETCODE, action.restorer);
        put_u64(&mut frame, FRAME_UCONTEXT + UCONTEXT_FLAGS, 0);
        put_u64(&mut frame, FRAME_UCONTEXT + UCONTEXT_LINK, 0);
        put_u64(&mut frame, FRAME_UCONTEXT + UCONTEXT_STACK, stack_pointer);
        put_u32(
            &mut frame,
            FRAME_UCONTEXT + UCONTEXT_STACK + 8,
            if on_stack { SS_ONSTACK } else { stack_flags },
        );
        put_u64(&mut frame, FRAME_UCONTEXT + UCONTEXT_STACK + 16, stack_size);

        let context = FRAME_UCONTEXT + UCONTEXT_MCONTEXT;
        put_u64(&mut frame, context + SC_R8, regs.r8);
        put_u64(&mut frame, context + SC_R9, regs.r9);
        put_u64(&mut frame, context + SC_R10, regs.r10);
        put_u64(&mut frame, context + SC_R11, regs.r11);
        put_u64(&mut frame, context + SC_R12, regs.r12);
        put_u64(&mut frame, context + SC_R13, regs.r13);
        put_u64(&mut frame, context + SC_R14, regs.r14);
        put_u64(&mut frame, context + SC_R15, regs.r15);
        put_u64(&mut frame, context + SC_RDI, regs.rdi);
        put_u64(&mut frame, context + SC_RSI, regs.rsi);
        put_u64(&mut frame, context + SC_RBP, regs.rbp);
        put_u64(&mut frame, context + SC_RBX, regs.rbx);
        put_u64(&mut frame, context + SC_RDX, regs.rdx);
        put_u64(&mut frame, context + SC_RAX, regs.rax);
        put_u64(&mut frame, context + SC_RCX, regs.rcx);
        put_u64(&mut frame, context + SC_RSP, regs.rsp);
        put_u64(&mut frame, context + SC_RIP, regs.rip);
        put_u64(&mut frame, context + SC_EFLAGS, regs.flags);
        frame[context + SC_CS..context + SC_CS + 2].copy_from_slice(&0x33u16.to_le_bytes());
        frame[context + SC_GS..context + SC_GS + 2].copy_from_slice(&0u16.to_le_bytes());
        frame[context + SC_FS..context + SC_FS + 2].copy_from_slice(&0u16.to_le_bytes());
        frame[context + SC_SS..context + SC_SS + 2].copy_from_slice(&0x2bu16.to_le_bytes());
        let [cr2, trapno, error] = thread.lock().trap;
        put_u64(&mut frame, context + SC_ERR, error);
        put_u64(&mut frame, context + SC_TRAPNO, trapno);
        put_u64(&mut frame, context + SC_OLDMASK, blocked);
        put_u64(&mut frame, context + SC_CR2, cr2);
        let fpstate_address = if fpu_len != 0 {
            frame[FRAME_FPSTATE..FRAME_FPSTATE + fpu_len].copy_from_slice(&fpu[..fpu_len]);
            frame_address + FRAME_FPSTATE as u64
        } else {
            0
        };
        put_u64(&mut frame, context + SC_FPSTATE, fpstate_address);
        put_u64(&mut frame, FRAME_UCONTEXT + UCONTEXT_SIGMASK, blocked);
        write_siginfo(&mut frame[FRAME_SIGINFO..FRAME_SIGINFO + 128], &signal);

        uaccess::write(frame_address, &frame)?;

        regs.rip = action.handler;
        regs.rsp = frame_address;
        // Linux clears DF for the ABI, RF, and TF so a debugger does not step
        // into the handler.
        regs.flags &= !(1 << 10 | 1 << 16 | 1 << 8);
        regs.rdi = signal.number as u64;
        regs.rsi = frame_address + FRAME_SIGINFO as u64;
        regs.rdx = frame_address + FRAME_UCONTEXT as u64;
        regs.rax = 0;

        // The handler starts with a clean FPU (Linux fpu__clear_user_states);
        // an unmasked x87 exception would otherwise fire again inside it.
        task.reset_fpu();
        let mut state = thread.lock();
        state.on_altstack = use_altstack;
        Ok(())
    }

    pub fn restore_frame(task: &sched::TaskRef, regs: &mut UserRegs) -> Result<(), VfsError> {
        let frame_address = regs.rsp.checked_sub(8).ok_or(VfsError::Fault)?;
        let mut header = [0u8; 8];
        uaccess::read(frame_address, &mut header)?;
        let size = FRAME_FPSTATE + 512;
        let frame = uaccess::read_vec(frame_address, size, size)?;
        let context = FRAME_UCONTEXT + UCONTEXT_MCONTEXT;
        let old_blocked =
            get_u64(&frame, FRAME_UCONTEXT + UCONTEXT_SIGMASK) & !(SIGKILL_MASK | SIGSTOP_MASK);
        regs.r8 = get_u64(&frame, context + SC_R8);
        regs.r9 = get_u64(&frame, context + SC_R9);
        regs.r10 = get_u64(&frame, context + SC_R10);
        regs.r11 = get_u64(&frame, context + SC_R11);
        regs.r12 = get_u64(&frame, context + SC_R12);
        regs.r13 = get_u64(&frame, context + SC_R13);
        regs.r14 = get_u64(&frame, context + SC_R14);
        regs.r15 = get_u64(&frame, context + SC_R15);
        regs.rdi = get_u64(&frame, context + SC_RDI);
        regs.rsi = get_u64(&frame, context + SC_RSI);
        regs.rbp = get_u64(&frame, context + SC_RBP);
        regs.rbx = get_u64(&frame, context + SC_RBX);
        regs.rdx = get_u64(&frame, context + SC_RDX);
        regs.rax = get_u64(&frame, context + SC_RAX);
        regs.rcx = get_u64(&frame, context + SC_RCX);
        regs.rsp = get_u64(&frame, context + SC_RSP);
        regs.rip = get_u64(&frame, context + SC_RIP);
        // Linux FIX_EFLAGS: AC, RF, OF, DF, TF and the arithmetic flags. Taking
        // the rest from user memory would hand out IOPL.
        const FIX_EFLAGS: u64 = 0x50dd5;
        regs.flags =
            (regs.flags & !FIX_EFLAGS) | (get_u64(&frame, context + SC_EFLAGS) & FIX_EFLAGS);
        let fpstate = get_u64(&frame, context + SC_FPSTATE);
        if fpstate != 0 {
            let mut image = [0u8; 4096];
            let length = task.fpu_size().min(4096);
            if let Ok(()) = uaccess::read(fpstate, &mut image[..length]) {
                let _ = task.restore_fpu_image(&image[..length]);
            }
        }
        let thread = task.thread_signals();
        {
            let mut state = thread.lock();
            state.blocked = old_blocked;
            state.on_altstack = state.altstack_flags & SS_DISABLE == 0
                && state.altstack_sp != 0
                && regs.rsp >= state.altstack_sp
                && regs.rsp < state.altstack_sp.saturating_add(state.altstack_size);
        }
        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
pub use x86_64::{UserRegs, restore_frame, setup_frame};

// ---- signal frame layout (aarch64) ----------------------------------------
// Follows Linux arch/arm64/include/uapi/asm/{sigcontext,ucontext}.h and
// arch/arm64/kernel/signal.c (`struct rt_sigframe` + `struct frame_record`).

#[cfg(target_arch = "aarch64")]
mod aarch64 {
    use super::*;

    const FRAME_SIGINFO: usize = 0;
    const FRAME_UCONTEXT: usize = 128;
    const UC_FLAGS: usize = 0;
    const UC_LINK: usize = 8;
    const UC_STACK: usize = 16;
    const UC_SIGMASK: usize = 40;
    // 1024-bit glibc sigset_t (128 bytes) at 40..168, then 8-byte alignment
    // pad so `uc_mcontext` (which contains 16-byte aligned `__reserved`) starts
    // at 176 (FRAME_UCONTEXT + 176 = 304 = 19 * 16).
    const UC_MCONTEXT: usize = 176;

    const SC_FAULT_ADDR: usize = 0;
    const SC_REGS: usize = 8; // x0..x30 (31 * 8 = 248 bytes)
    const SC_SP: usize = 256;
    const SC_PC: usize = 264;
    const SC_PSTATE: usize = 272;
    // 8 bytes padding at 280..288 for `__reserved[4096] __aligned__(16)`.
    const SC_RESERVED: usize = 288;
    const SC_RESERVED_LEN: usize = 4096;

    const FPSIMD_MAGIC: u32 = 0x4650_8001;
    const FPSIMD_SIZE: u32 = 528; // header(8) + fpsr(4) + fpcr(4) + vregs[32](512)

    const RT_SIGFRAME_SIZE: usize = FRAME_UCONTEXT + UC_MCONTEXT + SC_RESERVED + SC_RESERVED_LEN; // 4688
    const FRAME_RECORD_OFFSET: usize = RT_SIGFRAME_SIZE; // { old_fp, old_pc } (16 bytes)
    const TOTAL_FRAME_SIZE: usize = RT_SIGFRAME_SIZE + 16; // 4704 (multiple of 16)

    #[derive(Clone, Copy, Default)]
    pub struct UserRegs {
        pub x: [u64; 31],
        pub sp: u64,
        pub pc: u64,
        pub pstate: u64,
    }

    impl UserRegs {
        pub fn from_trap(frame: &TrapFrame) -> Self {
            Self {
                x: frame.x,
                sp: frame.sp,
                pc: frame.elr,
                pstate: frame.spsr,
            }
        }

        pub fn to_trap(self, frame: &mut TrapFrame) {
            frame.x = self.x;
            frame.sp = self.sp;
            frame.elr = self.pc;
            frame.spsr = self.pstate;
        }
    }

    pub fn setup_frame(
        task: &sched::TaskRef,
        regs: &mut UserRegs,
        signal: Signal,
        action: SigAction,
        blocked: u64,
    ) -> Result<(), VfsError> {
        let restorer = if action.flags & SA_RESTORER != 0 && action.restorer != 0 {
            action.restorer
        } else {
            let space = task.address_space().ok_or(VfsError::Fault)?;
            space.lock().ensure_sigtramp()?
        };

        let thread = task.thread_signals();
        let (stack_pointer, stack_size, stack_flags, on_stack) = {
            let state = thread.lock();
            (
                state.altstack_sp,
                state.altstack_size,
                state.altstack_flags,
                state.on_altstack,
            )
        };
        let use_altstack = action.flags & SA_ONSTACK != 0
            && stack_flags & SS_DISABLE == 0
            && stack_pointer != 0
            && stack_size >= TOTAL_FRAME_SIZE as u64
            && !on_stack;
        let base_sp = if use_altstack {
            stack_pointer.saturating_add(stack_size)
        } else {
            regs.sp
        };
        if base_sp <= (TOTAL_FRAME_SIZE as u64 + 4096) {
            return Err(VfsError::Fault);
        }
        // AAPCS64 requires 16-byte stack alignment.
        let frame_address = (base_sp - TOTAL_FRAME_SIZE as u64) & !15;
        if use_altstack && frame_address < stack_pointer {
            return Err(VfsError::Fault);
        }
        let mut frame = alloc::vec![0u8; TOTAL_FRAME_SIZE];

        write_siginfo(&mut frame[FRAME_SIGINFO..FRAME_SIGINFO + 128], &signal);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_FLAGS, 0);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_LINK, 0);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_STACK, stack_pointer);
        put_u32(
            &mut frame,
            FRAME_UCONTEXT + UC_STACK + 8,
            if on_stack { SS_ONSTACK } else { stack_flags },
        );
        put_u64(&mut frame, FRAME_UCONTEXT + UC_STACK + 16, stack_size);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_SIGMASK, blocked);

        let mc = FRAME_UCONTEXT + UC_MCONTEXT;
        let fault_addr = if matches!(signal.number, SIGSEGV | SIGBUS | SIGILL | SIGFPE | SIGTRAP) {
            signal.value
        } else {
            0
        };
        put_u64(&mut frame, mc + SC_FAULT_ADDR, fault_addr);
        for (i, &val) in regs.x.iter().enumerate() {
            put_u64(&mut frame, mc + SC_REGS + i * 8, val);
        }
        put_u64(&mut frame, mc + SC_SP, regs.sp);
        put_u64(&mut frame, mc + SC_PC, regs.pc);
        put_u64(&mut frame, mc + SC_PSTATE, regs.pstate);

        // Save FPSIMD record (`struct fpsimd_context`) inside `uc_mcontext.__reserved`.
        // SpaceKernel's internal AArch64 FPU image is: [0..512]=vregs, [512..516]=fpcr, [516..520]=fpsr.
        let mut fpu = [0u8; 528];
        let fpu_len = task.fpu_image(&mut fpu);
        let res = mc + SC_RESERVED;
        if fpu_len >= 520 {
            put_u32(&mut frame, res, FPSIMD_MAGIC);
            put_u32(&mut frame, res + 4, FPSIMD_SIZE);
            let fpcr = get_u32(&fpu, 512);
            let fpsr = get_u32(&fpu, 516);
            put_u32(&mut frame, res + 8, fpsr);
            put_u32(&mut frame, res + 12, fpcr);
            frame[res + 16..res + 528].copy_from_slice(&fpu[..512]);
            // End terminator `{ magic: 0, size: 0 }` is already zeroed at res + 528.
        }

        // Frame record above rt_sigframe for unwinders (`{ old_fp, old_pc }`).
        put_u64(&mut frame, FRAME_RECORD_OFFSET, regs.x[29]);
        put_u64(&mut frame, FRAME_RECORD_OFFSET + 8, regs.pc);

        uaccess::write(frame_address, &frame)?;

        regs.pc = action.handler;
        regs.sp = frame_address;
        regs.pstate = 0; // EL0t, DAIF unmasked
        regs.x[0] = signal.number as u64;
        regs.x[1] = frame_address + FRAME_SIGINFO as u64;
        regs.x[2] = frame_address + FRAME_UCONTEXT as u64;
        regs.x[29] = frame_address + FRAME_RECORD_OFFSET as u64;
        regs.x[30] = restorer;

        thread.lock().on_altstack = use_altstack;
        Ok(())
    }

    pub fn restore_frame(task: &sched::TaskRef, regs: &mut UserRegs) -> Result<(), VfsError> {
        let frame_address = regs.sp;
        if frame_address & 15 != 0 {
            return Err(VfsError::Fault);
        }
        let frame = uaccess::read_vec(frame_address, RT_SIGFRAME_SIZE, RT_SIGFRAME_SIZE)?;
        let old_blocked =
            get_u64(&frame, FRAME_UCONTEXT + UC_SIGMASK) & !(SIGKILL_MASK | SIGSTOP_MASK);
        let mc = FRAME_UCONTEXT + UC_MCONTEXT;
        for i in 0..31 {
            regs.x[i] = get_u64(&frame, mc + SC_REGS + i * 8);
        }
        regs.sp = get_u64(&frame, mc + SC_SP);
        regs.pc = get_u64(&frame, mc + SC_PC);
        // Only allow user-controlled NZCV flags; keep EL0t (mode 0) and IRQs unmasked.
        regs.pstate = get_u64(&frame, mc + SC_PSTATE) & 0xf000_0000;

        // Walk extension records in `__reserved` looking for FPSIMD_MAGIC.
        let res = mc + SC_RESERVED;
        let mut cursor = 0usize;
        while cursor + 8 <= SC_RESERVED_LEN {
            let magic = get_u32(&frame, res + cursor);
            let size = get_u32(&frame, res + cursor + 4) as usize;
            if magic == 0 && size == 0 {
                break;
            }
            if size < 8 || size & 15 != 0 || cursor + size > SC_RESERVED_LEN {
                return Err(VfsError::Fault);
            }
            if magic == FPSIMD_MAGIC && size == FPSIMD_SIZE as usize {
                let mut image = [0u8; 528];
                image[..512].copy_from_slice(&frame[res + cursor + 16..res + cursor + 528]);
                let fpsr = get_u32(&frame, res + cursor + 8);
                let fpcr = get_u32(&frame, res + cursor + 12);
                put_u32(&mut image, 512, fpcr);
                put_u32(&mut image, 516, fpsr);
                let _ = task.restore_fpu_image(&image);
                break;
            }
            cursor += size;
        }

        let thread = task.thread_signals();
        let mut state = thread.lock();
        state.blocked = old_blocked;
        state.on_altstack = state.altstack_flags & SS_DISABLE == 0
            && state.altstack_sp != 0
            && regs.sp >= state.altstack_sp
            && regs.sp < state.altstack_sp.saturating_add(state.altstack_size);
        Ok(())
    }
}

#[cfg(target_arch = "aarch64")]
pub use aarch64::{UserRegs, restore_frame, setup_frame};

// ---- signal frame layout (riscv64) ----------------------------------------
// Follows Linux arch/riscv/include/uapi/asm/{sigcontext,ucontext,ptrace}.h and
// arch/riscv/kernel/signal.c (`struct rt_sigframe`).

#[cfg(target_arch = "riscv64")]
mod riscv64 {
    use super::*;

    const FRAME_SIGINFO: usize = 0;
    const FRAME_UCONTEXT: usize = 128;
    const UC_FLAGS: usize = 0;
    const UC_LINK: usize = 8;
    const UC_STACK: usize = 16;
    const UC_SIGMASK: usize = 40;
    // 1024-bit glibc sigset_t (128 bytes) at 40..168, plus 8-byte alignment
    // pad for 16-byte aligned `struct sigcontext` at 176.
    const UC_MCONTEXT: usize = 176;

    // `struct user_regs_struct`: 32 * 8 = 256 bytes at mc + 0.
    const SC_REGS: usize = 0;
    // `union __riscv_fp_state` (sizeof(__riscv_q_ext_state) = 528 bytes) at mc + 256.
    const SC_FPREGS: usize = 256;
    const SC_FPREGS_SIZE: usize = 528;

    const RT_SIGFRAME_SIZE: usize = FRAME_UCONTEXT + UC_MCONTEXT + SC_FPREGS + SC_FPREGS_SIZE; // 1088

    #[derive(Clone, Copy, Default)]
    pub struct UserRegs {
        pub frame: TrapFrame,
    }

    impl UserRegs {
        pub fn from_trap(frame: &TrapFrame) -> Self {
            Self { frame: *frame }
        }

        pub fn to_trap(self, frame: &mut TrapFrame) {
            *frame = self.frame;
        }
    }

    pub fn setup_frame(
        task: &sched::TaskRef,
        regs: &mut UserRegs,
        signal: Signal,
        action: SigAction,
        blocked: u64,
    ) -> Result<(), VfsError> {
        let space = task.address_space().ok_or(VfsError::Fault)?;
        let sigtramp = space.lock().ensure_sigtramp()?;

        let thread = task.thread_signals();
        let (stack_pointer, stack_size, stack_flags, on_stack) = {
            let state = thread.lock();
            (
                state.altstack_sp,
                state.altstack_size,
                state.altstack_flags,
                state.on_altstack,
            )
        };
        let use_altstack = action.flags & SA_ONSTACK != 0
            && stack_flags & SS_DISABLE == 0
            && stack_pointer != 0
            && stack_size >= MINSIGSTKSZ
            && !on_stack;
        let base_sp = if use_altstack {
            stack_pointer.saturating_add(stack_size)
        } else {
            regs.frame.sp
        };
        if base_sp <= (RT_SIGFRAME_SIZE as u64 + 4096) {
            return Err(VfsError::Fault);
        }
        // RISC-V psABI requires 16-byte stack alignment.
        let frame_address = (base_sp - RT_SIGFRAME_SIZE as u64) & !15;
        if use_altstack && frame_address < stack_pointer {
            return Err(VfsError::Fault);
        }
        let mut frame = alloc::vec![0u8; RT_SIGFRAME_SIZE];

        write_siginfo(&mut frame[FRAME_SIGINFO..FRAME_SIGINFO + 128], &signal);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_FLAGS, 0);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_LINK, 0);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_STACK, stack_pointer);
        put_u32(
            &mut frame,
            FRAME_UCONTEXT + UC_STACK + 8,
            if on_stack { SS_ONSTACK } else { stack_flags },
        );
        put_u64(&mut frame, FRAME_UCONTEXT + UC_STACK + 16, stack_size);
        put_u64(&mut frame, FRAME_UCONTEXT + UC_SIGMASK, blocked);

        let f = &regs.frame;
        let user_regs: [u64; 32] = [
            f.sepc, f.ra, f.sp, f.gp, f.tp, f.t0, f.t1, f.t2, f.s0, f.s1, f.a0, f.a1, f.a2, f.a3,
            f.a4, f.a5, f.a6, f.a7, f.s2, f.s3, f.s4, f.s5, f.s6, f.s7, f.s8, f.s9, f.s10, f.s11,
            f.t3, f.t4, f.t5, f.t6,
        ];
        let mc = FRAME_UCONTEXT + UC_MCONTEXT;
        for (i, &val) in user_regs.iter().enumerate() {
            put_u64(&mut frame, mc + SC_REGS + i * 8, val);
        }

        // Save F/D state (`struct __riscv_d_ext_state`: f[32] + fcsr) directly
        // into `sc_fpregs`; matches SpaceKernel's 264-byte FPU image layout.
        let mut fpu = [0u8; 264];
        let fpu_len = task.fpu_image(&mut fpu);
        if fpu_len >= 260 {
            frame[mc + SC_FPREGS..mc + SC_FPREGS + 260].copy_from_slice(&fpu[..260]);
        }

        uaccess::write(frame_address, &frame)?;

        regs.frame.sepc = action.handler;
        regs.frame.sp = frame_address;
        regs.frame.ra = sigtramp;
        regs.frame.a0 = signal.number as u64;
        regs.frame.a1 = frame_address + FRAME_SIGINFO as u64;
        regs.frame.a2 = frame_address + FRAME_UCONTEXT as u64;

        thread.lock().on_altstack = use_altstack;
        Ok(())
    }

    pub fn restore_frame(task: &sched::TaskRef, regs: &mut UserRegs) -> Result<(), VfsError> {
        let frame_address = regs.frame.sp;
        if frame_address & 15 != 0 {
            return Err(VfsError::Fault);
        }
        let frame = uaccess::read_vec(frame_address, RT_SIGFRAME_SIZE, RT_SIGFRAME_SIZE)?;
        let old_blocked =
            get_u64(&frame, FRAME_UCONTEXT + UC_SIGMASK) & !(SIGKILL_MASK | SIGSTOP_MASK);
        let mc = FRAME_UCONTEXT + UC_MCONTEXT;
        let r = |i: usize| get_u64(&frame, mc + SC_REGS + i * 8);
        regs.frame.sepc = r(0);
        regs.frame.ra = r(1);
        regs.frame.sp = r(2);
        regs.frame.gp = r(3);
        regs.frame.tp = r(4);
        regs.frame.t0 = r(5);
        regs.frame.t1 = r(6);
        regs.frame.t2 = r(7);
        regs.frame.s0 = r(8);
        regs.frame.s1 = r(9);
        regs.frame.a0 = r(10);
        regs.frame.a1 = r(11);
        regs.frame.a2 = r(12);
        regs.frame.a3 = r(13);
        regs.frame.a4 = r(14);
        regs.frame.a5 = r(15);
        regs.frame.a6 = r(16);
        regs.frame.a7 = r(17);
        regs.frame.s2 = r(18);
        regs.frame.s3 = r(19);
        regs.frame.s4 = r(20);
        regs.frame.s5 = r(21);
        regs.frame.s6 = r(22);
        regs.frame.s7 = r(23);
        regs.frame.s8 = r(24);
        regs.frame.s9 = r(25);
        regs.frame.s10 = r(26);
        regs.frame.s11 = r(27);
        regs.frame.t3 = r(28);
        regs.frame.t4 = r(29);
        regs.frame.t5 = r(30);
        regs.frame.t6 = r(31);

        if task.fpu_size() >= 264 {
            let mut image = [0u8; 264];
            image[..260].copy_from_slice(&frame[mc + SC_FPREGS..mc + SC_FPREGS + 260]);
            let _ = task.restore_fpu_image(&image);
        }

        let thread = task.thread_signals();
        let mut state = thread.lock();
        state.blocked = old_blocked;
        state.on_altstack = state.altstack_flags & SS_DISABLE == 0
            && state.altstack_sp != 0
            && regs.frame.sp >= state.altstack_sp
            && regs.frame.sp < state.altstack_sp.saturating_add(state.altstack_size);
        Ok(())
    }
}

#[cfg(target_arch = "riscv64")]
pub use riscv64::{UserRegs, restore_frame, setup_frame};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultAction {
    Ignore,
    Stop,
    Terminate(bool),
}

fn default_action(number: u32) -> DefaultAction {
    match number {
        SIGCHLD | SIGCONT | 23 | SIGWINCH => DefaultAction::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DefaultAction::Stop,
        SIGQUIT | SIGILL | SIGTRAP | SIGABRT | SIGBUS | SIGFPE | SIGSEGV | 24 | 25 | SIGSYS => {
            DefaultAction::Terminate(true)
        }
        _ => DefaultAction::Terminate(false),
    }
}

fn take_pending(task: &sched::TaskRef) -> Option<(Signal, SigAction)> {
    loop {
        let signal = dequeue(task, None)?;
        if let Some(signal) = crate::syscall::ptrace::delivery(task, signal) {
            return Some((signal, task.signals().action(signal.number)));
        }
    }
}

fn update_blocked(task: &sched::TaskRef, signal: u32, action: SigAction) {
    let thread = task.thread_signals();
    let mut state = thread.lock();
    let mut blocked = state.blocked | (action.mask & !(SIGKILL_MASK | SIGSTOP_MASK));
    if action.flags & SA_NODEFER == 0 {
        blocked |= signal_bit(signal);
    }
    state.blocked = blocked & !(SIGKILL_MASK | SIGSTOP_MASK);
}

fn terminate_group(task: &sched::TaskRef, signal: u32, core: bool, regs: Option<&UserRegs>) -> ! {
    let stats = task.stats();
    if let Some(exec_leader) = task.signals().exec_leader() {
        // de_thread is in progress: only this thread exits (Linux
        // do_group_exit sees group_exec_task and skips zap_other_threads).
        let status = if stats.ltid == exec_leader {
            0
        } else {
            signal as i32 | if core { 0x80 } else { 0 }
        };
        crate::sched::exit(status);
    }
    // Linux do_group_exit: the first fatal event names the group's status;
    // a thread reached by the resulting SIGKILL exits with that status too.
    let (status, first) = {
        let signals = task.signals();
        let mut exit = signals.group_exit.lock();
        let first = exit.is_none();
        (
            *exit.get_or_insert(signal as i32 | if core { 0x80 } else { 0 }),
            first,
        )
    };
    if stats.tgid != 0 {
        crate::tty::vt::release_owner(stats.tgid);
        if stats.tgid == stats.sid {
            crate::tty::release_session(stats.sid)
        }
        for member in sched::tasks_in_group(stats.tgid) {
            if member.stats().ltid != stats.ltid {
                send_to_thread(&member, Signal::kernel(SIGKILL));
            }
        }
    }
    if first && core && stats.user {
        crate::arch::enable_interrupts();
        crate::user::coredump::dump(task, signal, regs);
    }
    crate::sched::exit(status)
}

fn stop_current(task: &sched::TaskRef, signal: u32) {
    let stats = task.stats();
    let thread = task.thread_signals();
    {
        let mut state = thread.lock();
        state.stopped = true;
        state.stop_signal = signal;
    }
    if stats.user && stats.ltid == stats.tgid {
        let mut task = task.lock();
        task.stop_signal = signal;
        task.stop_reported = false;
    }
    notify_parent_event(stats.ppid, stats.tgid, CLD_STOPPED, signal as i32);
    // SIGCONT clears `stopped` from the sender side; a fatal pending signal
    // also ends the park so the delivery loop can terminate the task.
    loop {
        sched::prepare_wait(task);
        if !thread.lock().stopped || pending_for_current() {
            break;
        }
        sched::park(None);
    }
}

pub(crate) const ERESTARTSYS: i64 = 512;

// Entry still holds the original syscall number (x86) or first argument.
// Rewind only the syscall instruction, unless a caught signal interrupts
// the call without SA_RESTART. A job-control stop alone never yields EINTR.
pub(crate) fn restart_syscall(frame: &mut TrapFrame) {
    let mut retry = UserRegs::from_trap(frame);
    let mut interrupted = retry;
    #[cfg(target_arch = "x86_64")]
    {
        retry.rip = retry.rip.wrapping_sub(2);
        interrupted.rax = (-abi::EINTR) as u64;
    }
    #[cfg(target_arch = "aarch64")]
    {
        retry.pc = retry.pc.wrapping_sub(4);
        interrupted.x[0] = (-abi::EINTR) as u64;
    }
    #[cfg(target_arch = "riscv64")]
    {
        retry.frame.sepc = retry.frame.sepc.wrapping_sub(4);
        interrupted.frame.a0 = (-abi::EINTR) as u64;
    }
    let regs = sched::current()
        .and_then(|task| deliver(&task, retry, Some(interrupted)))
        .unwrap_or(retry);
    regs.to_trap(frame);
}

fn deliver(
    task: &sched::TaskRef,
    mut regs: UserRegs,
    interrupted: Option<UserRegs>,
) -> Option<UserRegs> {
    loop {
        let Some((signal, action)) = take_pending(task) else {
            return None;
        };
        match action.handler {
            SIG_IGN => continue,
            SIG_DFL => match default_action(signal.number) {
                DefaultAction::Ignore => {
                    if signal.number == SIGCONT {
                        let thread = task.thread_signals();
                        let mut state = thread.lock();
                        state.stopped = false;
                        state.stop_signal = 0;
                    }
                    continue;
                }
                DefaultAction::Stop => {
                    let stats = task.stats();
                    // Job-control stop signals do not stop an orphaned group;
                    // SIGSTOP always does.
                    if signal.number != SIGSTOP && pgrp_orphaned(stats.pgid, stats.sid) {
                        continue;
                    }
                    stop_current(task, signal.number);
                    continue;
                }
                DefaultAction::Terminate(core) => {
                    terminate_group(task, signal.number, core, Some(&regs))
                }
            },
            handler => {
                let action = SigAction { handler, ..action };
                if action.flags & SA_RESTART == 0
                    && let Some(saved) = interrupted
                {
                    regs = saved;
                }
                // Linux sigmask_to_save(): the frame carries the mask from
                // before a sigsuspend-style wait, so returning restores it.
                let saved = {
                    let thread = task.thread_signals();
                    let mut state = thread.lock();
                    task.clear_tif(sched::task::TIF_SIGSUSPEND_RESTORE);
                    let blocked = state.blocked;
                    state.sigsuspend_restore.take().unwrap_or(blocked)
                };
                if setup_frame(task, &mut regs, signal, action, saved).is_err() {
                    terminate_group(task, SIGSEGV, true, Some(&regs));
                }
                update_blocked(task, signal.number, action);
                if action.flags & SA_RESETHAND != 0 {
                    task.signals()
                        .set_action(signal.number, SigAction::default());
                }
                return Some(regs);
            }
        }
    }
}

fn maybe_clear_sigpending(task: &sched::TaskRef) {
    let thread = task.thread_signals();
    let state = thread.lock();
    let shared = task.signals();
    let shared_q = shared.shared_pending();
    if state.pending.is_empty() && shared_q.is_empty() {
        task.clear_tif(sched::task::TIF_SIGPENDING);
    }
}

/// Whether a pending signal is not blocked, including ones whose delivery
/// only discards them.
fn unblocked_pending(task: &sched::TaskRef) -> bool {
    let thread = task.thread_signals();
    let blocked = {
        let state = thread.lock();
        if state.pending_mask() & !state.blocked != 0 {
            return true;
        }
        state.blocked
    };
    task.signals().shared_pending_mask() & !blocked != 0
}

/// Linux `restore_saved_sigmask`: a wait ended without running a handler.
fn restore_wait_mask(task: &sched::TaskRef) {
    let thread = task.thread_signals();
    let mut state = thread.lock();
    task.clear_tif(sched::task::TIF_SIGSUSPEND_RESTORE);
    if let Some(mask) = state.sigsuspend_restore.take() {
        state.blocked = mask & !(SIGKILL_MASK | SIGSTOP_MASK);
    }
}

/// Linux `exit_to_user_mode_loop`: finish pending work before `frame` returns
/// to user mode. Enter and leave with interrupts masked.
///
/// The work itself runs with interrupts enabled: writing a signal frame may
/// fault in a stack page or break copy-on-write, and a stopped task sleeps.
/// The flags are then read again with interrupts masked, so nothing raised in
/// the meantime waits for the next kernel entry.
#[inline]
pub fn exit_to_user(frame: &mut TrapFrame) {
    use sched::task::{TIF_SIGPENDING, TIF_SIGSUSPEND_RESTORE};
    loop {
        let flags = sched::with_current(|task| task.tif_flags()).unwrap_or(0);
        if flags & sched::task::TIF_RSEQ_UPDATE != 0 {
            crate::arch::enable_interrupts();
            if let Some(task) = sched::current() {
                crate::syscall::rseq::before_signal(&task, frame);
            }
            crate::arch::disable_interrupts();
            continue;
        }
        let resched = sched::resched_pending();
        // SYSRETQ and IRETQ fault in ring 0 on a non-canonical RIP, which a
        // handler address or a forged sigreturn frame can supply.
        #[cfg(target_arch = "x86_64")]
        let bad_ip = frame.rip >= crate::user::UserAddressSpace::user_limit();
        #[cfg(not(target_arch = "x86_64"))]
        let bad_ip = false;
        if flags & (TIF_SIGPENDING | TIF_SIGSUSPEND_RESTORE) == 0 && !resched && !bad_ip {
            return;
        }
        if !exit_work(frame, flags, resched, bad_ip) {
            return;
        }
    }
}

/// One pass of `exit_to_user`. False when nothing was left to do.
#[cold]
fn exit_work(frame: &mut TrapFrame, flags: u32, resched: bool, bad_ip: bool) -> bool {
    use sched::task::{TIF_SIGPENDING, TIF_SIGSUSPEND_RESTORE};
    let Some(task) = sched::current() else {
        return false;
    };
    let signal = flags & TIF_SIGPENDING != 0 && unblocked_pending(&task);
    let restore = flags & TIF_SIGSUSPEND_RESTORE != 0;
    if !signal && !restore && !resched && !bad_ip {
        // Only blocked signals are pending, or none at all any more.
        maybe_clear_sigpending(&task);
        return false;
    }
    crate::arch::enable_interrupts();
    if resched {
        sched::preempt();
    }
    #[cfg(target_arch = "x86_64")]
    if bad_ip {
        let fault = Fault {
            number: SIGSEGV,
            si_code: SI_KERNEL,
            address: 0,
            trap: [0, 13, 0],
        };
        deliver_sync_fault(frame, fault, "bad return address");
    }
    let mut delivered = false;
    if signal {
        crate::syscall::rseq::before_signal(&task, frame);
    }
    if signal && let Some(regs) = deliver(&task, UserRegs::from_trap(frame), None) {
        regs.to_trap(frame);
        delivered = true;
    }
    if restore && !delivered {
        restore_wait_mask(&task);
    }
    crate::arch::disable_interrupts();
    true
}

/// Deliver a synchronous hardware fault, following Linux `force_sig_fault`:
/// run the handler if one is installed and unblocked, else end the group.
/// Call with interrupts enabled.
pub fn deliver_sync_fault(frame: &mut TrapFrame, fault: Fault, name: &str) {
    let number = fault.number;
    let Some(task) = sched::current() else {
        crate::syscall::set_last_user_exit_code(128 + number as i32);
        crate::sched::exit(number as i32 | 0x80);
    };
    crate::syscall::rseq::before_signal(&task, frame);
    let action = task.signals().action(number);
    let blocked = {
        let thread = task.thread_signals();
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut state = thread.lock();
        #[cfg(target_arch = "x86_64")]
        {
            state.trap = fault.trap;
        }
        state.blocked
    };
    if action.handler > SIG_IGN && blocked & signal_bit(number) == 0 {
        let mut regs = UserRegs::from_trap(frame);
        let signal = Signal::fault(number, fault.si_code, fault.address);
        if setup_frame(&task, &mut regs, signal, action, blocked).is_ok() {
            update_blocked(&task, number, action);
            if action.flags & SA_RESETHAND != 0 {
                task.signals().set_action(number, SigAction::default());
            }
            regs.to_trap(frame);
            return;
        }
    }
    #[cfg(target_arch = "x86_64")]
    let (ip, sp) = (frame.rip, frame.rsp);
    #[cfg(target_arch = "aarch64")]
    let (ip, sp) = (frame.elr, frame.sp);
    #[cfg(target_arch = "riscv64")]
    let (ip, sp) = (frame.sepc, frame.sp);
    crate::kwarn!(
        "user fault: {name} signal={number} address={:#x} ip={ip:#x}",
        fault.address
    );
    crate::user::uaccess::report_fatal_fault(fault.address, ip, sp);
    crate::syscall::set_last_user_exit_code(128 + number as i32);
    terminate_group(&task, number, true, Some(&UserRegs::from_trap(frame)));
}

/// Restore the frame saved by `setup_frame`. Call with interrupts enabled.
pub fn rt_sigreturn(frame: &mut TrapFrame) {
    let Some(task) = sched::current() else {
        return;
    };
    let mut regs = UserRegs::from_trap(frame);
    if restore_frame(&task, &mut regs).is_err() {
        terminate_group(&task, SIGSEGV, true, Some(&UserRegs::from_trap(frame)));
    }
    regs.to_trap(frame);
}

// ---- system calls ----------------------------------------------------------
// Kernel `struct sigaction` ABI (`include/linux/signal_types.h` +
// `include/uapi/asm-generic/signal.h`):
// - x86_64 & aarch64 define SA_RESTORER: [handler(8), flags(8), restorer(8), mask(8)] = 32 bytes.
// - riscv64 omits SA_RESTORER:           [handler(8), flags(8), mask(8)]              = 24 bytes.

fn read_action(address: u64) -> Result<SigAction, VfsError> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let bytes = uaccess::read_vec(address, 32, 32)?;
        Ok(SigAction {
            handler: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            flags: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            restorer: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            mask: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        })
    }
    #[cfg(target_arch = "riscv64")]
    {
        let bytes = uaccess::read_vec(address, 24, 24)?;
        Ok(SigAction {
            handler: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            flags: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            restorer: 0,
            mask: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        })
    }
}

fn write_action(address: u64, action: &SigAction) -> Result<(), VfsError> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut bytes = [0u8; 32];
        bytes[0..8].copy_from_slice(&action.handler.to_le_bytes());
        bytes[8..16].copy_from_slice(&action.flags.to_le_bytes());
        bytes[16..24].copy_from_slice(&action.restorer.to_le_bytes());
        bytes[24..32].copy_from_slice(&action.mask.to_le_bytes());
        uaccess::write(address, &bytes)
    }
    #[cfg(target_arch = "riscv64")]
    {
        let mut bytes = [0u8; 24];
        bytes[0..8].copy_from_slice(&action.handler.to_le_bytes());
        bytes[8..16].copy_from_slice(&action.flags.to_le_bytes());
        bytes[16..24].copy_from_slice(&action.mask.to_le_bytes());
        uaccess::write(address, &bytes)
    }
}

pub fn rt_sigaction(signo: u64, act: u64, oldact: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != SIGSET_SIZE || signo == 0 || signo > SIGRTMAX as u64 {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let signals = task.signals();
    if oldact != 0 {
        let mut old = signals.action(signo as u32);
        old.flags &= SA_KNOWN;
        if let Err(error) = write_action(oldact, &old) {
            return error.to_errno();
        }
    }
    if act != 0 {
        if signo == SIGKILL as u64 || signo == SIGSTOP as u64 {
            return -abi::EINVAL;
        }
        let mut action = match read_action(act) {
            Ok(action) => action,
            Err(error) => return error.to_errno(),
        };
        if action.handler > 1
            && (action.handler >= crate::user::UserAddressSpace::user_limit()
                || action.handler == 0)
        {
            return -abi::EINVAL;
        }
        action.flags &= SA_KNOWN;
        action.mask &= !(SIGKILL_MASK | SIGSTOP_MASK);
        let discard_pending = action.handler == SIG_IGN
            || (action.handler == SIG_DFL
                && matches!(default_action(signo as u32), DefaultAction::Ignore));
        signals.set_action(signo as u32, action);
        if discard_pending {
            let stats = task.stats();
            let mut shared = signals.shared_pending();
            shared.retain(|pending| pending.number != signo as u32);
            drop(shared);
            for member in sched::tasks_in_group(stats.tgid) {
                member
                    .thread_signals()
                    .lock()
                    .pending
                    .retain(|pending| pending.number != signo as u32);
            }
        } else {
            let stats = task.stats();
            if !signals.shared_pending().is_empty() {
                for member in sched::tasks_in_group(stats.tgid) {
                    member.set_tif(sched::task::TIF_SIGPENDING);
                }
            } else if !task.thread_signals().lock().pending.is_empty() {
                task.set_tif(sched::task::TIF_SIGPENDING);
            }
        }
    }
    0
}

pub fn rt_sigprocmask(how: u64, set: u64, oldset: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != SIGSET_SIZE || how > SIG_SETMASK {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let new_mask = if set != 0 {
        match uaccess::read_value::<u64>(set) {
            Ok(mask) => mask & !(SIGKILL_MASK | SIGSTOP_MASK),
            Err(error) => return error.to_errno(),
        }
    } else {
        0
    };
    let thread = task.thread_signals();
    let mut state = thread.lock();
    let old = state.blocked;
    if set != 0 {
        state.blocked = match how {
            SIG_BLOCK => old | new_mask,
            SIG_UNBLOCK => old & !new_mask,
            _ => new_mask,
        } & !(SIGKILL_MASK | SIGSTOP_MASK);
        if how != SIG_BLOCK
            && (!state.pending.is_empty() || !task.signals().shared_pending().is_empty())
        {
            task.set_tif(sched::task::TIF_SIGPENDING);
        }
    }
    drop(state);
    if oldset != 0 {
        if let Err(error) = uaccess::write_value(oldset, &old) {
            return error.to_errno();
        }
    }
    0
}

pub fn rt_sigpending(set: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != SIGSET_SIZE {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let mask = task.thread_signals().lock().pending_mask() | task.signals().shared_pending_mask();
    match uaccess::write_value(set, &mask) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn sigaltstack(ss: u64, old_ss: u64) -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let thread = task.thread_signals();
    if old_ss != 0 {
        let state = thread.lock();
        let stack = [
            state.altstack_sp,
            if state.on_altstack {
                SS_ONSTACK as u64
            } else {
                state.altstack_flags as u64
            },
            state.altstack_size,
        ];
        drop(state);
        if let Err(error) = uaccess::write_value(old_ss, &stack) {
            return error.to_errno();
        }
    }
    if ss != 0 {
        let stack = match uaccess::read_value::<[u64; 3]>(ss) {
            Ok(stack) => stack,
            Err(error) => return error.to_errno(),
        };
        let [sp, flags, size] = stack;
        let flags = flags as u32;
        if flags & !(SS_ONSTACK | SS_DISABLE) != 0 || flags & SS_ONSTACK != 0 {
            return -abi::EINVAL;
        }
        if flags & SS_DISABLE == 0 && size < MINSIGSTKSZ {
            return -abi::ENOMEM;
        }
        let mut state = thread.lock();
        if state.on_altstack {
            return -abi::EPERM;
        }
        if flags & SS_DISABLE != 0 {
            state.altstack_sp = 0;
            state.altstack_size = 0;
            state.altstack_flags = SS_DISABLE;
        } else {
            if size > crate::user::UserAddressSpace::user_limit() {
                return -abi::ENOMEM;
            }
            state.altstack_sp = sp;
            state.altstack_size = size;
            state.altstack_flags = 0;
        }
    }
    0
}

pub fn pause() -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    loop {
        sched::prepare_wait(&task);
        if has_deliverable(&task) {
            return -abi::EINTR;
        }
        sched::park(None);
    }
}

pub fn rt_sigsuspend(mask: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != SIGSET_SIZE {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let mask = match uaccess::read_value::<u64>(mask) {
        Ok(mask) => mask & !(SIGKILL_MASK | SIGSTOP_MASK),
        Err(error) => return error.to_errno(),
    };
    install_wait_mask(mask);
    loop {
        sched::prepare_wait(&task);
        if has_deliverable(&task) {
            break;
        }
        sched::park(None);
    }
    -abi::EINTR
}

/// Replace the blocked mask for the rest of this syscall (`ppoll`, `pselect`,
/// `sigsuspend`). The previous mask returns when the syscall exits or, if a
/// signal handler is delivered, when that handler returns.
pub fn install_wait_mask(mask: u64) {
    let Some(task) = sched::current() else {
        return;
    };
    let thread = task.thread_signals();
    let mut state = thread.lock();
    let old = state.blocked;
    state.blocked = mask & !(SIGKILL_MASK | SIGSTOP_MASK);
    state.sigsuspend_restore = Some(old);
    task.set_tif(sched::task::TIF_SIGSUSPEND_RESTORE);
}

pub fn pending_for_current() -> bool {
    sched::current()
        .map(|task| has_deliverable(&task))
        .unwrap_or(false)
}

/// True when delivering this signal would actually run a handler, stop, or
/// terminate the task.  Ignored and default-ignore signals (notably SIGCHLD)
/// are excluded so they do not turn interruptible waits into EINTR.
fn interrupts_wait(task: &sched::TaskRef, number: u32, blocked: u64) -> bool {
    if signal_bit(number) & blocked != 0 {
        return false;
    }
    let action = task.signals().action(number);
    if action.handler == SIG_IGN {
        return false;
    }
    if action.handler == SIG_DFL && matches!(default_action(number), DefaultAction::Ignore) {
        return false;
    }
    true
}

fn has_deliverable(task: &sched::TaskRef) -> bool {
    let thread = task.thread_signals();
    let blocked = thread.lock().blocked;
    let local = thread
        .lock()
        .pending
        .iter()
        .any(|signal| interrupts_wait(task, signal.number, blocked));
    if local {
        return true;
    }
    task.signals()
        .shared_pending()
        .iter()
        .any(|signal| interrupts_wait(task, signal.number, blocked))
}

/// Prepare a thread group for `execve`: other threads are killed and waited
/// for, handled dispositions reset (ignored survive with cleared fields),
/// pending signals and the blocked mask are preserved, and the alternate stack
/// is disabled.  A non-leader thread adopts the group leader's PID, matching
/// Linux's de_thread identity exchange.
pub fn prepare_exec(task: &sched::TaskRef) -> Result<(), VfsError> {
    let stats = task.stats();
    let signals = task.signals();
    if stats.user {
        signals.set_exec_leader(Some(stats.ltid));
        for member in sched::tasks_in_group(stats.tgid) {
            if member.stats().ltid != stats.ltid {
                send_to_thread(&member, Signal::kernel(SIGKILL));
            }
        }
        // Exiting threads wake the exec leader from finish_switch.
        let me = sched::current();
        loop {
            if let Some(me) = &me {
                sched::prepare_wait(me);
            }
            let live_other = sched::tasks_in_group(stats.tgid)
                .into_iter()
                .any(|member| member.stats().ltid != stats.ltid);
            if !live_other {
                break;
            }
            if pending_for_current() {
                signals.set_exec_leader(None);
                return Err(VfsError::Interrupted);
            }
            sched::park(None);
        }
        signals.set_exec_leader(None);
        if stats.ltid != stats.tgid {
            // Kernel waits for the old leader to become inactive, discards
            // its zombie record and takes over its PID.
            let _ = sched::take_zombie(stats.tgid);
            task.lock()
                .ltid
                .store(stats.tgid, core::sync::atomic::Ordering::Release);
        }
    }
    {
        let mut actions = signals.actions.lock();
        for action in actions.iter_mut() {
            if action.handler != SIG_IGN {
                action.handler = SIG_DFL;
            }
            action.flags = 0;
            action.restorer = 0;
            action.mask = 0;
        }
    }
    let thread = task.thread_signals();
    {
        let mut state = thread.lock();
        state.altstack_sp = 0;
        state.altstack_size = 0;
        state.altstack_flags = SS_DISABLE;
        state.on_altstack = false;
        state.stopped = false;
        state.stop_signal = 0;
    }
    Ok(())
}

/// `force_sig_seccomp`: hand a refused system call to the program's handler. If
/// that is blocked or missing, the program ends.
pub fn force_seccomp(task: &sched::TaskRef, syscall: u32, ip: u64, data: u32) {
    let bit = signal_bit(SIGSYS);
    let blocked = {
        let thread = task.thread_signals();
        let mut state = thread.lock();
        let blocked = state.blocked & bit != 0;
        state.blocked &= !bit;
        blocked
    };
    if blocked || task.signals().action(SIGSYS).handler == SIG_IGN {
        task.signals().set_action(SIGSYS, SigAction::default());
    }
    send_to_thread(task, Signal::seccomp(syscall, ip, data));
}

/// Kernel-internal delivery of a fatal signal (e.g. a non-COW user fault).
pub fn force_fatal(signal: u32, core: bool) -> ! {
    let Some(task) = sched::current() else {
        crate::sched::exit(signal as i32 | if core { 0x80 } else { 0 })
    };
    terminate_group(&task, signal, core, None)
}

/// Send SIGCHLD for a terminating child.  `code` is the `siginfo.si_code`
/// (CLD_EXITED/CLD_KILLED/CLD_DUMPED).
pub fn notify_child_exit(ppid: u64, pid: u64, code: i32, status: i32) {
    if ppid == 0 {
        return;
    }
    wake_child_waiters(ppid);
    let pid = sched::find_tgid(ppid).map_or(pid, |p| p.ns_proxy().pid.nr(pid));
    let signal = Signal {
        timer_seq: 0,
        number: SIGCHLD,
        code,
        pid: pid as u32,
        uid: 0,
        value: status as u32 as u64,
    };
    let _ = send_to_process(ppid, signal);
}

pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_DUMPED: i32 = 3;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;

/// Queue a process-directed signal with sigval from Linux siginfo_t.
pub fn rt_sigqueueinfo(pid: i32, number: u32, info: u64) -> i64 {
    if pid <= 0 || number > SIGRTMAX {
        return -abi::EINVAL;
    }
    let bytes = match uaccess::read_vec(info, 128, 128) {
        Ok(b) => b,
        Err(e) => return e.to_errno(),
    };
    let code = i32::from_ne_bytes(bytes[8..12].try_into().unwrap());
    let Some(pid) = sched::ns::current_ns_proxy().pid.vpid_to_global(pid as u64) else {
        return -abi::ESRCH;
    };
    if (code >= 0 || code == -6) && pid as u32 != current_pid() {
        return -abi::EPERM;
    }
    let Some(target) = sched::find_tgid(pid as u64) else {
        return -abi::ESRCH;
    };
    let Some(sender) = sched::current() else {
        return -abi::ESRCH;
    };
    let src = sender.credentials();
    let dst = target.credentials();
    if ![dst.uid, dst.suid]
        .iter()
        .any(|u| *u == src.euid || *u == src.uid)
        && !sched::cap::ns_capable(&target.ns_proxy().user, sched::cap::CAP_KILL)
        && !(number == SIGCONT && sender.stats().sid == target.stats().sid)
    {
        return -abi::EPERM;
    }
    if number == 0 {
        return 0;
    }
    let signal = Signal {
        timer_seq: 0,
        number,
        code,
        pid: u32::from_ne_bytes(bytes[16..20].try_into().unwrap()),
        uid: u32::from_ne_bytes(bytes[20..24].try_into().unwrap()),
        value: u64::from_ne_bytes(bytes[24..32].try_into().unwrap()),
    };
    if send_to_process(pid as u64, signal) {
        0
    } else {
        -abi::ESRCH
    }
}

// Ptrace stops are separate from job-control stops. Only the tracer may
// consume their wait status. A stop stays frozen until explicitly resumed.
use crate::{
    sched::{self, TaskRef, task::TIF_PTRACE},
    signal::{self, Signal},
    sync::SpinLock,
    user::uaccess,
    vfs::abi,
};
use alloc::{collections::BTreeMap, vec::Vec};

const TRACESYSGOOD: u64 = 1;
const TRACEEXEC: u64 = 16;
const TRACEEXIT: u64 = 64;
const EXITKILL: u64 = 1 << 20;
const OPTIONS: u64 = TRACESYSGOOD | TRACEEXEC | TRACEEXIT | EXITKILL;
static TRACES: SpinLock<BTreeMap<u64, Trace>> = SpinLock::new(BTreeMap::new());

struct Trace {
    owner: u64,
    options: u64,
    syscall: bool,
    seized: bool,
    interrupt: bool,
    stop: Option<Stop>,
    resume_signal: u32,
}
#[derive(Clone, Copy)]
struct Stop {
    reported: bool,
    status: u32,
    signal: Signal,
    event: u64,
    info: [u8; 80],
    size: usize,
}
impl Stop {
    fn new(task: &TaskRef, signal: Signal) -> Self {
        let [sp, pc] = task.user_position();
        let mut info = [0; 80];
        info[4..8].copy_from_slice(&crate::seccomp::AUDIT_ARCH.to_ne_bytes());
        info[8..16].copy_from_slice(&pc.to_ne_bytes());
        info[16..24].copy_from_slice(&sp.to_ne_bytes());
        Self {
            reported: false,
            status: signal.number,
            signal,
            event: 0,
            info,
            size: 24,
        }
    }
}
pub fn traced(task: &TaskRef) -> bool {
    task.tif_flags() & TIF_PTRACE != 0
}

fn stop(task: &TaskRef, mut event: Stop) -> u32 {
    let id = task.ltid();
    let owner = {
        let mut traces = TRACES.lock();
        let Some(t) = traces.get_mut(&id) else {
            return event.signal.number;
        };
        if event.info[0] != 0 {
            if !t.syscall {
                return 0;
            }
            if t.options & TRACESYSGOOD != 0 {
                event.status |= 128;
            }
        }
        if t.interrupt {
            t.interrupt = false;
            event.status = signal::SIGTRAP | (128 << 8);
        }
        t.stop = Some(event);
        t.owner
    };
    signal::notify_parent_event(owner, id, 4, event.status as i32);
    loop {
        sched::prepare_wait(task);
        let killed = signal::pending_masked(signal::SIGKILL_MASK);
        {
            let mut traces = TRACES.lock();
            let Some(t) = traces.get_mut(&id) else {
                return 0;
            };
            if t.stop.is_none() {
                return core::mem::take(&mut t.resume_signal);
            }
            if killed {
                t.stop = None;
                return 0;
            }
        }
        sched::park(None);
    }
}
pub fn delivery(task: &TaskRef, sig: Signal) -> Option<Signal> {
    if !traced(task) || sig.number == signal::SIGKILL {
        return Some(sig);
    }
    match stop(task, Stop::new(task, sig)) {
        0 => None,
        number if number == sig.number => Some(sig),
        number => Some(Signal::kernel(number)),
    }
}
pub fn syscall(nr: u64, args: [u64; 6], result: Option<i64>) {
    let Some(task) = sched::current() else { return };
    let mut event = Stop::new(&task, Signal::kernel(signal::SIGTRAP));
    if let Some(value) = result {
        event.info[0] = 2;
        event.info[24..32].copy_from_slice(&value.to_ne_bytes());
        event.info[32] = u8::from((-4095..0).contains(&value));
        event.size = 33;
    } else {
        event.info[0] = 1;
        event.info[24..32].copy_from_slice(&nr.to_ne_bytes());
        for (bytes, arg) in event.info[32..].chunks_exact_mut(8).zip(args) {
            bytes.copy_from_slice(&arg.to_ne_bytes());
        }
        event.size = 80;
    }
    stop(&task, event);
}
pub fn exec(task: &TaskRef, sp: u64, pc: u64) {
    if !traced(task) {
        return;
    }
    task.set_user_position(sp, pc);
    let mut event = Stop::new(task, Signal::kernel(signal::SIGTRAP));
    if TRACES
        .lock()
        .get(&task.ltid())
        .is_some_and(|t| t.options & TRACEEXEC != 0)
    {
        event.status |= 4 << 8;
        event.event = task.ns_proxy().pid.nr(task.ltid());
    }
    stop(task, event);
    syscall(0, [0; 6], Some(0));
}

pub fn exit(task: &TaskRef, status: i32) {
    let id = task.ltid();
    if TRACES
        .lock()
        .get(&id)
        .is_some_and(|t| t.options & TRACEEXIT != 0)
    {
        let mut event = Stop::new(task, Signal::kernel(signal::SIGTRAP));
        event.status |= 6 << 8;
        event.event = status as u64;
        stop(task, event);
    }
    let mut traces = TRACES.lock();
    let parent = traces.remove(&id).map(|t| t.owner);
    let children: Vec<_> = traces
        .iter()
        .filter(|(_, t)| t.owner == id)
        .map(|(&child, t)| (child, t.options & EXITKILL != 0))
        .collect();
    for &(child, _) in &children {
        traces.remove(&child);
    }
    drop(traces);
    for (child, kill) in children {
        if let Some(target) = sched::find_by_ltid(child) {
            target.clear_tif(TIF_PTRACE);
            if kill {
                signal::send_to_thread(&target, Signal::kernel(signal::SIGKILL));
            }
            sched::wake_task(&target);
        }
    }
    if let Some(owner) = parent
        && owner != task.ppid()
    {
        signal::notify_parent_event(owner, id, 1, status >> 8);
    }
}

pub fn wait(
    owner: u64,
    consume: bool,
    matches: impl Fn(u64, u64) -> bool,
) -> (bool, Option<(TaskRef, u32)>) {
    let ids: Vec<_> = TRACES
        .lock()
        .iter()
        .filter(|(_, t)| t.owner == owner)
        .map(|(&id, _)| id)
        .collect();
    let mut found = false;
    for id in ids {
        let Some(task) = sched::find_by_ltid(id) else {
            continue;
        };
        if !matches(id, task.stats().pgid) {
            continue;
        }
        found = true;
        let mut traces = TRACES.lock();
        if let Some(trace) = traces.get_mut(&id)
            && trace.owner == owner
            && let Some(stop) = &mut trace.stop
            && !stop.reported
        {
            stop.reported = consume;
            return (true, Some((task, stop.status)));
        }
    }
    (found, None)
}

fn attach(tracer: &TaskRef, target: &TaskRef, traceme: bool, seized: bool, options: u64) -> i64 {
    if tracer.tgid() == target.tgid() || !target.stats().user {
        return -abi::EPERM;
    }
    if options & !OPTIONS != 0 {
        return -abi::EINVAL;
    }
    let caller = tracer.credentials();
    let caps = tracer.caps();
    let user_ns = target.ns_proxy().user.clone();
    let tracer_ns = tracer.ns_proxy().user.clone();
    let privileged = sched::cap::task_ns_capable(tracer, &user_ns, sched::cap::CAP_SYS_PTRACE);
    let id = target.ltid();
    let state = target.lock();
    let c = &state.creds;
    if !privileged
        && ((!traceme
            && (state.dumpable != 1
                || [c.uid, c.euid, c.suid] != [caller.uid; 3]
                || [c.gid, c.egid, c.sgid] != [caller.gid; 3]))
            || tracer_ns.id != user_ns.id
            || state.caps.permitted & !caps.permitted != 0)
    {
        return -abi::EPERM;
    }
    let mut traces = TRACES.lock();
    if traces.contains_key(&id) {
        return -abi::EPERM;
    }
    traces.insert(
        id,
        Trace {
            owner: tracer.ltid(),
            options,
            syscall: false,
            seized,
            interrupt: false,
            stop: None,
            resume_signal: 0,
        },
    );
    target.set_tif(TIF_PTRACE);
    0
}
pub fn ptrace(request: u64, pid: u64, addr: u64, data: u64) -> i64 {
    let Some(caller) = sched::current() else {
        return -abi::ESRCH;
    };
    if request == 0 {
        let Some(parent) = sched::find_tgid(caller.ppid()) else {
            return -abi::ESRCH;
        };
        return attach(&parent, &caller, true, false, 0);
    }
    let Some(id) = caller.ns_proxy().pid.vpid_to_global(pid) else {
        return -abi::ESRCH;
    };
    let Some(target) = sched::find_by_ltid(id) else {
        return -abi::ESRCH;
    };
    if matches!(request, 16 | 0x4206) {
        let seized = request == 0x4206;
        if seized && addr != 0 {
            return -abi::EIO;
        }
        let rc = attach(
            &caller,
            &target,
            false,
            seized,
            if seized { data } else { 0 },
        );
        if rc == 0 && !seized {
            signal::send_to_thread(&target, Signal::kernel(signal::SIGSTOP));
        }
        return rc;
    }
    let mut traces = TRACES.lock();
    let Some(t) = traces.get_mut(&id) else {
        return -abi::ESRCH;
    };
    if caller.ltid() != t.owner {
        return -abi::ESRCH;
    }
    if request == 0x4207 && t.seized {
        if t.stop.is_none() {
            t.interrupt = true;
            drop(traces);
            signal::send_to_thread(&target, Signal::kernel(signal::SIGTRAP));
        }
        return 0;
    }
    let Some(event) = t.stop else {
        return -abi::ESRCH;
    };
    match request {
        7 | 8 | 17 | 24 => {
            let number = if request == 8 {
                signal::SIGKILL
            } else {
                data as u32
            };
            if number > signal::SIGRTMAX {
                return -abi::EIO;
            }
            t.syscall = request == 24;
            t.stop = None;
            let inject = number != 0
                && (request == 17
                    || event.info[0] != 0
                    || event.status > 255
                    || number == signal::SIGKILL);
            if !inject {
                t.resume_signal = number;
            }
            if request == 17 {
                traces.remove(&id);
                target.clear_tif(TIF_PTRACE);
            }
            drop(traces);
            if inject {
                signal::send_to_thread(&target, Signal::kernel(number));
            }
            sched::wake_task(&target);
            0
        }
        0x4200 => {
            if data & !OPTIONS != 0 {
                return -abi::EINVAL;
            }
            t.options = data;
            0
        }
        0x4201 => {
            drop(traces);
            uaccess::write_value(data, &event.event).map_or_else(|e| e.to_errno(), |_| 0)
        }
        0x4202 => {
            drop(traces);
            let mut bytes = [0u8; 128];
            signal::write_siginfo(&mut bytes, &event.signal);
            uaccess::write(data, &bytes).map_or_else(|e| e.to_errno(), |_| 0)
        }
        0x420e => {
            drop(traces);
            let n = event.size.min(addr as usize);
            uaccess::write(data, &event.info[..n])
                .map_or_else(|e| e.to_errno(), |_| event.size as i64)
        }
        _ => -abi::EIO,
    }
}

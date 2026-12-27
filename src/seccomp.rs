/*
 *       src/seccomp.rs
 *       Linux seccomp(2): strict mode and classic BPF filters
 *
 *       2026/11/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! System call filtering, by Linux `kernel/seccomp.c`.
//!
//! Browsers build their sandbox on it: `SECCOMP_RET_TRAP` hands a refused call
//! to a SIGSYS handler, which asks a broker process to do it instead.
//!
//! Filters form chains that share their older parts between tasks. Not here:
//! listeners for `SECCOMP_RET_USER_NOTIF`, which `seccomp()` refuses to make.

use crate::{
    sched::{self, TaskRef},
    signal,
    sync::SpinLock,
    syscall::numbers::{SYS_EXIT, SYS_READ, SYS_RT_SIGRETURN, SYS_WRITE},
    user::uaccess,
    vfs::abi,
};
use alloc::{sync::Arc, vec::Vec};

const MODE_DISABLED: i64 = 0;
const MODE_STRICT: i64 = 1;
const MODE_FILTER: i64 = 2;

const SET_MODE_STRICT: u32 = 0;
const SET_MODE_FILTER: u32 = 1;
const GET_ACTION_AVAIL: u32 = 2;
const GET_NOTIF_SIZES: u32 = 3;

const FLAG_TSYNC: u32 = 1;
const FLAG_LOG: u32 = 2;
const FLAG_SPEC_ALLOW: u32 = 4;
const FLAG_NEW_LISTENER: u32 = 8;
const FLAG_TSYNC_ESRCH: u32 = 16;
const FLAG_WAIT_KILLABLE_RECV: u32 = 32;

const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_KILL_THREAD: u32 = 0x0000_0000;
const RET_TRAP: u32 = 0x0003_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const RET_USER_NOTIF: u32 = 0x7fc0_0000;
const RET_TRACE: u32 = 0x7ff0_0000;
const RET_LOG: u32 = 0x7ffc_0000;
const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ACTION: u32 = 0xffff_0000;
const RET_DATA: u32 = 0x0000_ffff;
const MAX_ERRNO: u32 = 4095;

const BPF_MAXINSNS: usize = 4096;
const BPF_MEMWORDS: usize = 16;
/// Limit on a whole chain, where every filter costs four more.
const MAX_INSNS_PER_PATH: usize = 32768;
/// `struct seccomp_data`: number, architecture, instruction pointer, arguments.
const DATA_WORDS: usize = 16;
const DATA_SIZE: u32 = DATA_WORDS as u32 * 4;

#[cfg(target_arch = "x86_64")]
pub const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
pub const AUDIT_ARCH: u32 = 0xC000_00B7;
#[cfg(target_arch = "riscv64")]
pub const AUDIT_ARCH: u32 = 0xC000_00F3;

/// `struct sock_filter`
#[derive(Clone, Copy)]
struct Insn {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

/// Calls that a chain allows whatever their arguments are.
const CACHED: usize = 512;

pub struct Filter {
    insns: Vec<Insn>,
    log: bool,
    previous: Option<Arc<Filter>>,
    /// Filters in the chain, and their instructions with the surcharge.
    depth: usize,
    cost: usize,
    allowed: [u64; CACHED / 64],
}

impl Drop for Filter {
    /// Not recursively: a chain can be long.
    fn drop(&mut self) {
        let mut next = self.previous.take();
        while let Some(mut filter) = next.and_then(Arc::into_inner) {
            next = filter.previous.take();
        }
    }
}

/// `task->seccomp`
#[derive(Clone, Default)]
pub enum Seccomp {
    #[default]
    Disabled,
    Strict,
    Filter(Arc<Filter>),
}

impl Seccomp {
    pub fn mode(&self) -> i64 {
        match self {
            Self::Disabled => MODE_DISABLED,
            Self::Strict => MODE_STRICT,
            Self::Filter(_) => MODE_FILTER,
        }
    }

    /// `Seccomp_filters` in `/proc/<pid>/status`.
    pub fn filters(&self) -> usize {
        match self {
            Self::Filter(filter) => filter.depth,
            _ => 0,
        }
    }

    fn chain(&self) -> Option<&Arc<Filter>> {
        match self {
            Self::Filter(filter) => Some(filter),
            _ => None,
        }
    }

    /// `is_ancestor`: whether `other` has all of these filters, and maybe more.
    fn is_ancestor_of(&self, other: &Self) -> bool {
        match self {
            Self::Disabled => true,
            Self::Strict => false,
            Self::Filter(filter) => {
                let mut next = other.chain();
                while let Some(candidate) = next {
                    if Arc::ptr_eq(candidate, filter) {
                        return true;
                    }
                    next = candidate.previous.as_ref();
                }
                false
            }
        }
    }
}

/// Changes to the filters of several threads at once (Linux `siglock`).
static ASSIGN: SpinLock<()> = SpinLock::new(());

/// `bpf_check_classic`, `check_load_and_stores` and `seccomp_check_filter`.
fn verify(insns: &[Insn]) -> bool {
    let length = insns.len();
    // Memory words that hold something when the instruction is reached.
    let mut masks = alloc::vec![u16::MAX; length + 1];
    let mut valid = 0u16;
    for (pc, insn) in insns.iter().enumerate() {
        let left = length - pc - 1;
        let k = insn.k as usize;
        valid &= masks[pc];
        match insn.code {
            // ld [k]
            0x20 if insn.k & 3 == 0 && k < DATA_WORDS * 4 => {}
            // ld #len, ld #k, ldx #len, ldx #k, tax, txa
            0x80 | 0x00 | 0x81 | 0x01 | 0x07 | 0x87 => {}
            // ld M[k], ldx M[k]
            0x60 | 0x61 if k < BPF_MEMWORDS && valid & 1 << k != 0 => {}
            // st M[k], stx M[k]
            0x02 | 0x03 if k < BPF_MEMWORDS => valid |= 1 << k,
            // div #k, lsh #k, rsh #k
            0x34 if k != 0 => {}
            0x64 | 0x74 if k < 32 => {}
            // add, sub, mul, or, and, xor with #k; all of them with x; neg
            0x04 | 0x14 | 0x24 | 0x44 | 0x54 | 0xa4 => {}
            0x0c | 0x1c | 0x2c | 0x3c | 0x4c | 0x5c | 0x6c | 0x7c | 0xac | 0x84 => {}
            // ja
            0x05 if k < left => {
                masks[pc + 1 + k] &= valid;
                valid = u16::MAX;
            }
            // jeq, jgt, jge, jset with #k and x
            0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0x45 | 0x4d
                if usize::from(insn.jt) < left && usize::from(insn.jf) < left =>
            {
                masks[pc + 1 + usize::from(insn.jt)] &= valid;
                masks[pc + 1 + usize::from(insn.jf)] &= valid;
                valid = u16::MAX;
            }
            // ret #k, ret a
            0x06 | 0x16 => {}
            _ => return false,
        }
    }
    matches!(insns.last(), Some(insn) if matches!(insn.code, 0x06 | 0x16))
}

/// Run a verified program on the words of `struct seccomp_data`, of which
/// `load` may refuse to tell: then there is no result.
fn run(insns: &[Insn], load: impl Fn(usize) -> Option<u32>) -> Option<u32> {
    let (mut a, mut x) = (0u32, 0u32);
    let mut memory = [0u32; BPF_MEMWORDS];
    let mut pc = 0;
    loop {
        let insn = insns[pc];
        pc += 1;
        let source = if insn.code & 0x08 != 0 { x } else { insn.k };
        let k = insn.k as usize;
        match insn.code {
            0x20 => a = load(k / 4)?,
            0x80 => a = DATA_SIZE,
            0x00 => a = insn.k,
            0x60 => a = memory[k],
            0x81 => x = DATA_SIZE,
            0x01 => x = insn.k,
            0x61 => x = memory[k],
            0x02 => memory[k] = a,
            0x03 => memory[k] = x,
            0x04 | 0x0c => a = a.wrapping_add(source),
            0x14 | 0x1c => a = a.wrapping_sub(source),
            0x24 | 0x2c => a = a.wrapping_mul(source),
            // Dividing by zero ends the program with 0, which kills.
            0x34 | 0x3c => match a.checked_div(source) {
                Some(quotient) => a = quotient,
                None => return Some(0),
            },
            0x44 | 0x4c => a |= source,
            0x54 | 0x5c => a &= source,
            0x64 | 0x6c => a = a.wrapping_shl(source),
            0x74 | 0x7c => a = a.wrapping_shr(source),
            0x84 => a = a.wrapping_neg(),
            0xa4 | 0xac => a ^= source,
            0x05 => pc += k,
            0x07 => x = a,
            0x87 => a = x,
            0x06 => return Some(insn.k),
            0x16 => return Some(a),
            _ => {
                let taken = match insn.code & 0xf0 {
                    0x10 => a == source,
                    0x20 => a > source,
                    0x30 => a >= source,
                    _ => a & source != 0,
                };
                pc += usize::from(if taken { insn.jt } else { insn.jf });
            }
        }
    }
}

impl Filter {
    fn new(insns: Vec<Insn>, log: bool, previous: Option<Arc<Self>>) -> Self {
        let (depth, cost) = previous
            .as_ref()
            .map_or((0, 0), |older| (older.depth, older.cost + 4));
        let mut allowed = [0u64; CACHED / 64];
        for number in 0..CACHED {
            let (word, bit) = (number / 64, 1u64 << (number % 64));
            if previous
                .as_ref()
                .is_some_and(|older| older.allowed[word] & bit == 0)
            {
                continue;
            }
            // `seccomp_is_const_allow`: only the number and the architecture
            // are known.
            let known = |index| match index {
                0 => Some(number as u32),
                1 => Some(AUDIT_ARCH),
                _ => None,
            };
            if run(&insns, known) == Some(RET_ALLOW) {
                allowed[word] |= bit;
            }
        }
        Self {
            depth: depth + 1,
            cost: cost + insns.len(),
            insns,
            log,
            previous,
            allowed,
        }
    }

    /// `seccomp_run_filters`: the most severe result, of the newest filter that
    /// has it, and whether that filter wants it logged.
    fn evaluate(&self, number: u64, ip: u64, args: &[u64; 6]) -> (u32, bool) {
        if let Some(word) = self.allowed.get(number as usize / 64)
            && word & 1 << (number % 64) != 0
        {
            return (RET_ALLOW, false);
        }
        let mut data = [0u32; DATA_WORDS];
        data[0] = number as u32;
        data[1] = AUDIT_ARCH;
        for (pair, value) in data[2..]
            .chunks_exact_mut(2)
            .zip([&ip].into_iter().chain(args))
        {
            pair.copy_from_slice(&[*value as u32, (*value >> 32) as u32]);
        }
        let mut result = (RET_ALLOW, false);
        let mut next = Some(self);
        while let Some(filter) = next {
            let value = run(&filter.insns, |index| Some(data[index])).unwrap_or(0);
            if ((value & RET_ACTION) as i32) < (result.0 & RET_ACTION) as i32 {
                result = (value, filter.log);
            }
            next = filter.previous.as_deref();
        }
        result
    }
}

/// Called by the system call dispatcher before the real handler. The result of
/// a call that must not be made, if so.
pub fn pre_syscall(number: u64, args: [u64; 6]) -> Option<i64> {
    let task = sched::current()?;
    let filter = match task.seccomp() {
        Seccomp::Disabled => return None,
        Seccomp::Strict => {
            if [SYS_READ, SYS_WRITE, SYS_EXIT, SYS_RT_SIGRETURN].contains(&number) {
                return None;
            }
            drop(task);
            crate::sched::exit(signal::SIGKILL as i32);
        }
        Seccomp::Filter(filter) => filter,
    };
    let [_, ip] = task.user_position();
    let (value, log) = filter.evaluate(number, ip, &args);
    drop(filter);
    let (action, data) = (value & RET_ACTION, value & RET_DATA);
    if action == RET_ALLOW {
        return None;
    }
    let kills = matches!(action, RET_KILL_THREAD | RET_KILL_PROCESS);
    if log || kills || action == RET_LOG {
        let stats = task.stats();
        crate::kwarn!(
            "seccomp: pid={} syscall={number} ip={ip:#x} code={value:#x}",
            stats.tgid
        );
    }
    match action {
        RET_LOG => None,
        RET_ERRNO => Some(-i64::from(data.min(MAX_ERRNO))),
        RET_TRAP => {
            signal::force_seccomp(&task, number as u32, ip, data);
            // `syscall_rollback`: the handler sees the original registers.
            Some(if cfg!(target_arch = "x86_64") {
                number as i64
            } else {
                args[0] as i64
            })
        }
        // There is no tracer and no listener.
        RET_TRACE | RET_USER_NOTIF => Some(-abi::ENOSYS),
        RET_KILL_THREAD if sched::tasks_in_group(task.stats().tgid).len() > 1 => {
            drop(task);
            crate::sched::exit(signal::SIGSYS as i32)
        }
        _ => {
            drop(task);
            signal::force_fatal(signal::SIGSYS, true)
        }
    }
}

/// `seccomp_prepare_user_filter`. The order of the checks is part of the
/// interface: browsers recognize support for filters by the `EFAULT` for a
/// missing program, from a task that is not allowed to install any.
fn read_program(pointer: u64) -> Result<Vec<Insn>, i64> {
    let raw = uaccess::read_vec(pointer, 16, 16).map_err(|error| error.to_errno())?;
    let length = usize::from(u16::from_le_bytes([raw[0], raw[1]]));
    let program = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    if length == 0 || length > BPF_MAXINSNS {
        return Err(-abi::EINVAL);
    }
    if sched::current().is_some_and(|task| !task.no_new_privs())
        && !sched::cap::current_ns_capable(sched::cap::CAP_SYS_ADMIN)
    {
        return Err(-abi::EACCES);
    }
    if program == 0 {
        return Err(-abi::EINVAL);
    }
    let bytes = uaccess::read_vec(program, length * 8, BPF_MAXINSNS * 8)
        .map_err(|error| error.to_errno())?;
    let insns: Vec<Insn> = bytes
        .chunks_exact(8)
        .map(|raw| Insn {
            code: u16::from_le_bytes([raw[0], raw[1]]),
            jt: raw[2],
            jf: raw[3],
            k: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
        })
        .collect();
    if !verify(&insns) {
        return Err(-abi::EINVAL);
    }
    Ok(insns)
}

fn set_filter(flags: u32, pointer: u64) -> i64 {
    const KNOWN: u32 = FLAG_TSYNC
        | FLAG_LOG
        | FLAG_SPEC_ALLOW
        | FLAG_NEW_LISTENER
        | FLAG_TSYNC_ESRCH
        | FLAG_WAIT_KILLABLE_RECV;
    let listener = flags & FLAG_NEW_LISTENER != 0;
    if flags & !KNOWN != 0
        || (listener && flags & (FLAG_TSYNC | FLAG_TSYNC_ESRCH) == FLAG_TSYNC)
        || (!listener && flags & FLAG_WAIT_KILLABLE_RECV != 0)
    {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let insns = match read_program(pointer) {
        Ok(insns) => insns,
        Err(error) => return error,
    };
    if listener {
        return -abi::EOPNOTSUPP;
    }
    loop {
        let old = task.seccomp();
        let previous = match &old {
            Seccomp::Disabled => None,
            Seccomp::Strict => return -abi::EINVAL,
            Seccomp::Filter(filter) => Some(filter.clone()),
        };
        if previous.as_ref().map_or(0, |older| older.cost + 4) + insns.len() > MAX_INSNS_PER_PATH {
            return -abi::ENOMEM;
        }
        // Takes a while, so it is made without the lock.
        let filter = Filter::new(insns.clone(), flags & FLAG_LOG != 0, previous);
        let new = Seccomp::Filter(Arc::new(filter));
        let me = task.stats();
        let others: Vec<TaskRef> = if flags & FLAG_TSYNC != 0 {
            sched::tasks_in_group(me.tgid)
        } else {
            Vec::new()
        };
        let guard = ASSIGN.lock();
        // Another thread may have synchronized this one meanwhile.
        if !(old.is_ancestor_of(&task.seccomp()) && task.seccomp().is_ancestor_of(&old)) {
            continue;
        }
        let others = || others.iter().filter(|other| other.stats().tid != me.tid);
        if let Some(stuck) = others().find(|other| !other.seccomp().is_ancestor_of(&old)) {
            if flags & FLAG_TSYNC_ESRCH != 0 {
                return -abi::ESRCH;
            }
            return task.ns_proxy().pid.nr(stuck.stats().ltid) as i64;
        }
        for other in others() {
            other.set_seccomp(new.clone());
            if task.no_new_privs() {
                other.set_no_new_privs(true);
            }
        }
        task.set_seccomp(new);
        drop(guard);
        return 0;
    }
}

/// For a new thread: `creator` may have been given filters after it handed on
/// its own, but before the new thread could be found.
pub fn settle(creator: &TaskRef) {
    let Some(task) = sched::current() else {
        return;
    };
    let _guard = ASSIGN.lock();
    let filters = creator.seccomp();
    if filters.mode() != MODE_DISABLED && task.seccomp().is_ancestor_of(&filters) {
        task.set_seccomp(filters);
        if creator.no_new_privs() {
            task.set_no_new_privs(true);
        }
    }
}

fn set_strict() -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    if task.seccomp().mode() == MODE_FILTER {
        return -abi::EINVAL;
    }
    task.set_seccomp(Seccomp::Strict);
    0
}

fn action_available(pointer: u64) -> i64 {
    match uaccess::read_value::<u32>(pointer) {
        Ok(
            RET_KILL_PROCESS | RET_KILL_THREAD | RET_TRAP | RET_ERRNO | RET_TRACE | RET_LOG
            | RET_ALLOW,
        ) => 0,
        Ok(_) => -abi::EOPNOTSUPP,
        Err(error) => error.to_errno(),
    }
}

/// `prctl(PR_SET_SECCOMP)`
pub fn legacy(mode: u64, pointer: u64) -> i64 {
    match mode as i64 {
        MODE_STRICT => set_strict(),
        MODE_FILTER => set_filter(0, pointer),
        _ => -abi::EINVAL,
    }
}

/// `prctl(PR_GET_SECCOMP)`
pub fn mode() -> i64 {
    sched::current().map_or(MODE_DISABLED, |task| task.seccomp().mode())
}

pub fn syscall(operation: u64, flags: u64, argument: u64) -> i64 {
    match (operation as u32, flags as u32) {
        (SET_MODE_STRICT, 0) if argument == 0 => set_strict(),
        (SET_MODE_FILTER, flags) => set_filter(flags, argument),
        (GET_ACTION_AVAIL, 0) => action_available(argument),
        (GET_NOTIF_SIZES, 0) => {
            // `struct seccomp_notif`, `seccomp_notif_resp` and `seccomp_data`.
            let sizes = [80u16, 24, DATA_SIZE as u16];
            uaccess::write_value(argument, &sizes).map_or_else(|error| error.to_errno(), |()| 0)
        }
        _ => -abi::EINVAL,
    }
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    use crate::syscall::numbers::{SYS_GETPID, SYS_GETPPID};
    let insn = |code, jt, jf, k| Insn { code, jt, jf, k };
    // Refuse one call, or one value of its first argument, and allow the rest.
    let refuse = |number: u64, value| {
        alloc::vec![
            insn(0x20, 0, 0, 0),
            insn(0x15, 0, 1, number as u32),
            insn(0x06, 0, 0, value),
            insn(0x06, 0, 0, RET_ALLOW),
        ]
    };
    let argument = alloc::vec![
        insn(0x20, 0, 0, 16),
        insn(0x15, 0, 1, 7),
        insn(0x06, 0, 0, RET_TRAP | 9),
        insn(0x06, 0, 0, RET_ALLOW),
    ];
    let first = refuse(SYS_GETPID, RET_ERRNO | 1);
    assert!(verify(&first) && verify(&argument));
    let old = Arc::new(Filter::new(first, false, None));
    assert_eq!(old.evaluate(SYS_GETPID, 0, &[0; 6]).0, RET_ERRNO | 1);
    assert_eq!(old.evaluate(SYS_GETPPID, 0, &[0; 6]).0, RET_ALLOW);
    assert_ne!(old.allowed[SYS_GETPPID as usize / 64], 0);
    // The newest of equally severe results counts, and the most severe one.
    let new = Filter::new(refuse(SYS_GETPID, RET_ERRNO | 2), true, Some(old.clone()));
    assert_eq!(new.evaluate(SYS_GETPID, 0, &[7; 6]), (RET_ERRNO | 2, true));
    let new = Arc::new(Filter::new(argument, false, Some(Arc::new(new))));
    assert_eq!(new.depth, 3);
    assert_eq!(new.allowed, [0; CACHED / 64]);
    assert_eq!(new.evaluate(SYS_GETPID, 0, &[7; 6]).0, RET_TRAP | 9);
    assert_eq!(new.evaluate(SYS_GETPPID, 0, &[1; 6]).0, RET_ALLOW);
    let (old, new) = (Seccomp::Filter(old), Seccomp::Filter(new));
    assert!(old.is_ancestor_of(&new) && !new.is_ancestor_of(&old));
    // Programs that Linux refuses: no return at the end, a jump out of it, an
    // unaligned load, memory that was never written, a shift too far.
    for bad in [
        insn(0x20, 0, 0, 0),
        insn(0x05, 0, 0, 1),
        insn(0x20, 0, 0, 2),
        insn(0x60, 0, 0, 0),
        insn(0x64, 0, 0, 32),
        insn(0x34, 0, 0, 0),
    ] {
        let end = insn(0x06, 0, 0, RET_ALLOW);
        assert!(!verify(&[bad]) && verify(&[end]));
        assert!(bad.k == 0 && bad.code == 0x20 || !verify(&[bad, end]));
    }
}

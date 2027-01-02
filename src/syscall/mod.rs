/*
 *
 *       src/syscall/mod.rs
 *       Architecture-independent Linux ABI system call dispatcher
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux ABI system call dispatcher integrated with the VFS and scheduler subsystems.

pub mod identity;
#[cfg(feature = "modules")]
mod kmod;
pub(crate) mod landlock;
mod linux;
pub(crate) mod rseq;
pub(crate) use linux::{core_limit, drop_limits, mark_core_helper, rss_limit, soft_limit};
pub use linux::{
    current_nofile_limit, current_stack_limit, flock_release, format_proc_limits, inherit_limits,
    release_process_locks,
};
mod fsops;
mod kcmp;
mod memory;
mod metadata;
mod newmount;
pub mod numbers;
pub mod posix_timers;
mod prctl;
mod process;
pub(crate) mod ptrace;
pub use process::install_pidfd;
mod system;

use crate::{
    kwarn, sched,
    user::uaccess::{self, IoBuffer, UserPath},
    vfs::{
        self, FdEntry, VfsError,
        abi::{self, IoVec, LinuxStat, LinuxStatFs},
    },
};
use alloc::{string::String, vec};
use core::sync::atomic::{AtomicI32, Ordering};
use numbers::*;

static LAST_USER_EXIT_CODE: AtomicI32 = AtomicI32::new(-1);

pub fn last_user_exit_code() -> i32 {
    LAST_USER_EXIT_CODE.load(Ordering::Acquire)
}

/// Boot self-tests sleep here until a user test program reports its exit.
static EXIT_CODE_WAIT: sched::WaitQueueHead = sched::WaitQueueHead::new();

/// Called from the exit syscall and user-fault paths, never with a scheduler
/// lock held.
pub fn set_last_user_exit_code(code: i32) {
    LAST_USER_EXIT_CODE.store(code, Ordering::Release);
    EXIT_CODE_WAIT.wake_all();
}

/// Self-test helper: wait until a user program exits with `code`, or the
/// wall-clock timeout passes. Returns whether the code was observed.
pub fn wait_user_exit_code(code: i32, timeout_micros: u64) -> bool {
    let deadline = crate::time::uptime_micros().saturating_add(timeout_micros);
    EXIT_CODE_WAIT.wait_event(|| last_user_exit_code() == code, false, Some(deadline))
        == sched::WaitResult::Ready
}

#[cfg(target_arch = "x86_64")]
#[unsafe(no_mangle)]
/// Returns nonzero when the frame needs IRETQ rather than SYSRETQ.
pub extern "C" fn spacekernel_syscall_c(frame: *mut crate::arch::TrapFrame) -> u64 {
    // SAFETY: the assembly entry passes its live saved-register frame.
    let frame = unsafe { &mut *frame };
    crate::arch::set_in_kernel(1);
    crate::arch::enable_interrupts();
    sched::with_current(|task| task.set_user_position(frame.rsp, frame.rip));
    if frame.gpr.rax == SYS_RT_SIGRETURN {
        crate::signal::rt_sigreturn(frame);
    } else {
        // A CPU-local frame pointer can belong to a different task after
        // preemption. Only clone-family syscalls capture the frame on x86.
        let cloning = matches!(frame.gpr.rax, SYS_FORK | SYS_VFORK | SYS_CLONE | SYS_CLONE3);
        if cloning && let Some(task) = sched::current() {
            task.set_syscall_frame(frame as *mut _ as usize);
        }
        let result = dispatch(
            frame.gpr.rax,
            frame.gpr.rdi,
            frame.gpr.rsi,
            frame.gpr.rdx,
            frame.gpr.r10,
            frame.gpr.r8,
            frame.gpr.r9,
        );
        if cloning && let Some(task) = sched::current() {
            task.set_syscall_frame(0);
        }
        if result == -crate::signal::ERESTARTSYS {
            crate::signal::restart_syscall(frame)
        } else {
            frame.gpr.rax = result as u64;
        }
    }
    crate::arch::disable_interrupts();
    crate::signal::exit_to_user(frame);
    crate::arch::set_in_kernel(0);
    u64::from(!frame.sysret_ok())
}

#[cfg(target_arch = "aarch64")]
#[unsafe(no_mangle)]
pub extern "C" fn spacekernel_syscall_c(frame: *mut crate::arch::TrapFrame) {
    // SAFETY: vector.S passes its live 272-byte trap frame on this task's stack.
    let frame = unsafe { &mut *frame };
    crate::fpu::disable_current();
    crate::arch::enable_interrupts();
    let nr = frame.x[8];
    sched::with_current(|task| task.set_user_position(frame.sp, frame.elr));
    if nr == SYS_RT_SIGRETURN {
        crate::signal::rt_sigreturn(frame);
    } else {
        let task = sched::current();
        if let Some(ref task) = task {
            task.set_syscall_frame(frame as *mut crate::arch::TrapFrame as usize);
        }
        let result = dispatch(
            nr, frame.x[0], frame.x[1], frame.x[2], frame.x[3], frame.x[4], frame.x[5],
        );
        if let Some(ref task) = task {
            task.set_syscall_frame(0);
        }
        if result == -crate::signal::ERESTARTSYS {
            crate::signal::restart_syscall(frame)
        } else {
            frame.x[0] = result as u64;
        }
    }
    crate::arch::disable_interrupts();
    crate::signal::exit_to_user(frame);
    // SAFETY: this CPU owns the task and interrupts are masked until ERET.
    unsafe {
        let _ = crate::fpu::enable_user();
    }
}

#[cfg(target_arch = "riscv64")]
#[unsafe(no_mangle)]
pub extern "C" fn spacekernel_syscall_c(frame: *mut crate::arch::TrapFrame) {
    // SAFETY: vector.S passes its live 272-byte trap frame on this task's stack.
    let frame = unsafe { &mut *frame };
    crate::fpu::disable_current();
    crate::arch::enable_interrupts();
    let nr = frame.a7;
    sched::with_current(|task| task.set_user_position(frame.sp, frame.sepc));
    if nr == SYS_RT_SIGRETURN {
        crate::signal::rt_sigreturn(frame);
    } else {
        let task = sched::current();
        if let Some(ref task) = task {
            task.set_syscall_frame(frame as *mut crate::arch::TrapFrame as usize);
        }
        let result = dispatch(
            nr, frame.a0, frame.a1, frame.a2, frame.a3, frame.a4, frame.a5,
        );
        if let Some(ref task) = task {
            task.set_syscall_frame(0);
        }
        if result == -crate::signal::ERESTARTSYS {
            crate::signal::restart_syscall(frame)
        } else {
            frame.a0 = result as u64;
        }
    }
    crate::arch::disable_interrupts();
    crate::signal::exit_to_user(frame);
    // SAFETY: this CPU owns the task and interrupts are masked until SRET.
    unsafe {
        let _ = crate::fpu::enable_user();
    }
}

/// Kernel command line syscall tracing, a debugging aid for finding which
/// call a userspace error message or hang hides:
/// `syscall.trace_errno=<n>` logs every call that fails with errno `n`;
/// `syscall.trace_pid=<pid>` logs every call the process makes (strace-like).
static TRACE_ERRNO: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(-1);
static TRACE_PID: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(-1);
static TRACE_ACTIVE: core::sync::atomic::AtomicI8 = core::sync::atomic::AtomicI8::new(-1);

#[cold]
fn init_trace_active() -> bool {
    let errno = trace_setting(&TRACE_ERRNO, "syscall.trace_errno=");
    let pid = trace_setting(&TRACE_PID, "syscall.trace_pid=");
    let active = errno > 0 || pid > 0;
    TRACE_ACTIVE.store(i8::from(active), Ordering::Release);
    active
}

#[inline]
fn trace_active() -> bool {
    let value = TRACE_ACTIVE.load(Ordering::Relaxed);
    if value >= 0 {
        value != 0
    } else {
        init_trace_active()
    }
}

fn trace_setting(slot: &core::sync::atomic::AtomicI64, key: &str) -> i64 {
    use core::sync::atomic::Ordering::Relaxed;
    let mut value = slot.load(Relaxed);
    if value == -1 {
        value = crate::boot::cmdline()
            .split_whitespace()
            .find_map(|arg| arg.strip_prefix(key))
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        slot.store(value, Relaxed);
    }
    value
}

/// With `syscall.trace_pid`, also note entry, so a call that blocks shows.
fn trace_enter(num: u64) {
    let pid = trace_setting(&TRACE_PID, "syscall.trace_pid=");
    if pid <= 0 {
        return;
    }
    if let Some(task) = sched::current() {
        let stats = task.stats();
        if stats.tgid == pid as u64 {
            crate::kinfo!("trace: {}/{} enter {}", stats.tgid, stats.tid, num);
        }
    }
}

fn trace_syscall(num: u64, args: [u64; 6], result: i64) {
    let errno = trace_setting(&TRACE_ERRNO, "syscall.trace_errno=");
    let pid = trace_setting(&TRACE_PID, "syscall.trace_pid=");
    if errno <= 0 && pid <= 0 {
        return;
    }
    let Some(task) = sched::current() else {
        return;
    };
    let stats = task.stats();
    if !((errno > 0 && result == -errno) || (pid > 0 && stats.tgid == pid as u64)) {
        return;
    }
    let len = stats
        .comm
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(stats.comm.len());
    let comm = String::from_utf8_lossy(&stats.comm[..len]);
    crate::kinfo!(
        "trace: {}[{}/{}] syscall {}({:#x}, {:#x}, {:#x}, {:#x}) = {}",
        comm,
        stats.tgid,
        stats.tid,
        num,
        args[0],
        args[1],
        args[2],
        args[3],
        result
    );
}

pub fn dispatch(num: u64, arg0: u64, arg1: u64, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i64 {
    let tif = sched::with_current(|task| {
        task.set_cur_syscall(num, [arg0, arg1, arg2, arg3, arg4, arg5]);
        task.tif_flags()
    })
    .unwrap_or(0);
    let traced = tif & sched::task::TIF_PTRACE != 0;
    if traced {
        ptrace::syscall(num, [arg0, arg1, arg2, arg3, arg4, arg5], None);
    }
    if tif & sched::task::TIF_SECCOMP != 0
        && let Some(result) = crate::seccomp::pre_syscall(num, [arg0, arg1, arg2, arg3, arg4, arg5])
    {
        if traced {
            ptrace::syscall(num, [arg0, arg1, arg2, arg3, arg4, arg5], Some(result));
        }
        sched::with_current(|task| task.clear_cur_syscall());
        return result;
    }
    let tracing = trace_active();
    if tracing {
        trace_enter(num);
    }
    let result = dispatch_inner(num, arg0, arg1, arg2, arg3, arg4, arg5);
    if traced {
        ptrace::syscall(num, [arg0, arg1, arg2, arg3, arg4, arg5], Some(result));
    }
    sched::with_current(|task| task.clear_cur_syscall());
    if tracing {
        trace_syscall(num, [arg0, arg1, arg2, arg3, arg4, arg5], result);
    }
    result
}

fn dispatch_inner(
    num: u64,
    arg0: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
) -> i64 {
    match num {
        // Core File I/O
        SYS_READ => sys_read(arg0 as i32, arg1 as *mut u8, arg2 as usize),
        SYS_WRITE => sys_write(arg0 as i32, arg1 as *const u8, arg2 as usize),
        SYS_OPENAT => sys_openat(arg0 as i32, arg1 as *const u8, arg2 as u32, arg3 as u32),
        SYS_OPENAT2 => sys_openat2(arg0 as i32, arg1 as *const u8, arg2, arg3 as usize),
        SYS_CLOSE => sys_close(arg0 as i32),
        SYS_LSEEK => sys_lseek(arg0 as i32, arg1 as i64, arg2 as u32),
        SYS_PREAD64 => sys_pread64(arg0 as i32, arg1 as *mut u8, arg2 as usize, arg3),
        SYS_PWRITE64 => sys_pwrite64(arg0 as i32, arg1 as *const u8, arg2 as usize, arg3),
        SYS_READV => sys_readv(arg0 as i32, arg1 as *const IoVec, arg2 as usize),
        SYS_WRITEV => sys_writev(arg0 as i32, arg1 as *const IoVec, arg2 as usize),

        // Descriptor Management & Pipes
        SYS_DUP => sys_dup(arg0 as i32),
        SYS_DUP3 => sys_dup3(arg0 as i32, arg1 as i32, arg2 as u32),
        SYS_PIPE2 => sys_pipe2(arg0 as *mut i32, arg1 as u32),
        SYS_EVENTFD2 => crate::ipc::eventfd2(arg0 as u32, arg1 as u32),
        SYS_SOCKETPAIR => crate::ipc::socketpair(arg0, arg1, arg2, arg3),
        // No CONFIG_KEYS or CONFIG_BPF_SYSCALL equivalent is enabled.
        SYS_KEYCTL => -abi::ENOSYS,
        SYS_BPF => crate::bpf::sys_bpf(arg0 as u32, arg1, arg2 as u32),
        SYS_SENDMMSG => crate::ipc::sendmmsg(arg0, arg1, arg2 as u32, arg3),
        SYS_SENDMSG => crate::ipc::sendmsg(arg0, arg1, arg2),
        SYS_RECVMSG => crate::ipc::recvmsg(arg0, arg1, arg2),
        SYS_SHUTDOWN => crate::ipc::shutdown(arg0, arg1 as u32),
        SYS_SOCKET => crate::ipc::socket(arg0, arg1, arg2),
        SYS_BIND => crate::ipc::bind(arg0, arg1, arg2),
        SYS_LISTEN => crate::ipc::listen(arg0, arg1),
        SYS_CONNECT => crate::ipc::connect(arg0, arg1, arg2),
        SYS_ACCEPT => crate::ipc::accept4(arg0, arg1, arg2, 0),
        SYS_ACCEPT4 => crate::ipc::accept4(arg0, arg1, arg2, arg3),
        SYS_GETSOCKNAME => crate::ipc::getsockname(arg0, arg1, arg2),
        SYS_GETPEERNAME => crate::ipc::getpeername(arg0, arg1, arg2),
        SYS_SENDTO => crate::ipc::sendto(arg0, arg1, arg2, arg3, arg4, arg5),
        SYS_RECVFROM => crate::ipc::recvfrom(arg0, arg1, arg2, arg3, arg4, arg5),
        SYS_SETSOCKOPT => crate::ipc::setsockopt(arg0, arg1, arg2, arg3, arg4),
        SYS_GETSOCKOPT => crate::ipc::getsockopt(arg0, arg1, arg2, arg3, arg4),
        SYS_FCNTL => sys_fcntl(arg0 as i32, arg1 as u32, arg2),
        SYS_IOCTL => sys_ioctl(arg0 as i32, arg1 as u32, arg2),

        // Metadata, Directories & Links
        SYS_FSTAT => sys_fstat(arg0 as i32, arg1 as *mut LinuxStat),
        SYS_NEWFSTATAT => sys_newfstatat(
            arg0 as i32,
            arg1 as *const u8,
            arg2 as *mut LinuxStat,
            arg3 as u32,
        ),
        #[cfg(target_arch = "x86_64")]
        SYS_GETDENTS => sys_getdents(arg0 as i32, arg1, arg2 as u32, true),
        SYS_GETDENTS64 => sys_getdents(arg0 as i32, arg1, arg2 as u32, false),
        SYS_SYNC_FILE_RANGE => {
            sys_sync_file_range(arg0 as i32, arg1 as i64, arg2 as i64, arg3 as u32)
        }
        SYS_RECVMMSG => crate::ipc::recvmmsg(
            arg0 as u32 as u64,
            arg1,
            arg2 as u32,
            arg3 as u32 as u64,
            arg4,
        ),
        SYS_PIDFD_GETFD => process::pidfd_getfd(arg0 as i32, arg1 as i32, arg2 as u32),
        SYS_LANDLOCK_CREATE_RULESET => {
            landlock::create(arg0, arg1, arg2 as u32).unwrap_or_else(|e| e.to_errno())
        }
        SYS_LANDLOCK_ADD_RULE => landlock::add(arg0 as i32, arg1 as u32, arg2, arg3 as u32)
            .unwrap_or_else(|e| e.to_errno()),
        SYS_LANDLOCK_RESTRICT_SELF => {
            landlock::restrict(arg0 as i32, arg1 as u32).unwrap_or_else(|e| e.to_errno())
        }
        SYS_USERFAULTFD => crate::ipc::userfaultfd::create(arg0 as u32),
        SYS_MSEAL => memory::mseal(arg0, arg1, arg2),
        SYS_MKDIRAT => sys_mkdirat(arg0 as i32, arg1 as *const u8, arg2 as u32),
        SYS_UNLINKAT => sys_unlinkat(arg0 as i32, arg1 as *const u8, arg2 as u32),
        SYS_SYMLINKAT => sys_symlinkat(arg0 as *const u8, arg1 as i32, arg2 as *const u8),
        SYS_READLINKAT => sys_readlinkat(
            arg0 as i32,
            arg1 as *const u8,
            arg2 as *mut u8,
            arg3 as usize,
        ),
        SYS_FACCESSAT => sys_faccessat(arg0 as i32, arg1 as *const u8, arg2 as u32, arg3 as u32),
        SYS_FTRUNCATE => sys_ftruncate(arg0 as i32, arg1),
        SYS_GETCWD => sys_getcwd(arg0 as *mut u8, arg1 as usize),
        SYS_CHDIR => sys_chdir(arg0 as *const u8),

        // Filesystem & Sync
        SYS_FSYNC => sys_fsync(arg0 as i32),
        SYS_SYNC => {
            let _ = crate::mm::page_cache::sync_all();
            vfs::sync_all();
            0
        }
        SYS_STATFS => sys_statfs(arg0 as *const u8, arg1 as *mut LinuxStatFs),
        SYS_FSTATFS => sys_fstatfs(arg0 as i32, arg1 as *mut LinuxStatFs),
        SYS_MOUNT => sys_mount(
            arg0 as *const u8,
            arg1 as *const u8,
            arg2 as *const u8,
            arg3,
            arg4,
        ),
        SYS_UMOUNT2 => sys_umount2(arg0 as *const u8, arg1 as u32),
        SYS_PIVOT_ROOT => sys_pivot_root(arg0 as *const u8, arg1 as *const u8),

        // Legacy x86_64 non-*at syscalls
        #[cfg(target_arch = "x86_64")]
        SYS_OPEN => sys_openat(abi::AT_FDCWD, arg0 as *const u8, arg1 as u32, arg2 as u32),
        #[cfg(target_arch = "x86_64")]
        SYS_CREAT => sys_openat(
            abi::AT_FDCWD,
            arg0 as *const u8,
            abi::O_CREAT | abi::O_WRONLY | abi::O_TRUNC,
            arg1 as u32,
        ),
        #[cfg(target_arch = "x86_64")]
        SYS_STAT => sys_newfstatat(abi::AT_FDCWD, arg0 as *const u8, arg1 as *mut LinuxStat, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_LSTAT => sys_newfstatat(
            abi::AT_FDCWD,
            arg0 as *const u8,
            arg1 as *mut LinuxStat,
            abi::AT_SYMLINK_NOFOLLOW,
        ),
        #[cfg(target_arch = "x86_64")]
        SYS_ACCESS => sys_faccessat(abi::AT_FDCWD, arg0 as *const u8, arg1 as u32, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_DUP2 => sys_dup2(arg0 as i32, arg1 as i32),
        #[cfg(target_arch = "x86_64")]
        SYS_PIPE => sys_pipe2(arg0 as *mut i32, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_MKDIR => sys_mkdirat(abi::AT_FDCWD, arg0 as *const u8, arg1 as u32),
        #[cfg(target_arch = "x86_64")]
        SYS_RMDIR => sys_unlinkat(abi::AT_FDCWD, arg0 as *const u8, abi::AT_REMOVEDIR),
        #[cfg(target_arch = "x86_64")]
        SYS_UNLINK => sys_unlinkat(abi::AT_FDCWD, arg0 as *const u8, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_SYMLINK => sys_symlinkat(arg0 as *const u8, abi::AT_FDCWD, arg1 as *const u8),
        #[cfg(target_arch = "x86_64")]
        SYS_READLINK => sys_readlinkat(
            abi::AT_FDCWD,
            arg0 as *const u8,
            arg1 as *mut u8,
            arg2 as usize,
        ),

        // Process, Memory & Scheduling
        SYS_GETPID => process::getpid(),
        SYS_GETTID => process::gettid(),
        SYS_GETPPID => process::getppid(),
        SYS_GETUID => identity::getuid(),
        SYS_GETEUID => identity::geteuid(),
        SYS_GETGID => identity::getgid(),
        SYS_GETEGID => identity::getegid(),
        SYS_SETUID => identity::setuid(arg0 as u32),
        SYS_SETGID => identity::setgid(arg0 as u32),
        SYS_SETREUID => identity::setreuid(arg0 as u32, arg1 as u32),
        SYS_SETREGID => identity::setregid(arg0 as u32, arg1 as u32),
        SYS_SETRESUID => identity::setresuid(arg0 as u32, arg1 as u32, arg2 as u32),
        SYS_GETRESUID => identity::getresuid(arg0, arg1, arg2),
        SYS_SETRESGID => identity::setresgid(arg0 as u32, arg1 as u32, arg2 as u32),
        SYS_GETRESGID => identity::getresgid(arg0, arg1, arg2),
        SYS_SETFSUID => identity::setfsuid(arg0 as u32),
        SYS_SETFSGID => identity::setfsgid(arg0 as u32),
        SYS_GETGROUPS => identity::getgroups(arg0 as u32, arg1),
        SYS_SETGROUPS => identity::setgroups(arg0 as u32, arg1),
        SYS_UMASK => identity::umask(arg0 as u32),
        SYS_SCHED_GETAFFINITY => identity::sched_getaffinity(arg0, arg1 as u32, arg2),
        SYS_SCHED_SETAFFINITY => identity::sched_setaffinity(arg0, arg1 as u32, arg2),
        SYS_UNAME => system::uname(arg0),
        SYS_SETHOSTNAME => system::sethostname(arg0, arg1),
        SYS_SETDOMAINNAME => system::setdomainname(arg0, arg1),
        SYS_PRCTL => prctl::prctl(arg0, arg1, arg2, arg3, arg4),
        SYS_SENDFILE => sys_sendfile(arg0 as i32, arg1 as i32, arg2, arg3 as usize),
        SYS_TEE => sys_splice(
            arg0 as i32,
            0,
            arg1 as i32,
            0,
            arg2 as usize,
            arg3 as u32,
            true,
        ),
        SYS_VMSPLICE => sys_vmsplice(
            arg0 as i32,
            arg1 as *const IoVec,
            arg2 as usize,
            arg3 as u32,
        ),
        SYS_SPLICE => sys_splice(
            arg0 as i32,
            arg1,
            arg2 as i32,
            arg3,
            arg4 as usize,
            arg5 as u32,
            false,
        ),
        SYS_RT_SIGACTION => crate::signal::rt_sigaction(arg0, arg1, arg2, arg3),
        SYS_RT_SIGPROCMASK => crate::signal::rt_sigprocmask(arg0, arg1, arg2, arg3),
        SYS_RT_SIGPENDING => crate::signal::rt_sigpending(arg0, arg1),
        SYS_RT_SIGSUSPEND => crate::signal::rt_sigsuspend(arg0, arg1),
        SYS_SIGALTSTACK => crate::signal::sigaltstack(arg0, arg1),
        SYS_RT_SIGQUEUEINFO => crate::signal::rt_sigqueueinfo(arg0 as i32, arg1 as u32, arg2),
        SYS_KILL => crate::signal::kill(arg0 as i32 as i64, arg1),
        SYS_TKILL => crate::signal::tkill(arg0, arg1),
        SYS_TGKILL => crate::signal::tgkill(arg0, arg1, arg2),
        #[cfg(target_arch = "x86_64")]
        SYS_PAUSE => crate::signal::pause(),
        SYS_SETPGID => process::setpgid(arg0 as i32 as i64, arg1 as i32 as i64),
        SYS_GETPGID => process::getpgid(arg0 as i32 as i64),
        SYS_SETSID => process::setsid(),
        SYS_GETSID => process::getsid(arg0 as i32 as i64),
        SYS_MEMFD_CREATE => crate::ipc::memfd_create(arg0, arg1 as u32),
        SYS_PIDFD_OPEN => process::pidfd_open(arg0 as i32 as i64, arg1 as u32),
        #[cfg(target_arch = "x86_64")]
        SYS_GETPGRP => process::getpgid(0),
        SYS_NAME_TO_HANDLE_AT => {
            fsops::name_to_handle_at(arg0 as i32, arg1, arg2, arg3, arg4 as u32)
        }
        SYS_COPY_FILE_RANGE => fsops::copy_file_range(
            arg0 as i32,
            arg1,
            arg2 as i32,
            arg3,
            arg4 as usize,
            arg5 as u32,
        ),
        SYS_OPEN_TREE => newmount::open_tree(arg0 as i32, arg1, arg2 as u32),
        SYS_OPEN_TREE_ATTR => {
            newmount::open_tree_attr(arg0 as i32, arg1, arg2 as u32, arg3, arg4 as usize)
        }
        SYS_MOVE_MOUNT => newmount::move_mount(arg0 as i32, arg1, arg2 as i32, arg3, arg4 as u32),
        SYS_FSOPEN => newmount::fsopen(arg0, arg1 as u32),
        SYS_FSCONFIG => newmount::fsconfig(arg0 as i32, arg1 as u32, arg2, arg3, arg4 as i32),
        SYS_FSMOUNT => newmount::fsmount(arg0 as i32, arg1 as u32, arg2),
        SYS_FSPICK => newmount::fspick(arg0 as i32, arg1, arg2 as u32),
        SYS_MOUNT_SETATTR => {
            newmount::mount_setattr(arg0 as i32, arg1, arg2 as u32, arg3, arg4 as usize)
        }
        SYS_PIDFD_SEND_SIGNAL => {
            process::pidfd_send_signal(arg0 as i32, arg1 as i32, arg2, arg3 as u32)
        }
        SYS_EPOLL_CREATE1 => crate::ipc::epoll_create1(arg0 as u32),
        #[cfg(target_arch = "x86_64")]
        SYS_EPOLL_CREATE => crate::ipc::epoll_create(arg0 as i32),
        SYS_EPOLL_CTL => crate::ipc::epoll_ctl(arg0, arg1 as u32, arg2 as i32, arg3),
        #[cfg(target_arch = "x86_64")]
        SYS_EPOLL_WAIT => crate::ipc::epoll_wait(arg0, arg1, arg2 as u32, arg3 as i32 as i64),
        SYS_EPOLL_PWAIT => {
            crate::ipc::epoll_pwait(arg0, arg1, arg2 as u32, arg3 as i32 as i64, arg4, arg5)
        }
        #[cfg(target_arch = "x86_64")]
        SYS_SIGNALFD => crate::ipc::signalfd(arg0 as i32 as i64, arg1, arg2),
        SYS_SIGNALFD4 => crate::ipc::signalfd4(arg0 as i32 as i64, arg1, arg2, arg3 as u32),
        SYS_TIMERFD_CREATE => crate::ipc::timerfd_create(arg0 as u32, arg1 as u32),
        SYS_TIMERFD_SETTIME => crate::ipc::timerfd_settime(arg0, arg1 as u32, arg2, arg3),
        SYS_TIMERFD_GETTIME => crate::ipc::timerfd_gettime(arg0, arg1),
        SYS_FUTEX_WAITV => {
            crate::ipc::futex::waitv(arg0, arg1 as u32, arg2 as u32, arg3, arg4 as u32)
        }
        SYS_FUTEX => {
            crate::ipc::futex::futex(arg0, arg1 as u32, arg2 as u32, arg3, arg4, arg5 as u32)
        }
        SYS_WAIT4 => process::wait4(arg0 as i32 as i64, arg1, arg2 as u32, arg3),
        SYS_WAITID => process::waitid(arg0 as u32, arg1 as u32, arg2, arg3 as u32, arg4),
        #[cfg(target_arch = "x86_64")]
        SYS_CLONE => process::clone(arg0, arg1, arg2, arg3, arg4),
        // Linux CONFIG_CLONE_BACKWARDS on aarch64 and riscv64:
        // raw clone(flags, newsp, parent_tidptr, tls, child_tidptr).
        #[cfg(not(target_arch = "x86_64"))]
        SYS_CLONE => process::clone(arg0, arg1, arg2, arg4, arg3),
        SYS_UNSHARE => process::unshare(arg0),
        SYS_SETNS => crate::sched::ns::setns(arg0 as i32, arg1 as i32),
        SYS_SWAPON => crate::block::zram::sys_swapon(arg0, arg1 as i32),
        SYS_SWAPOFF => crate::block::zram::sys_swapoff(arg0),
        SYS_IO_URING_SETUP => crate::ipc::io_uring::io_uring_setup(arg0 as u32, arg1),
        SYS_IO_URING_ENTER => crate::ipc::io_uring::io_uring_enter(
            arg0 as u32,
            arg1 as u32,
            arg2 as u32,
            arg3 as u32,
            arg4,
            arg5 as usize,
        ),
        SYS_IO_URING_REGISTER => {
            crate::ipc::io_uring::io_uring_register(arg0 as u32, arg1 as u32, arg2, arg3 as u32)
        }
        SYS_SECCOMP => crate::seccomp::syscall(arg0, arg1, arg2),
        #[cfg(target_arch = "x86_64")]
        SYS_FORK => process::fork(),
        SYS_SCHED_YIELD => sys_sched_yield(),
        SYS_NANOSLEEP => sys_nanosleep(arg0),
        SYS_EXIT => sys_exit(arg0 as i32, false),
        SYS_EXIT_GROUP => sys_exit(arg0 as i32, true),
        SYS_SET_TID_ADDRESS => sys_set_tid_address(arg0),
        #[cfg(target_arch = "x86_64")]
        SYS_MKNOD => metadata::mknodat(abi::AT_FDCWD, arg0, arg1 as u32, arg2),
        SYS_MKNODAT => metadata::mknodat(arg0 as i32, arg1, arg2 as u32, arg3),
        SYS_FCHMOD => metadata::fchmod(arg0 as i32, arg1 as u32),
        SYS_FCHMODAT2 => metadata::fchmodat(arg0 as i32, arg1, arg2 as u32, arg3 as u32),
        SYS_FCHMODAT => metadata::fchmodat(arg0 as i32, arg1, arg2 as u32, 0),
        SYS_FCHOWN => metadata::fchown(arg0 as i32, arg1 as u32, arg2 as u32),
        SYS_FCHOWNAT => {
            metadata::fchownat(arg0 as i32, arg1, arg2 as u32, arg3 as u32, arg4 as u32)
        }
        SYS_PTRACE => ptrace::ptrace(arg0, arg1, arg2, arg3),
        SYS_EXECVE => process::execveat(abi::AT_FDCWD, arg0, arg1, arg2, 0),
        SYS_EXECVEAT => process::execveat(arg0 as i32, arg1, arg2, arg3, arg4 as u32),
        SYS_PPOLL => process::ppoll(arg0, arg1, arg2, arg3, arg4),
        #[cfg(target_arch = "x86_64")]
        SYS_POLL => process::poll(arg0, arg1, arg2 as i32 as i64),
        SYS_CLOCK_GETTIME => linux::clock_gettime(arg0 as u32, arg1),
        SYS_GETRANDOM => process::getrandom(arg0, arg1 as usize, arg2 as u32),
        SYS_BRK => sys_brk(arg0),
        SYS_MMAP => memory::mmap(arg0, arg1, arg2 as u32, arg3 as u32, arg4 as i32, arg5),
        SYS_MUNMAP => memory::munmap(arg0, arg1),
        SYS_MPROTECT => memory::mprotect(arg0, arg1, arg2 as u32),
        #[cfg(target_arch = "x86_64")]
        SYS_ARCH_PRCTL => sys_arch_prctl(arg0 as u32, arg1),
        SYS_MREMAP => memory::mremap(arg0, arg1, arg2, arg3 as u32, arg4),
        SYS_MADVISE => memory::madvise(arg0, arg1, arg2 as u32),
        SYS_MSYNC => memory::msync(arg0, arg1, arg2 as u32),
        SYS_GET_MEMPOLICY => memory::get_mempolicy(arg0, arg1, arg2, arg3, arg4),
        SYS_MINCORE => memory::mincore(arg0, arg1, arg2),
        SYS_MLOCK | SYS_MUNLOCK => memory::mlock(arg0, arg1, num == SYS_MLOCK, 0),
        SYS_MLOCK2 => memory::mlock(arg0, arg1, true, arg2 as u32),
        SYS_MLOCKALL => memory::mlockall(arg0 as u32, false),
        SYS_MUNLOCKALL => memory::mlockall(0, true),
        SYS_SEMGET => crate::ipc::sysv::semget(arg0 as i32, arg1 as i32, arg2 as u32)
            .unwrap_or_else(|error| error),
        SYS_SEMOP => crate::ipc::sysv::semop(arg0 as i32, arg1, arg2 as usize, 0)
            .unwrap_or_else(|error| error),
        SYS_SEMCTL => {
            crate::ipc::sysv::semctl(arg0 as i32, arg1 as u32 as usize, arg2 as u32, arg3)
                .unwrap_or_else(|error| error)
        }
        SYS_SEMTIMEDOP => crate::ipc::sysv::semop(arg0 as i32, arg1, arg2 as usize, arg3)
            .unwrap_or_else(|error| error),
        SYS_MSGGET => {
            crate::ipc::sysv::msgget(arg0 as i32, arg1 as u32).unwrap_or_else(|error| error)
        }
        SYS_MSGSND => crate::ipc::sysv::msgsnd(arg0 as i32, arg1, arg2 as usize, arg3 as u32)
            .unwrap_or_else(|error| error),
        SYS_MSGRCV => {
            crate::ipc::sysv::msgrcv(arg0 as i32, arg1, arg2 as usize, arg3 as i64, arg4 as u32)
                .unwrap_or_else(|error| error)
        }
        SYS_MSGCTL => {
            crate::ipc::sysv::msgctl(arg0 as i32, arg1 as u32, arg2).unwrap_or_else(|error| error)
        }
        SYS_SHMGET => crate::ipc::shm::shmget(arg0 as i32, arg1, arg2 as u32),
        SYS_SHMAT => crate::ipc::shm::shmat(arg0 as i32, arg1, arg2 as u32),
        SYS_SHMDT => crate::ipc::shm::shmdt(arg0),
        SYS_SHMCTL => crate::ipc::shm::shmctl(arg0 as i32, arg1 as u32, arg2),
        SYS_CLOCK_GETRES => linux::clock_getres(arg0 as u32, arg1),
        SYS_TIMER_CREATE => posix_timers::timer_create(arg0 as i32, arg1, arg2),
        SYS_TIMER_SETTIME => posix_timers::timer_settime(arg0 as i32, arg1 as u32, arg2, arg3),
        SYS_TIMER_GETTIME => posix_timers::timer_gettime(arg0 as i32, arg1),
        SYS_TIMER_GETOVERRUN => posix_timers::timer_getoverrun(arg0 as i32),
        SYS_TIMER_DELETE => posix_timers::timer_delete(arg0 as i32),
        SYS_CLOCK_NANOSLEEP => linux::clock_nanosleep(arg0 as u32, arg1 as u32, arg2, arg3),
        SYS_CLOCK_SETTIME => linux::clock_settime(arg0 as u32, arg1),
        SYS_ADJTIMEX => linux::adjtimex(arg0),
        SYS_CLOCK_ADJTIME => linux::clock_adjtime(arg0 as i32, arg1),
        SYS_SETTIMEOFDAY => linux::settimeofday(arg0),
        SYS_GETTIMEOFDAY => linux::gettimeofday(arg0, arg1),
        SYS_TIMES => linux::times(arg0),
        SYS_GETRUSAGE => linux::getrusage(arg0 as i32, arg1),
        SYS_SYSINFO => linux::sysinfo(arg0),
        SYS_GETRLIMIT => linux::getrlimit(arg0 as u32, arg1),
        SYS_SETRLIMIT => linux::setrlimit(arg0 as u32, arg1),
        SYS_PRLIMIT64 => linux::prlimit64(arg0, arg1 as u32, arg2, arg3),
        SYS_SET_ROBUST_LIST => linux::set_robust_list(arg0, arg1),
        SYS_GET_ROBUST_LIST => linux::get_robust_list(arg0, arg1, arg2),
        SYS_RT_SIGTIMEDWAIT => crate::signal::rt_sigtimedwait(arg0, arg1, arg2, arg3),
        SYS_STATX => linux::statx(arg0 as i32, arg1, arg2 as u32, arg3 as u32, arg4),
        SYS_PSELECT6 => linux::pselect6(arg0 as i32, arg1, arg2, arg3, arg4, arg5),
        SYS_EPOLL_PWAIT2 => crate::ipc::epoll_pwait2(arg0, arg1, arg2 as u32, arg3, arg4, arg5),
        SYS_RENAMEAT => linux::renameat2(arg0 as i32, arg1, arg2 as i32, arg3, 0),
        SYS_RENAMEAT2 => linux::renameat2(arg0 as i32, arg1, arg2 as i32, arg3, arg4 as u32),
        SYS_LINKAT => linux::linkat(arg0 as i32, arg1, arg2 as i32, arg3, arg4 as u32),
        SYS_UTIMENSAT => linux::utimensat(arg0 as i32, arg1, arg2, arg3 as u32),
        SYS_FCHDIR => linux::fchdir(arg0 as i32),
        SYS_TRUNCATE => linux::truncate(arg0, arg1),
        SYS_FDATASYNC => linux::fdatasync(arg0 as i32),
        SYS_SYNCFS => linux::syncfs(arg0 as i32),
        SYS_QUOTACTL => vfs::quota::quotactl(arg0 as u32, arg1, arg2 as u32, arg3)
            .map_or_else(|e| e.to_errno(), |_| 0),
        SYS_QUOTACTL_FD => get_open_file(arg0 as i32)
            .and_then(|entry| vfs::quota::quotactl_fd(&entry.file, arg1 as u32, arg2 as u32, arg3))
            .map_or_else(|e| e.to_errno(), |_| 0),
        SYS_FLOCK => linux::flock(arg0 as i32, arg1 as u32),
        SYS_PREADV => linux::preadv(arg0 as i32, arg1, arg2, arg3),
        SYS_PWRITEV => linux::pwritev(arg0 as i32, arg1, arg2, arg3),
        SYS_PREADV2 => linux::preadv2(arg0 as i32, arg1, arg2, arg3, arg4, arg5 as u32),
        SYS_PWRITEV2 => linux::pwritev2(arg0 as i32, arg1, arg2, arg3, arg4, arg5 as u32),
        SYS_FALLOCATE => linux::fallocate(arg0 as i32, arg1 as u32, arg2 as i64, arg3 as i64),
        SYS_READAHEAD => linux::readahead(arg0 as i32, arg1 as i64, arg2 as usize),
        SYS_FADVISE64 => linux::fadvise64(arg0 as i32, arg1 as i64, arg2 as i64, arg3 as i32),
        SYS_CLOSE_RANGE => linux::close_range(arg0 as u32, arg1 as u32, arg2 as u32),
        SYS_FACCESSAT2 => sys_faccessat(arg0 as i32, arg1 as *const u8, arg2 as u32, arg3 as u32),
        SYS_CAPGET => linux::capget(arg0, arg1),
        SYS_CAPSET => linux::capset(arg0, arg1),
        SYS_PERSONALITY => linux::personality(arg0),
        SYS_RSEQ => rseq::register(arg0, arg1 as u32, arg2 as u32, arg3 as u32),
        SYS_MEMBARRIER => linux::membarrier(arg0 as u32, arg1 as u32),
        SYS_GETCPU => linux::getcpu(arg0, arg1),
        SYS_GETPRIORITY => linux::getpriority(arg0 as u32, arg1),
        SYS_SETPRIORITY => linux::setpriority(arg0 as u32, arg1, arg2 as i32),
        SYS_PROCESS_VM_READV | SYS_PROCESS_VM_WRITEV => process_vm(
            arg0 as i32,
            [arg1, arg3],
            [arg2, arg4],
            arg5,
            num == SYS_PROCESS_VM_WRITEV,
        ),
        SYS_KCMP => kcmp::kcmp(arg0 as i32, arg1 as i32, arg2 as u32, arg3, arg4),
        SYS_IOPRIO_SET => linux::ioprio_set(arg0 as i32, arg1 as i32, arg2 as i32),
        SYS_IOPRIO_GET => linux::ioprio_get(arg0 as i32, arg1 as i32),
        SYS_SCHED_GETSCHEDULER => linux::sched_getscheduler(arg0),
        SYS_SCHED_SETSCHEDULER => linux::sched_setscheduler(arg0, arg1 as u32, arg2),
        SYS_SCHED_SETATTR => linux::sched_setattr(arg0, arg1, arg2),
        SYS_SCHED_GETATTR => linux::sched_getattr(arg0, arg1, arg2, arg3),
        SYS_SCHED_GETPARAM => linux::sched_getparam(arg0, arg1),
        SYS_SCHED_SETPARAM => linux::sched_setparam(arg0, arg1),
        SYS_SCHED_GET_PRIORITY_MAX => linux::sched_get_priority_max(arg0 as u32),
        SYS_SCHED_GET_PRIORITY_MIN => linux::sched_get_priority_limit(arg0 as u32),
        SYS_SCHED_RR_GET_INTERVAL => linux::sched_rr_get_interval(arg0, arg1),
        SYS_REBOOT => linux::reboot(arg0 as u32, arg1 as u32, arg2 as u32),
        SYS_SETXATTRAT | SYS_GETXATTRAT | SYS_LISTXATTRAT | SYS_REMOVEXATTRAT => {
            linux::xattrat(num, [arg0, arg1, arg2, arg3, arg4, arg5])
        }
        SYS_SETXATTR => linux::setxattr(arg0, arg1, arg2, arg3, arg4 as u32, true),
        SYS_LSETXATTR => linux::setxattr(arg0, arg1, arg2, arg3, arg4 as u32, false),
        SYS_FSETXATTR => linux::fsetxattr(arg0 as i32, arg1, arg2, arg3, arg4 as u32),
        SYS_REMOVEXATTR => linux::removexattr(arg0, arg1, true),
        SYS_LREMOVEXATTR => linux::removexattr(arg0, arg1, false),
        SYS_FREMOVEXATTR => linux::fremovexattr(arg0 as i32, arg1),
        SYS_GETXATTR => linux::getxattr(arg0, arg1, arg2, arg3, true),
        SYS_LGETXATTR => linux::getxattr(arg0, arg1, arg2, arg3, false),
        SYS_FGETXATTR => linux::fgetxattr(arg0 as i32, arg1, arg2, arg3),
        SYS_LISTXATTR => linux::listxattr(arg0, arg1, arg2, true),
        SYS_LLISTXATTR => linux::listxattr(arg0, arg1, arg2, false),
        SYS_FLISTXATTR => linux::flistxattr(arg0 as i32, arg1, arg2),
        SYS_CHROOT => sys_chroot(arg0 as *const u8),
        SYS_SETITIMER => process::setitimer(arg0 as u32, arg1, arg2),
        SYS_GETITIMER => process::getitimer(arg0 as u32, arg1),
        SYS_FANOTIFY_INIT => {
            crate::ipc::fanotify::init(arg0 as u32, arg1 as u32).unwrap_or_else(|e| e.to_errno())
        }
        SYS_FANOTIFY_MARK => {
            crate::ipc::fanotify::mark(arg0 as i32, arg1 as u32, arg2, arg3 as i32, arg4)
                .unwrap_or_else(|e| e.to_errno())
        }
        SYS_INOTIFY_INIT1 => crate::ipc::inotify_init1(arg0 as u32),
        SYS_INOTIFY_ADD_WATCH => crate::ipc::inotify_add_watch(arg0, arg1, arg2 as u32),
        SYS_INOTIFY_RM_WATCH => crate::ipc::inotify_rm_watch(arg0, arg1 as i32),
        SYS_CLONE3 => process::clone3(arg0, arg1),
        #[cfg(target_arch = "x86_64")]
        SYS_SELECT => linux::select(arg0 as i32, arg1, arg2, arg3, arg4),
        #[cfg(target_arch = "x86_64")]
        SYS_RENAME => linux::renameat2(abi::AT_FDCWD, arg0, abi::AT_FDCWD, arg1, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_LINK => linux::linkat(abi::AT_FDCWD, arg0, abi::AT_FDCWD, arg1, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_CHMOD => metadata::fchmodat(abi::AT_FDCWD, arg0, arg1 as u32, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_CHOWN => metadata::fchownat(abi::AT_FDCWD, arg0, arg1 as u32, arg2 as u32, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_LCHOWN => metadata::fchownat(
            abi::AT_FDCWD,
            arg0,
            arg1 as u32,
            arg2 as u32,
            abi::AT_SYMLINK_NOFOLLOW,
        ),
        #[cfg(target_arch = "x86_64")]
        SYS_TIME => linux::time(arg0),
        #[cfg(target_arch = "x86_64")]
        SYS_FUTIMESAT => linux::futimesat(arg0 as i32, arg1, arg2),
        #[cfg(target_arch = "x86_64")]
        SYS_UTIMES => linux::futimesat(abi::AT_FDCWD, arg0, arg1),
        #[cfg(target_arch = "x86_64")]
        SYS_UTIME => linux::utime(arg0, arg1),
        #[cfg(target_arch = "x86_64")]
        SYS_INOTIFY_INIT => crate::ipc::inotify_init1(0),
        #[cfg(target_arch = "x86_64")]
        SYS_VFORK => process::clone(0x4000 | 0x100 | 17, 0, 0, 0, 0),
        #[cfg(target_arch = "x86_64")]
        SYS_ALARM => process::alarm(arg0 as u32),

        // Loadable kernel modules.
        #[cfg(feature = "modules")]
        SYS_INIT_MODULE => kmod::init_module(arg0, arg1 as usize, arg2),
        #[cfg(feature = "modules")]
        SYS_FINIT_MODULE => kmod::finit_module(arg0 as i32, arg1, arg2 as u32),
        #[cfg(feature = "modules")]
        SYS_DELETE_MODULE => kmod::delete_module(arg0, arg1 as u32),
        #[cfg(not(feature = "modules"))]
        SYS_INIT_MODULE | SYS_FINIT_MODULE | SYS_DELETE_MODULE => -abi::ENOSYS,

        // I/O port access has no user of record, and granting IOPL 3 would bypass
        // every kernel driver. Xorg treats this failure as "no legacy VGA ports".
        #[cfg(target_arch = "x86_64")]
        SYS_IOPL | SYS_IOPERM => -abi::EPERM,
        _ => {
            kwarn!("unimplemented syscall: num={}", num);
            -abi::ENOSYS
        }
    }
}

fn read_c_string(ptr: *const u8, max_len: usize) -> Result<String, VfsError> {
    uaccess::string(ptr as u64, max_len)
}

fn get_open_file(fd: i32) -> Result<FdEntry, VfsError> {
    if fd < 0 {
        return Err(VfsError::BadFileDescriptor);
    }
    let tbl = vfs::current_fd_table();
    let guard = tbl.read();
    guard.get(fd as usize).ok_or(VfsError::BadFileDescriptor)
}

fn sys_openat(dirfd: i32, path_ptr: *const u8, flags: u32, mode: u32) -> i64 {
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(dirfd, &path_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    // "." refers to the open directory itself, including an unlinked
    // directory or a mount that has not yet entered the namespace.
    let opened = if path_str == "." && dirfd != abi::AT_FDCWD {
        get_open_file(dirfd).and_then(|entry| {
            if flags & (abi::O_CREAT | abi::O_EXCL) == (abi::O_CREAT | abi::O_EXCL) {
                return Err(vfs::VfsError::AlreadyExists);
            }
            vfs::reopen_file(&entry.file, flags)
        })
    } else {
        vfs::open_abs(&abs_path, flags, mode)
    };
    let file = match opened {
        Ok(f) => f,
        Err(e) => return e.to_errno(),
    };
    let cloexec = (flags & abi::O_CLOEXEC) != 0;
    match vfs::fd::install(0, FdEntry { file, cloexec }) {
        Ok(fd) => fd as i64,
        Err(e) => e.to_errno(),
    }
}

fn dirfd_anchor(dirfd: i32) -> Result<String, VfsError> {
    if dirfd == abi::AT_FDCWD {
        return Ok(vfs::current_cwd());
    }
    let entry = get_open_file(dirfd)?;
    if entry.file.kind()? != vfs::InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    Ok(entry.file.abs_path.clone())
}

fn sys_openat2(dirfd: i32, path_ptr: *const u8, how_ptr: u64, size: usize) -> i64 {
    if size < 24 {
        return -abi::EINVAL;
    }
    if size > 4096 {
        return -abi::E2BIG;
    }
    let mut raw = [0u8; 24];
    if let Err(error) = uaccess::read(how_ptr, &mut raw) {
        return error.to_errno();
    }
    let flags = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let mode = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let resolve = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let path = match read_c_string(path_ptr, uaccess::PATH_MAX) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    const VALID_FLAGS: u64 = (abi::O_ACCMODE
        | abi::O_CREAT
        | abi::O_EXCL
        | abi::O_NOCTTY
        | abi::O_TRUNC
        | abi::O_APPEND
        | abi::O_NONBLOCK
        | abi::O_DIRECTORY
        | abi::O_DIRECT
        | abi::O_DSYNC
        | abi::O_LARGEFILE
        | abi::O_NOATIME
        | abi::O_SYNC
        | abi::O_TMPFILE
        | abi::O_NOFOLLOW
        | abi::O_CLOEXEC
        | abi::O_PATH) as u64
        | abi::OPENAT2_REGULAR;
    if flags & !VALID_FLAGS != 0 {
        return -abi::EINVAL;
    }
    if (flags as u32 & abi::O_TMPFILE) == abi::O_TMPFILE {
        return -abi::EOPNOTSUPP;
    }
    if resolve & !abi::VALID_RESOLVE_FLAGS != 0 {
        return -abi::EINVAL;
    }
    if (resolve & abi::RESOLVE_BENEATH) != 0 && (resolve & abi::RESOLVE_IN_ROOT) != 0 {
        return -abi::EINVAL;
    }
    let create = flags & abi::O_CREAT as u64 != 0;
    if mode > 0o7777 || (mode != 0 && !create) {
        return -abi::EINVAL;
    }
    let path_op = flags & abi::O_PATH as u64 != 0;
    let nofollow = flags & abi::O_NOFOLLOW as u64 != 0;
    let anchor = match dirfd_anchor(dirfd) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let opts = vfs::LookupOptions {
        root: vfs::current_root(),
        follow_final: !nofollow,
        no_symlinks: resolve & abi::RESOLVE_NO_SYMLINKS != 0,
        no_xdev: resolve & abi::RESOLVE_NO_XDEV != 0,
        no_magiclinks: resolve & abi::RESOLVE_NO_MAGICLINKS != 0,
        anchor: Some(anchor.clone()),
        in_root: resolve & abi::RESOLVE_IN_ROOT != 0,
        beneath: resolve & abi::RESOLVE_BENEATH != 0,
        xdev_start: None,
        allow_final_symlink: path_op && nofollow,
        real_ids: false,
    };
    // Linux: O_CREAT on a name that must be a directory fails with EISDIR.
    if create && vfs::trailing_slash(&path) {
        return -abi::EISDIR;
    }
    let result = if create {
        let real = match vfs::normalize_scoped(&anchor, &path, &opts) {
            Ok(real) => real,
            Err(error) => return error.to_errno(),
        };
        let mut open_opts = opts.clone();
        open_opts.follow_final = !nofollow && flags & abi::O_EXCL as u64 == 0;
        open_opts.allow_final_symlink = false;
        vfs::open_abs_opts(&real, flags as u32, mode as u32, &open_opts)
    } else {
        match vfs::lookup_at(&anchor, &path, &opts) {
            Ok((inode, real)) => {
                if flags & abi::OPENAT2_REGULAR != 0
                    && inode
                        .metadata()
                        .map(|meta| meta.kind != vfs::InodeKind::Regular)
                        .unwrap_or(true)
                {
                    return -134;
                }
                vfs::open_inode(inode, real, flags as u32)
            }
            Err(error) => Err(error),
        }
    };
    match result {
        Ok(file) => {
            match vfs::fd::install(
                0,
                FdEntry {
                    file,
                    cloexec: flags & abi::O_CLOEXEC as u64 != 0,
                },
            ) {
                Ok(fd) => fd as i64,
                Err(error) => error.to_errno(),
            }
        }
        Err(error) => error.to_errno(),
    }
}

fn sys_close(fd: i32) -> i64 {
    if fd < 0 {
        return -abi::EBADF;
    }
    if linux::has_record_locks() {
        if let Ok(entry) = get_open_file(fd)
            && let Ok(meta) = entry.file.inode.metadata()
        {
            linux::release_process_locks(
                crate::signal::current_pid() as u64,
                Some((meta.dev, meta.ino)),
            );
        }
    }
    match vfs::fd::close(fd as usize) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

use crate::ipc::MAX_RW_COUNT;
/// Bytes moved per kernel buffer. Regular files and memory devices continue
/// past it, so large transfers do not surface as short counts.
const IO_CHUNK: usize = 1024 * 1024;
/// Transfers up to a page need no allocation.
const STACK_BUFFER: usize = 4096;

fn continues_past_chunk(entry: &FdEntry) -> bool {
    entry.file.kind().is_ok_and(|kind| {
        matches!(
            kind,
            vfs::InodeKind::Regular | vfs::InodeKind::BlockDevice | vfs::InodeKind::CharDevice
        ) && !entry.file.abs_path.starts_with("/dev/tty")
            && entry.file.abs_path != "/dev/console"
            && entry.file.abs_path != "/dev/kmsg"
    })
}

/// Run `transfer` with a zeroed buffer of `length` bytes, on the stack if it is
/// small.
fn with_buffer(length: usize, transfer: impl FnOnce(&mut [u8]) -> i64) -> i64 {
    // Separate functions, so that small transfers do not clear a whole page and
    // the frames are not merged into the caller's.
    #[inline(never)]
    fn small<const N: usize>(length: usize, transfer: impl FnOnce(&mut [u8]) -> i64) -> i64 {
        let mut buffer = [0; N];
        transfer(&mut buffer[..length])
    }
    if length <= 256 {
        return small::<256>(length, transfer);
    }
    if length <= STACK_BUFFER {
        return small::<STACK_BUFFER>(length, transfer);
    }
    let mut buffer = alloc::vec::Vec::new();
    if buffer.try_reserve_exact(length).is_err() {
        return -abi::ENOMEM;
    }
    buffer.resize(length, 0);
    transfer(&mut buffer)
}

fn sys_read(fd: i32, buf: *mut u8, count: usize) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -abi::EFAULT;
    }
    let count = count.min(MAX_RW_COUNT);
    if let Some(result) = entry.file.read_iter(&IoBuffer::user(buf as u64), count) {
        return result.map_or_else(|e| e.to_errno(), |n| n as i64);
    }
    with_buffer(count.min(IO_CHUNK), |kbuf| {
        let mut total = 0usize;
        loop {
            let want = (count - total).min(kbuf.len());
            // What was read is gone from most files, so find out first whether
            // it can be delivered.
            let result = uaccess::check(buf as u64 + total as u64, want, true)
                .and_then(|()| entry.file.read(&mut kbuf[..want]))
                .and_then(|n| uaccess::write(buf as u64 + total as u64, &kbuf[..n]).map(|()| n));
            match result {
                Ok(n) => {
                    total += n;
                    if n < want || total == count || !continues_past_chunk(&entry) {
                        return total as i64;
                    }
                }
                Err(_) if total > 0 => return total as i64,
                Err(e) => return e.to_errno(),
            }
        }
    })
}

fn sys_write(fd: i32, buf: *const u8, count: usize) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -abi::EFAULT;
    }
    let count = count.min(MAX_RW_COUNT);
    if let Some(result) = entry.file.write_iter(&IoBuffer::user(buf as u64), count) {
        return result.map_or_else(|e| e.to_errno(), |n| n as i64);
    }
    with_buffer(count.min(IO_CHUNK), |kbuf| {
        let mut total = 0usize;
        loop {
            let want = (count - total).min(kbuf.len());
            let result = uaccess::read(buf as u64 + total as u64, &mut kbuf[..want])
                .and_then(|()| entry.file.write(&kbuf[..want]));
            match result {
                Ok(n) => {
                    total += n;
                    if n < want || total == count || !continues_past_chunk(&entry) {
                        return total as i64;
                    }
                }
                Err(_) if total > 0 => return total as i64,
                Err(e) => return e.to_errno(),
            }
        }
    })
}

fn sys_lseek(fd: i32, offset: i64, whence: u32) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    match entry.file.seek(offset, whence) {
        Ok(pos) => pos as i64,
        Err(e) => e.to_errno(),
    }
}

fn sys_pread64(fd: i32, buf: *mut u8, count: usize, pos: u64) -> i64 {
    if (pos as i64) < 0 {
        return -abi::EINVAL;
    }
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -abi::EFAULT;
    }
    let count = count.min(MAX_RW_COUNT);
    if let Some(result) = entry
        .file
        .pread_iter(pos, &IoBuffer::user(buf as u64), count)
    {
        return result.map_or_else(|e| e.to_errno(), |n| n as i64);
    }
    with_buffer(count.min(65536), |kbuf| {
        uaccess::check(buf as u64, kbuf.len(), true)
            .and_then(|()| entry.file.pread(pos, kbuf))
            .and_then(|n| uaccess::write(buf as u64, &kbuf[..n]).map(|()| n))
            .map_or_else(|e| e.to_errno(), |n| n as i64)
    })
}

fn sys_pwrite64(fd: i32, buf: *const u8, count: usize, pos: u64) -> i64 {
    if (pos as i64) < 0 {
        return -abi::EINVAL;
    }
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -abi::EFAULT;
    }
    let count = count.min(MAX_RW_COUNT);
    if let Some(result) = entry
        .file
        .pwrite_iter(pos, &IoBuffer::user(buf as u64), count)
    {
        return result.map_or_else(|e| e.to_errno(), |n| n as i64);
    }
    with_buffer(count.min(65536), |kbuf| {
        uaccess::read(buf as u64, kbuf)
            .and_then(|()| entry.file.pwrite(pos, kbuf))
            .map_or_else(|e| e.to_errno(), |n| n as i64)
    })
}

/// Read and validate a user iovec array like Linux `import_iovec()`:
/// `EINVAL` past `UIO_MAXIOV` or when the total exceeds `ssize_t`, and the
/// total is clamped to `MAX_RW_COUNT`. Empty vectors are dropped.
fn read_user_iovecs(
    iov_ptr: *const IoVec,
    iovcnt: usize,
) -> Result<alloc::vec::Vec<(u64, usize)>, i64> {
    if iovcnt > 1024 {
        return Err(-abi::EINVAL);
    }
    let mut result = alloc::vec::Vec::with_capacity(iovcnt);
    let mut total = 0usize;
    for i in 0..iovcnt {
        let address = (iov_ptr as u64)
            .checked_add((i * core::mem::size_of::<IoVec>()) as u64)
            .ok_or(-abi::EFAULT)?;
        let iov = uaccess::read_value::<IoVec>(address).map_err(|e| e.to_errno())?;
        if iov.iov_len > i64::MAX as u64 {
            return Err(-abi::EINVAL);
        }
        let length = (iov.iov_len as usize).min(MAX_RW_COUNT - total);
        if length != 0 {
            result.push((iov.iov_base, length));
            total += length;
        }
    }
    Ok(result)
}

/// `process_vm_readv` and `process_vm_writev`: copy between this process and
/// another one. `vectors` and `counts` are for the local side, then the remote.
fn process_vm(pid: i32, vectors: [u64; 2], counts: [u64; 2], flags: u64, write: bool) -> i64 {
    const CHUNK: usize = 16 * 4096;
    if flags != 0 {
        return -abi::EINVAL;
    }
    let read = |side: usize| read_user_iovecs(vectors[side] as *const IoVec, counts[side] as usize);
    let (local, remote) = match (read(0), read(1)) {
        (Ok(local), Ok(remote)) => (local, remote),
        (Err(error), _) | (_, Err(error)) => return error,
    };
    if local.is_empty() || remote.is_empty() {
        return 0;
    }
    let Some(task) = u64::try_from(pid)
        .ok()
        .and_then(|id| sched::ns::current_ns_proxy().pid.vpid_to_global(id))
        .and_then(sched::find_by_ltid)
    else {
        return -abi::ESRCH;
    };
    if !vfs::permission::may_trace(&task) {
        return -abi::EPERM;
    }
    let Some(space) = task.address_space() else {
        return -abi::EINVAL;
    };
    let mut local = local.into_iter();
    let mut here = (0, 0);
    let mut done = 0usize;
    let mut buffer = alloc::vec![0u8; CHUNK];
    'copy: for (mut address, mut left) in remote {
        while left != 0 {
            if here.1 == 0 {
                match local.next() {
                    Some(part) => here = part,
                    None => break 'copy,
                }
            }
            let want = left.min(here.1).min(CHUNK);
            let part = &mut buffer[..want];
            let copied = if write {
                let taken = uaccess::read(here.0, part).map_or(0, |()| want);
                uaccess::write_remote(&space, address, &part[..taken])
            } else {
                let got = uaccess::read_remote(&space, address, part);
                uaccess::write(here.0, &part[..got]).map_or(0, |()| got)
            };
            done += copied;
            if copied < want {
                break 'copy;
            }
            address += want as u64;
            left -= want;
            here = (here.0 + want as u64, here.1 - want);
        }
    }
    if done == 0 {
        return -abi::EFAULT;
    }
    done as i64
}

/// `readv`/`writev` on a file that takes the whole vector at once, `None` if it
/// cannot. For a pipe this matters: the boundary between two parts must neither
/// end a packet nor discard the rest of a short read.
fn vector_iter(file: &vfs::OpenFile, ptr: *const IoVec, count: usize, write: bool) -> Option<i64> {
    let parts = match read_user_iovecs(ptr, count) {
        Ok(parts) => parts,
        Err(errno) => return Some(errno),
    };
    let length = parts.iter().map(|(_, length)| length).sum::<usize>();
    if length == 0 {
        return None;
    }
    let buffer = IoBuffer::vectors(&parts);
    let result = if write {
        file.write_iter(&buffer, length)
    } else {
        file.read_iter(&buffer, length)
    };
    result.map(|result| result.map_or_else(|e| e.to_errno(), |n| n as i64))
}

fn sys_readv(fd: i32, iov_ptr: *const IoVec, iovcnt: usize) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(entry) => entry,
        Err(e) => return e.to_errno(),
    };
    if iovcnt > 1024 {
        return -abi::EINVAL;
    }
    if iovcnt == 0 {
        return 0;
    }
    if iov_ptr.is_null() {
        return -abi::EFAULT;
    }
    if let Some(result) = vector_iter(&entry.file, iov_ptr, iovcnt, false) {
        return result;
    }
    let mut total = 0i64;
    for i in 0..iovcnt {
        let address = match (iov_ptr as u64).checked_add((i * core::mem::size_of::<IoVec>()) as u64)
        {
            Some(a) => a,
            None => return if total > 0 { total } else { -abi::EFAULT },
        };
        let iov = match uaccess::read_value::<IoVec>(address) {
            Ok(v) => v,
            Err(e) => return if total > 0 { total } else { e.to_errno() },
        };
        if iov.iov_len > i64::MAX as u64 {
            return if total > 0 { total } else { -abi::EINVAL };
        }
        if iov.iov_len == 0 {
            continue;
        }
        let n = sys_read(fd, iov.iov_base as *mut u8, iov.iov_len as usize);
        if n < 0 {
            return if total > 0 { total } else { n };
        }
        total = total.saturating_add(n);
        if (n as u64) < iov.iov_len {
            break;
        }
    }
    total
}

fn sys_writev(fd: i32, iov_ptr: *const IoVec, iovcnt: usize) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if iovcnt > 1024 {
        return -abi::EINVAL;
    }
    if iovcnt == 0 {
        return 0;
    }
    if iov_ptr.is_null() {
        return -abi::EFAULT;
    }
    if let Some(result) = vector_iter(&entry.file, iov_ptr, iovcnt, true) {
        return result;
    }
    if entry
        .file
        .inode
        .metadata()
        .is_ok_and(|m| m.kind == vfs::InodeKind::CharDevice)
    {
        let mut iovs = alloc::vec::Vec::with_capacity(iovcnt);
        let mut sum = 0usize;
        let mut fits = true;
        for i in 0..iovcnt {
            let address =
                match (iov_ptr as u64).checked_add((i * core::mem::size_of::<IoVec>()) as u64) {
                    Some(a) => a,
                    None => return -abi::EFAULT,
                };
            let iov = match uaccess::read_value::<IoVec>(address) {
                Ok(v) => v,
                Err(e) => return e.to_errno(),
            };
            if iov.iov_len > i64::MAX as u64 {
                return -abi::EINVAL;
            }
            if iov.iov_len == 0 {
                continue;
            }
            match usize::try_from(iov.iov_len)
                .ok()
                .and_then(|n| sum.checked_add(n))
            {
                Some(total_len) if total_len <= 8192 => {
                    sum = total_len;
                    iovs.push(iov);
                }
                _ => {
                    fits = false;
                    break;
                }
            }
        }
        if fits {
            if sum == 0 {
                return 0;
            }
            let mut gathered = vec![0u8; sum];
            let mut off = 0usize;
            for iov in iovs {
                let n = iov.iov_len as usize;
                if let Err(e) = uaccess::read(iov.iov_base, &mut gathered[off..off + n]) {
                    return e.to_errno();
                }
                off += n;
            }
            return match entry.file.write(&gathered) {
                Ok(n) => n as i64,
                Err(e) => e.to_errno(),
            };
        }
    }
    let mut total = 0i64;
    for i in 0..iovcnt {
        let address = match (iov_ptr as u64).checked_add((i * core::mem::size_of::<IoVec>()) as u64)
        {
            Some(a) => a,
            None => return if total > 0 { total } else { -abi::EFAULT },
        };
        let iov = match uaccess::read_value::<IoVec>(address) {
            Ok(v) => v,
            Err(e) => return if total > 0 { total } else { e.to_errno() },
        };
        if iov.iov_len > i64::MAX as u64 {
            return if total > 0 { total } else { -abi::EINVAL };
        }
        if iov.iov_len == 0 {
            continue;
        }
        let n = sys_write(fd, iov.iov_base as *const u8, iov.iov_len as usize);
        if n < 0 {
            return if total > 0 { total } else { n };
        }
        total = total.saturating_add(n);
        if (n as u64) < iov.iov_len {
            break;
        }
    }
    total
}

fn sys_dup(oldfd: i32) -> i64 {
    let entry = match get_open_file(oldfd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    let res = vfs::fd::install(
        0,
        FdEntry {
            file: entry.file,
            cloexec: false,
        },
    );
    match res {
        Ok(fd) => fd as i64,
        Err(e) => e.to_errno(),
    }
}

#[cfg(target_arch = "x86_64")]
fn sys_dup2(oldfd: i32, newfd: i32) -> i64 {
    if oldfd < 0 || newfd < 0 {
        return -abi::EBADF;
    }
    if oldfd == newfd {
        return match get_open_file(oldfd) {
            Ok(_) => newfd as i64,
            Err(e) => e.to_errno(),
        };
    }
    sys_dup3(oldfd, newfd, 0)
}

fn sys_dup3(oldfd: i32, newfd: i32, flags: u32) -> i64 {
    if oldfd < 0 || newfd < 0 || oldfd == newfd || (flags & !abi::O_CLOEXEC) != 0 {
        return -abi::EINVAL;
    }
    let entry = match get_open_file(oldfd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    let cloexec = (flags & abi::O_CLOEXEC) != 0;
    let tbl = vfs::current_fd_table();
    let res = tbl.write().insert_at(
        newfd as usize,
        FdEntry {
            file: entry.file,
            cloexec,
        },
    );
    match res {
        // What was there is closed after the table is unlocked.
        Ok(_replaced) => newfd as i64,
        Err(e) => e.to_errno(),
    }
}

fn sys_pipe2(pipefd_ptr: *mut i32, flags: u32) -> i64 {
    if (flags & !(abi::O_CLOEXEC | abi::O_NONBLOCK | abi::O_DIRECT)) != 0 {
        return -abi::EINVAL;
    }
    if pipefd_ptr.is_null() {
        return -abi::EFAULT;
    }
    let cloexec = (flags & abi::O_CLOEXEC) != 0;
    let (reader, writer) = vfs::create_pipe_pair_with_flags(flags);
    let rfd = match vfs::fd::install(
        0,
        FdEntry {
            file: reader,
            cloexec,
        },
    ) {
        Ok(fd) => fd,
        Err(e) => return e.to_errno(),
    };
    let wfd = match vfs::fd::install(
        0,
        FdEntry {
            file: writer,
            cloexec,
        },
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = vfs::fd::close(rfd);
            return e.to_errno();
        }
    };
    if let Err(e) = uaccess::write_value(pipefd_ptr as u64, &[rfd as i32, wfd as i32]) {
        let _ = vfs::fd::close(rfd);
        let _ = vfs::fd::close(wfd);
        return e.to_errno();
    }
    0
}

const SPLICE_F_NONBLOCK: u32 = 2;
const SPLICE_F_ALL: u32 = 0xf; // MOVE, NONBLOCK, MORE, GIFT

fn sys_vmsplice(fd: i32, iov: *const IoVec, nr: usize, flags: u32) -> i64 {
    if flags & !SPLICE_F_ALL != 0 {
        return -abi::EINVAL;
    }
    let Ok(entry) = get_open_file(fd) else {
        return -abi::EBADF;
    };
    let write = entry.file.can_write();
    if !write && !entry.file.can_read() {
        return -abi::EBADF;
    }
    let vecs = match read_user_iovecs(iov, nr) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if vecs.is_empty() {
        return 0;
    }
    let Some(pipe) = entry.file.pipe() else {
        return -abi::EBADF;
    };
    // Our pipes own their bytes; even a gifted page can be released as soon
    // as its contents have been copied. Report progress up to the first fault.
    let len = vecs.iter().map(|(_, n)| *n).sum();
    let result = pipe.splice_with(write, len, flags & SPLICE_F_NONBLOCK != 0, |buf| {
        let mut done = 0;
        for (mut base, len) in vecs {
            let end = (done + len).min(buf.len());
            while done < end {
                let n = (end - done).min(4096 - (base as usize & 4095));
                let chunk = &mut buf[done..done + n];
                let res = if write {
                    uaccess::read(base, chunk)
                } else {
                    uaccess::write(base, chunk)
                };
                if let Err(e) = res {
                    return if done == 0 { Err(e) } else { Ok(done) };
                }
                done += n;
                base = base.saturating_add(n as u64);
            }
            if done == buf.len() {
                break;
            }
        }
        Ok(done)
    });
    result.map_or_else(|e| e.to_errno(), |n| n as i64)
}

/// Linux fs/splice.c: splice and tee differ in their zero-length checks,
/// admissible endpoints and whether a successful transfer consumes input.
fn sys_splice(
    fd_in: i32,
    off_in: u64,
    fd_out: i32,
    off_out: u64,
    len: usize,
    flags: u32,
    tee: bool,
) -> i64 {
    if len == 0 && !tee {
        return 0;
    }
    if flags & !SPLICE_F_ALL != 0 {
        return -abi::EINVAL;
    }
    if len == 0 {
        return 0;
    }
    let (Ok(input), Ok(output)) = (get_open_file(fd_in), get_open_file(fd_out)) else {
        return -abi::EBADF;
    };
    let (input, output) = (&input.file, &output.file);
    if !input.can_read() || !output.can_write() {
        return -abi::EBADF;
    }
    for (file, off) in [(input, off_in), (output, off_out)] {
        if off != 0
            && file.inode.metadata().is_ok_and(|m| {
                matches!(
                    m.kind,
                    vfs::InodeKind::Fifo | vfs::InodeKind::Socket | vfs::InodeKind::CharDevice
                )
            })
        {
            return -abi::ESPIPE;
        }
    }
    let nonblock = flags & SPLICE_F_NONBLOCK != 0;
    let (pipe, file, off, write) = match (input.pipe(), output.pipe()) {
        (Some(src), Some(dst)) => {
            return src
                .transfer_to(dst, len, nonblock, !tee)
                .map_or_else(|e| e.to_errno(), |n| n as i64);
        }
        (Some(p), None) if !tee && output.flags() & abi::O_APPEND == 0 => {
            (p, output, off_out, false)
        }
        (None, Some(p)) if !tee => (p, input, off_in, true),
        _ => return -abi::EINVAL,
    };
    let pos = if off != 0 {
        match uaccess::read_value::<i64>(off) {
            Ok(pos) if pos >= 0 && pos as u64 <= i64::MAX as u64 - len.min(0x7fff_f000) as u64 => {
                Some(pos as u64)
            }
            Ok(_) => return -abi::EINVAL,
            Err(e) => return e.to_errno(),
        }
    } else {
        None
    };
    let n = match pipe.splice_with(write, len, nonblock || pipe.is_nonblock(), |buf| {
        match (write, pos) {
            (true, Some(p)) => file.pread(p, buf),
            (true, None) => file.read(buf),
            (false, Some(p)) => file.pwrite(p, buf),
            (false, None) => file.write(buf),
        }
    }) {
        Ok(n) => n,
        Err(e) => return e.to_errno(),
    };
    if let Some(pos) = pos
        && let Err(e) = uaccess::write_value(off, &(pos + n as u64))
    {
        return e.to_errno();
    }
    n as i64
}

/// Linux sendfile(2): copy between file descriptors without bouncing through
/// a user buffer.  With a non-NULL offset, `in_fd`'s open-file position is
/// left unchanged and `*offset` is advanced instead.
fn sys_sendfile(out_fd: i32, in_fd: i32, offset_ptr: u64, count: usize) -> i64 {
    if count == 0 {
        return 0;
    }
    let output = match get_open_file(out_fd) {
        Ok(entry) => entry,
        Err(error) => return error.to_errno(),
    };
    let input = match get_open_file(in_fd) {
        Ok(entry) => entry,
        Err(error) => return error.to_errno(),
    };
    let mut position = if offset_ptr == 0 {
        None
    } else {
        match uaccess::read_value::<u64>(offset_ptr) {
            Ok(position) => Some(position),
            Err(error) => return error.to_errno(),
        }
    };
    let mut buffer = alloc::vec![0u8; 64 * 1024];
    let mut total = 0usize;
    let store_offset = |position: Option<u64>| -> i64 {
        if let (Some(position), true) = (position, offset_ptr != 0) {
            match uaccess::write_value(offset_ptr, &position) {
                Ok(()) => 0,
                Err(error) => error.to_errno(),
            }
        } else {
            0
        }
    };
    while total < count {
        let want = (count - total).min(buffer.len());
        let read = match position {
            Some(offset) => match input.file.pread(offset, &mut buffer[..want]) {
                Ok(0) => break,
                Ok(read) => {
                    position = Some(offset.saturating_add(read as u64));
                    read
                }
                Err(error) => {
                    let stored = store_offset(position);
                    return if stored != 0 {
                        stored
                    } else {
                        error.to_errno()
                    };
                }
            },
            None => match input.file.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => return error.to_errno(),
            },
        };
        let mut written = 0usize;
        while written < read {
            match output.file.write(&buffer[written..read]) {
                Ok(0) => break,
                Ok(bytes) => written += bytes,
                Err(VfsError::Interrupted) => continue,
                Err(error) => {
                    if total == 0 && written == 0 {
                        let stored = store_offset(position);
                        return if stored != 0 {
                            stored
                        } else {
                            error.to_errno()
                        };
                    }
                    break;
                }
            }
        }
        total = total.saturating_add(written);
        if written < read {
            break;
        }
    }
    let stored = store_offset(position);
    if stored != 0 { stored } else { total as i64 }
}

fn sys_fcntl(fd: i32, cmd: u32, arg: u64) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    let tbl = vfs::current_fd_table();
    match cmd {
        abi::F_DUPFD | abi::F_DUPFD_CLOEXEC => {
            let cloexec = cmd == abi::F_DUPFD_CLOEXEC;
            let res = vfs::fd::install(
                arg as usize,
                FdEntry {
                    file: entry.file,
                    cloexec,
                },
            );
            match res {
                Ok(new_fd) => new_fd as i64,
                Err(e) => e.to_errno(),
            }
        }
        5..=7 | 36..=38 => linux::record_lock(&entry, cmd, arg),
        abi::F_GETPIPE_SZ | abi::F_SETPIPE_SZ => match entry.file.pipe() {
            None => -abi::EBADF,
            Some(pipe) if cmd == abi::F_GETPIPE_SZ => pipe.capacity() as i64,
            Some(pipe) => pipe
                .resize(arg as u32)
                .map_or_else(|e| e.to_errno(), |n| n as i64),
        },
        abi::F_GETFD => {
            if entry.cloexec {
                abi::FD_CLOEXEC as i64
            } else {
                0
            }
        }
        abi::F_SETFD => {
            let cloexec = (arg as u32 & abi::FD_CLOEXEC) != 0;
            match tbl.write().set_cloexec(fd as usize, cloexec) {
                Ok(()) => 0,
                Err(e) => e.to_errno(),
            }
        }
        abi::F_ADD_SEALS if !entry.file.can_write() => -abi::EPERM,
        abi::F_ADD_SEALS => match crate::ipc::memfd::instance(fd as u64) {
            Ok(memfd) => match memfd.add_seals(arg as u32) {
                Ok(()) => 0,
                Err(error) => error.to_errno(),
            },
            Err(error) => error.to_errno(),
        },
        abi::F_GET_SEALS => match crate::ipc::memfd::instance(fd as u64) {
            Ok(memfd) => memfd.seals() as i64,
            Err(error) => error.to_errno(),
        },
        abi::F_GETFL => entry.file.flags() as i64,
        abi::F_SETFL => match entry.file.set_flags(arg as u32) {
            Ok(()) => 0,
            Err(e) => e.to_errno(),
        },
        _ => -abi::EINVAL,
    }
}

const TERMIOS_ICRNL: u32 = 0x100;
const TERMIOS_ISIG: u32 = 0x1;
const TERMIOS_ICANON: u32 = 0x2;
const TERMIOS_ECHO: u32 = 0x8;
const TERMIOS_CS8: u32 = 0x30;
const TERMIOS_CREAD: u32 = 0x80;

fn encode_termios(settings: &crate::tty::Termios) -> [u8; 36] {
    let mut bytes = [0u8; 36];
    let iflag = if settings.icrnl { TERMIOS_ICRNL } else { 0 };
    let cflag = TERMIOS_CS8 | TERMIOS_CREAD | 0xf; // B38400
    let mut lflag = if settings.tostop { 0x100 } else { 0 };
    if settings.signals {
        lflag |= TERMIOS_ISIG;
    }
    if settings.canonical {
        lflag |= TERMIOS_ICANON;
    }
    if settings.echo {
        lflag |= TERMIOS_ECHO;
    }
    bytes[0..4].copy_from_slice(&iflag.to_le_bytes());
    bytes[8..12].copy_from_slice(&cflag.to_le_bytes());
    bytes[12..16].copy_from_slice(&lflag.to_le_bytes());
    bytes[17] = settings.interrupt;
    bytes[18] = settings.quit;
    bytes[19] = settings.erase;
    bytes[20] = settings.kill;
    bytes[21] = settings.eof;
    bytes[23] = 1; // VMIN
    bytes[27] = settings.suspend;
    bytes
}

fn decode_termios(bytes: &[u8]) -> crate::tty::Termios {
    let iflag = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let lflag = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    crate::tty::Termios {
        tostop: lflag & 0x100 != 0,
        canonical: lflag & TERMIOS_ICANON != 0,
        echo: lflag & TERMIOS_ECHO != 0,
        signals: lflag & TERMIOS_ISIG != 0,
        icrnl: iflag & TERMIOS_ICRNL != 0,
        erase: bytes[19],
        kill: bytes[20],
        eof: bytes[21],
        interrupt: bytes[17],
        quit: bytes[18],
        suspend: bytes[27],
    }
}

const FIONREAD: u64 = 0x541B;
const FIONBIO: u64 = 0x5421;
const FIONCLEX: u64 = 0x5450;
const FIOCLEX: u64 = 0x5451;
const FIOASYNC: u64 = 0x5452;
const TIOCSCTTY: u64 = 0x540E;
const TIOCNOTTY: u64 = 0x5422;

// Native ifreq has a 16-byte name followed by the ifr_data pointer.
fn ethtool(net: &sched::ns::NetNamespace, ifreq: u64) -> Result<(), vfs::VfsError> {
    use vfs::VfsError;
    let mut request = [0; 24];
    uaccess::read(ifreq, &mut request)?;
    let end = request[..15].iter().position(|&c| c == 0).unwrap_or(15);
    let name = core::str::from_utf8(&request[..end]).map_err(|_| VfsError::NoDevice)?;
    let dev = net.named(name).ok_or(VfsError::NoDevice)?;
    let data = u64::from_ne_bytes(request[16..].try_into().unwrap());
    const ETHTOOL_GDRVINFO: u32 = 3;
    if uaccess::read_value::<u32>(data)? != ETHTOOL_GDRVINFO {
        return Err(VfsError::MessageNotSupported);
    }
    let driver = dev.driver_name().ok_or(VfsError::MessageNotSupported)?;
    let mut info = [0u8; 196]; // sizeof(struct ethtool_drvinfo)
    info[..4].copy_from_slice(&ETHTOOL_GDRVINFO.to_ne_bytes());
    let n = driver.len().min(31);
    info[4..4 + n].copy_from_slice(&driver.as_bytes()[..n]);
    uaccess::write(data, &info)
}

fn sys_ioctl(fd: i32, cmd: u32, arg: u64) -> i64 {
    // Linux declares the request as `unsigned int`; musl passes its 32-bit
    // `int` request through the 64-bit syscall register, so the sign-extended
    // high half must be discarded before comparing against _IOC-encoded
    // numbers whose direction bits set bit 31.
    let cmd = u64::from(cmd);
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if let Some(net) = entry.file.socket_net.as_ref() {
        let result = match cmd {
            0x8946 => Some(ethtool(net, arg)),
            0x8910
            | 0x8912..=0x891e
            | 0x8921..=0x8924
            | 0x8927
            | 0x8929
            | 0x8933
            | 0x8942
            | 0x8943
            | 0x8970
            | 0x8971 => Some(crate::net::interface::ioctl(net, cmd, arg)),
            _ => None,
        };
        if let Some(result) = result {
            return result.map_or_else(|e| e.to_errno(), |_| 0);
        }
    }
    match cmd {
        // Generic descriptor ioctls, valid on every file type.
        FIONBIO => {
            let enable = match uaccess::read_value::<i32>(arg) {
                Ok(value) => value != 0,
                Err(e) => return e.to_errno(),
            };
            let flags = entry.file.flags();
            let updated = if enable {
                flags | abi::O_NONBLOCK
            } else {
                flags & !abi::O_NONBLOCK
            };
            return match entry.file.set_flags(updated) {
                Ok(()) => 0,
                Err(e) => e.to_errno(),
            };
        }
        FIOCLEX | FIONCLEX => {
            let result = vfs::current_fd_table()
                .write()
                .set_cloexec(fd as usize, cmd == FIOCLEX);
            return match result {
                Ok(()) => 0,
                Err(e) => e.to_errno(),
            };
        }
        FIOASYNC => return 0,
        // do_vfs_ioctl(): a regular file answers FIONREAD itself with
        // i_size - f_pos; every other file type defers to its own ioctl.
        FIONREAD => {
            if let Ok(meta) = entry.file.inode.metadata()
                && meta.kind == vfs::InodeKind::Regular
            {
                let remaining = (meta.size as i64).wrapping_sub(entry.file.offset() as i64) as i32;
                return uaccess::write_value(arg, &remaining).map_or_else(|e| e.to_errno(), |_| 0);
            }
        }
        _ => {}
    }
    let console_vt = entry.file.inode.console_vt();
    if let Some(vt) = console_vt {
        use crate::tty::TtyDevice;
        let device = vfs::fd::console_device(entry.file.inode.metadata().map_or(0, |m| m.rdev), vt);
        if device != TtyDevice::Serial0
            && let Some(result) = crate::tty::vt::ioctl(vt, cmd, arg)
        {
            return result.map_or_else(|e| e.to_errno(), |n| n as i64);
        }
        if matches!(cmd, abi::TIOCGWINSZ | 0x5414 | 0x80045432) {
            static WINSIZES: crate::sync::SpinLock<[Option<[u16; 4]>; 9]> =
                crate::sync::SpinLock::new([None; 9]);
            let status = crate::tty::status();
            let index = match device {
                TtyDevice::Serial0 => 0,
                TtyDevice::Foreground => status.active_vt,
                TtyDevice::Virtual(n) => n,
            };
            if index >= 9 {
                return -abi::ENOTTY;
            }
            if cmd == 0x80045432 {
                // TIOCGDEV
                let dev = abi::makedev(4, if index == 0 { 64 } else { index as u64 }) as u32;
                return uaccess::write_value(arg, &dev).map_or_else(|e| e.to_errno(), |_| 0);
            }
            let default = if index == 0 {
                [25, 80, 0, 0]
            } else {
                [
                    status.rows.max(25) as u16,
                    status.columns.max(80) as u16,
                    0,
                    0,
                ]
            };
            let current = WINSIZES.lock()[index].unwrap_or(default);
            if cmd == abi::TIOCGWINSZ {
                return uaccess::write_value(arg, &current).map_or_else(|e| e.to_errno(), |_| 0);
            }
            let size = match uaccess::read_value::<[u16; 4]>(arg) {
                Ok(s) => s,
                Err(e) => return e.to_errno(),
            };
            if size != current {
                WINSIZES.lock()[index] = Some(size);
                let pgid = device.job().1;
                if pgid != 0 {
                    let _ = crate::signal::send_to_pgrp(pgid, crate::signal::SIGWINCH);
                }
            }
            return 0;
        }
    }
    let console = console_vt.is_some();
    let device = console_vt
        .map(|vt| vfs::fd::console_device(entry.file.inode.metadata().map_or(0, |m| m.rdev), vt))
        .unwrap_or(crate::tty::TtyDevice::Foreground);
    if console && cmd == 0x540b {
        if let Err(e) = crate::tty::tty_check_change(device.job(), false) {
            return e.to_errno();
        }
        match arg {
            0 | 2 => device.flush(),
            1 => {}
            _ => return -abi::EINVAL,
        }
        return 0;
    }
    if console && cmd == TIOCNOTTY {
        let Some(task) = sched::current() else {
            return -abi::ESRCH;
        };
        let stats = task.stats();
        if device.job().0 != stats.sid {
            return -abi::ENOTTY;
        }
        if stats.tgid == stats.sid {
            crate::tty::release_session(stats.sid);
        }
        return 0;
    }
    if console && cmd == TIOCSCTTY {
        let Some(task) = sched::current() else {
            return -abi::ESRCH;
        };
        let stats = task.stats();
        if stats.tgid != stats.sid {
            return -abi::EPERM;
        }
        if device.job().0 == stats.sid {
            return 0;
        }
        if crate::tty::pty::session_info(stats.sid).is_some()
            || !device.assign(
                stats.sid,
                stats.pgid,
                arg == 1 && task.credentials().euid == 0,
            )
        {
            return -abi::EPERM;
        }
        return 0;
    }
    const TCGETS2: u64 = 0x802c542a;
    const TCSETS2: u64 = 0x402c542b;
    const TCSETSW2: u64 = 0x402c542c;
    const TCSETSF2: u64 = 0x402c542d;
    if let Some(vt) = console_vt
        && matches!(
            cmd,
            abi::TCGETS
                | abi::TCSETS
                | abi::TCSETSW
                | abi::TCSETSF
                | TCGETS2
                | TCSETS2
                | TCSETSW2
                | TCSETSF2
        )
    {
        let device = vfs::fd::console_device(entry.file.inode.metadata().map_or(0, |m| m.rdev), vt);
        let size = if cmd > 0xffff { 44 } else { 36 };
        if matches!(cmd, abi::TCGETS | TCGETS2) {
            let Ok(settings) = crate::tty::termios(device) else {
                return -abi::ENOTTY;
            };
            let mut bytes = [0u8; 44];
            bytes[..36].copy_from_slice(&encode_termios(&settings));
            bytes[36..40].copy_from_slice(&38400u32.to_ne_bytes());
            bytes[40..44].copy_from_slice(&38400u32.to_ne_bytes());
            return uaccess::write(arg, &bytes[..size]).map_or_else(|e| e.to_errno(), |_| 0);
        }
        if let Err(e) = crate::tty::tty_check_change(device.job(), false) {
            return e.to_errno();
        }
        let bytes = match uaccess::read_vec(arg, size, 44) {
            Ok(bytes) => bytes,
            Err(e) => return e.to_errno(),
        };
        if matches!(cmd, abi::TCSETSF | TCSETSF2) {
            device.flush()
        }
        return crate::tty::set_termios(device, decode_termios(&bytes)).map_or(-abi::ENOTTY, |_| 0);
    }
    // Only the console is handled here; other terminals (pty slaves) implement
    // these requests in their own `Inode::ioctl`.
    if console && matches!(cmd, abi::TIOCGPGRP | abi::TIOCSPGRP | abi::TIOCGSID) {
        let Some(task) = sched::current() else {
            return -abi::ESRCH;
        };
        let stats = task.stats();
        if !stats.user {
            return -abi::ENOTTY;
        }
        match cmd {
            abi::TIOCGPGRP => {
                if device.job().0 != stats.sid {
                    return -abi::ENOTTY;
                }
                let pgrp = task.ns_proxy().pid.nr(device.job().1) as u32;
                return match uaccess::write_value(arg, &pgrp) {
                    Ok(()) => 0,
                    Err(e) => e.to_errno(),
                };
            }
            abi::TIOCGSID => {
                if device.job().0 != stats.sid {
                    return -abi::ENOTTY;
                }
                let sid = task.ns_proxy().pid.nr(stats.sid) as u32;
                return match uaccess::write_value(arg, &sid) {
                    Ok(()) => 0,
                    Err(e) => e.to_errno(),
                };
            }
            _ => {
                let group = match crate::tty::tiocspgrp(device.job(), arg) {
                    Ok(g) => g,
                    Err(e) => return e.to_errno(),
                };
                if !device.set_group(stats.sid, group) {
                    return -abi::ENOTTY;
                }
                return 0;
            }
        }
    }
    match entry.file.inode.ioctl(cmd, arg) {
        Ok(val) => {
            if cmd == abi::BLKGETSIZE64 || cmd == abi::BLKGETSIZE {
                return match uaccess::write_value(arg, &val) {
                    Ok(()) => 0,
                    Err(e) => e.to_errno(),
                };
            }
            if cmd == abi::BLKSSZGET {
                return match uaccess::write_value(arg, &(val as u32)) {
                    Ok(()) => 0,
                    Err(e) => e.to_errno(),
                };
            }
            val as i64
        }
        Err(e) => e.to_errno(),
    }
}

fn sys_fstat(fd: i32, stat_ptr: *mut LinuxStat) -> i64 {
    if stat_ptr.is_null() {
        return -abi::EFAULT;
    }
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    match entry.file.inode.metadata() {
        Ok(mut meta) => {
            if meta.dev == 1
                && let Ok((mount, _)) = vfs::find_mount(&entry.file.abs_path)
            {
                meta.dev = vfs::mount_dev_id(&mount);
            }
            let lstat = LinuxStat::from(meta);
            match uaccess::write_value(stat_ptr as u64, &lstat) {
                Ok(()) => 0,
                Err(e) => e.to_errno(),
            }
        }
        Err(e) => e.to_errno(),
    }
}

fn sys_newfstatat(dirfd: i32, path_ptr: *const u8, stat_ptr: *mut LinuxStat, flags: u32) -> i64 {
    if stat_ptr.is_null() {
        return -abi::EFAULT;
    }
    if (flags & abi::AT_EMPTY_PATH) != 0 && !path_ptr.is_null() {
        let b0 = match uaccess::read_value::<u8>(path_ptr as u64) {
            Ok(b) => b,
            Err(e) => return e.to_errno(),
        };
        if b0 == 0 {
            return sys_fstat(dirfd, stat_ptr);
        }
    }
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(dirfd, &path_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    let follow = (flags & abi::AT_SYMLINK_NOFOLLOW) == 0;
    let (inode, resolved) = match vfs::lookup_abs(&abs_path, follow) {
        Ok(r) => r,
        Err(VfsError::NotFound) => {
            if let Some(meta) = crate::ipc::unix::path_metadata(&abs_path) {
                let lstat = LinuxStat::from(meta);
                return match uaccess::write_value(stat_ptr as u64, &lstat) {
                    Ok(()) => 0,
                    Err(e) => e.to_errno(),
                };
            }
            return -abi::ENOENT;
        }
        Err(e) => return e.to_errno(),
    };
    match inode.metadata() {
        Ok(mut meta) => {
            if meta.dev == 1
                && let Ok((mount, _)) = vfs::find_mount(&resolved)
            {
                meta.dev = vfs::mount_dev_id(&mount);
            }
            let lstat = LinuxStat::from(meta);
            match uaccess::write_value(stat_ptr as u64, &lstat) {
                Ok(()) => 0,
                Err(e) => e.to_errno(),
            }
        }
        Err(e) => e.to_errno(),
    }
}

fn sys_getdents(fd: i32, dirp: u64, count: u32, legacy: bool) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) if e.file.flags() & abi::O_PATH == 0 => e,
        _ => return -abi::EBADF,
    };
    let mut kbuf = vec![0; count.min(32768) as usize];
    match entry
        .file
        .getdents(&mut kbuf, legacy, |bytes| uaccess::write(dirp, bytes))
    {
        Ok(n) => n as i64,
        Err(e) => e.to_errno(),
    }
}

fn sys_sync_file_range(fd: i32, offset: i64, len: i64, flags: u32) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) if e.file.flags() & abi::O_PATH == 0 => e,
        _ => return -abi::EBADF,
    };
    if flags & !7 != 0 || offset < 0 || len < 0 || offset.checked_add(len).is_none() {
        return -abi::EINVAL;
    }
    use vfs::InodeKind::*;
    match entry.file.inode.metadata() {
        Ok(m) if matches!(m.kind, Regular | Directory | BlockDevice | Symlink) => {}
        Ok(_) => return -abi::ESPIPE,
        Err(e) => return e.to_errno(),
    }
    let end = if len == 0 { i64::MAX } else { offset + len - 1 };
    entry
        .file
        .inode
        .sync_file_range(offset as u64, end as u64, flags)
        .map_or_else(|e| e.to_errno(), |_| 0)
}

fn sys_mkdirat(dirfd: i32, path_ptr: *const u8, mode: u32) -> i64 {
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(dirfd, &path_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    match vfs::mkdir_abs(&abs_path, mode) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

fn sys_unlinkat(dirfd: i32, path_ptr: *const u8, flags: u32) -> i64 {
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(dirfd, &path_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    let remove_dir = (flags & abi::AT_REMOVEDIR) != 0;
    match vfs::unlink_abs(&abs_path, remove_dir) {
        Ok(()) => 0,
        Err(VfsError::NotFound) if !remove_dir => {
            // Pathname AF_UNIX sockets have no VFS directory entry in this
            // single-namespace implementation; unlink removes the binding.
            if crate::ipc::unix::unbind_path(&abs_path) {
                0
            } else {
                -abi::ENOENT
            }
        }
        Err(e) => e.to_errno(),
    }
}

fn sys_symlinkat(target_ptr: *const u8, newdirfd: i32, linkpath_ptr: *const u8) -> i64 {
    let target = match read_c_string(target_ptr, uaccess::PATH_MAX) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let link_str = match read_c_string(linkpath_ptr, uaccess::PATH_MAX) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_link = match vfs::resolve_at_path(newdirfd, &link_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    match vfs::symlink_abs(&target, &abs_link) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

fn sys_readlinkat(dirfd: i32, path_ptr: *const u8, buf: *mut u8, bufsiz: usize) -> i64 {
    if buf.is_null() {
        return -abi::EFAULT;
    }
    if bufsiz == 0 {
        return -abi::EINVAL;
    }
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let result = if path_str.is_empty() {
        get_open_file(dirfd).and_then(|entry| entry.file.inode.readlink())
    } else {
        vfs::resolve_at_path(dirfd, &path_str).and_then(|path| vfs::readlink_abs(&path))
    };
    match result {
        Ok(target) => {
            let bytes = target.as_bytes();
            let copy_len = bytes.len().min(bufsiz);
            if let Err(e) = uaccess::write(buf as u64, &bytes[..copy_len]) {
                return e.to_errno();
            }
            copy_len as i64
        }
        Err(e) => e.to_errno(),
    }
}

fn sys_faccessat(dirfd: i32, path_ptr: *const u8, mode: u32, flags: u32) -> i64 {
    if mode & !7 != 0
        || flags & !(abi::AT_SYMLINK_NOFOLLOW | abi::AT_EACCESS | abi::AT_EMPTY_PATH) != 0
    {
        return -abi::EINVAL;
    }
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    // Unlike everything else, this is about the real user and group.
    let real_ids = flags & abi::AT_EACCESS == 0;
    let found = if (flags & abi::AT_EMPTY_PATH) != 0 && path_str.is_empty() {
        get_open_file(dirfd).map(|entry| (entry.file.inode.clone(), entry.file.abs_path.clone()))
    } else {
        let abs_path = match vfs::resolve_at_path(dirfd, &path_str) {
            Ok(p) => p,
            Err(e) => return e.to_errno(),
        };
        let opts = vfs::LookupOptions {
            root: vfs::current_root(),
            follow_final: (flags & abi::AT_SYMLINK_NOFOLLOW) == 0,
            real_ids,
            ..vfs::LookupOptions::default()
        };
        vfs::lookup_abs_opts(&abs_path, &opts)
    };
    match found.and_then(|(inode, path)| vfs::permission::access(&*inode, &path, mode, real_ids)) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Linux `do_sys_ftruncate()` / `do_ftruncate()`: a negative length is
/// refused before the descriptor is looked up, an `O_PATH` descriptor is
/// `EBADF` (`fdget()`), and only a regular file opened for writing may be
/// truncated.
fn sys_ftruncate(fd: i32, length: u64) -> i64 {
    if (length as i64) < 0 {
        return -abi::EINVAL;
    }
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    if entry.file.flags() & abi::O_PATH != 0 {
        return -abi::EBADF;
    }
    match entry.file.truncate(length) {
        Ok(()) => {
            // notify_change(ATTR_SIZE) reports FS_MODIFY.
            crate::ipc::inotify::notify(&entry.file.abs_path, crate::ipc::inotify::IN_MODIFY);
            0
        }
        Err(e) => e.to_errno(),
    }
}

fn sys_getcwd(buf: *mut u8, size: usize) -> i64 {
    if buf.is_null() {
        return -abi::EFAULT;
    }
    let cwd = vfs::current_cwd();
    let bytes = cwd.as_bytes();
    if bytes.len() + 1 > size {
        return -abi::ERANGE;
    }
    let mut terminated = bytes.to_vec();
    terminated.push(0);
    if let Err(e) = uaccess::write(buf as u64, &terminated) {
        return e.to_errno();
    }
    (bytes.len() + 1) as i64
}

fn sys_chdir(path_ptr: *const u8) -> i64 {
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(abi::AT_FDCWD, &path_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    let (inode, final_path) = match vfs::lookup_abs(&abs_path, true) {
        Ok(r) => r,
        Err(e) => return e.to_errno(),
    };
    match inode.metadata() {
        Ok(meta) if meta.kind == vfs::InodeKind::Directory => {
            if let Err(error) = vfs::permission::permission(&*inode, vfs::permission::MAY_EXEC) {
                return error.to_errno();
            }
            vfs::set_current_cwd(final_path);
            0
        }
        Ok(_) => -abi::ENOTDIR,
        Err(e) => e.to_errno(),
    }
}

fn sys_fsync(fd: i32) -> i64 {
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    match entry.file.inode.sync() {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

fn sys_statfs(path_ptr: *const u8, buf_ptr: *mut LinuxStatFs) -> i64 {
    if buf_ptr.is_null() {
        return -abi::EFAULT;
    }
    let mut name = UserPath::new();
    let path_str = match name.read(path_ptr as u64) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(abi::AT_FDCWD, &path_str) {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    let (mount, _) = match vfs::find_mount(&abs_path) {
        Ok(m) => m,
        Err(e) => return e.to_errno(),
    };
    match mount.fs.statfs() {
        Ok(sfs) => match uaccess::write_value(buf_ptr as u64, &LinuxStatFs::from(sfs)) {
            Ok(()) => 0,
            Err(e) => e.to_errno(),
        },
        Err(e) => e.to_errno(),
    }
}

fn sys_fstatfs(fd: i32, buf_ptr: *mut LinuxStatFs) -> i64 {
    if buf_ptr.is_null() {
        return -abi::EFAULT;
    }
    let entry = match get_open_file(fd) {
        Ok(e) => e,
        Err(e) => return e.to_errno(),
    };
    // Anonymous pidfs and nsfs descriptors have no pathname mount.
    let inode: alloc::sync::Arc<dyn core::any::Any + Send + Sync> = entry.file.inode.clone();
    let magic = if inode.is::<vfs::fd::PidFdInode>() {
        Some(0x50494446)
    } else if inode.is::<sched::ns::NsFileInode>() {
        Some(0x6e736673)
    } else {
        None
    };
    if let Some(magic) = magic {
        let stat = vfs::StatFs {
            magic,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_files: 0,
            free_files: 0,
            max_name_len: 255,
        };
        return uaccess::write_value(buf_ptr as u64, &LinuxStatFs::from(stat))
            .map_or_else(|e| e.to_errno(), |_| 0);
    }
    let (mount, _) = match vfs::find_mount(&entry.file.abs_path) {
        Ok(m) => m,
        Err(e) => return e.to_errno(),
    };
    match mount.fs.statfs() {
        Ok(sfs) => match uaccess::write_value(buf_ptr as u64, &LinuxStatFs::from(sfs)) {
            Ok(()) => 0,
            Err(e) => e.to_errno(),
        },
        Err(e) => e.to_errno(),
    }
}

fn sys_mount(
    source_ptr: *const u8,
    target_ptr: *const u8,
    fstype_ptr: *const u8,
    flags: u64,
    data_ptr: u64,
) -> i64 {
    if let Err(error) = vfs::may_mount() {
        return error.to_errno();
    }
    let source = if source_ptr.is_null() {
        String::from("none")
    } else {
        match read_c_string(source_ptr, 256) {
            Ok(s) => s,
            Err(e) => return e.to_errno(),
        }
    };
    let target = match read_c_string(target_ptr, 256) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let fstype = if fstype_ptr.is_null() {
        String::new()
    } else {
        match read_c_string(fstype_ptr, 64) {
            Ok(s) => s,
            Err(e) => return e.to_errno(),
        }
    };
    let data = if data_ptr == 0 {
        String::new()
    } else {
        match read_c_string(data_ptr as *const u8, 256) {
            Ok(data) => data,
            Err(error) => return error.to_errno(),
        }
    };
    // Linux resolves the mount point with LOOKUP_FOLLOW relative to the
    // caller's cwd, so `/proc/self/fd/N` magic links name the opened object
    // (systemd mounts through O_PATH descriptors this way).
    let target = match resolve_mount_path(&target) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let bind = flags & vfs::abi::MS_BIND != 0;
    let source = if flags & abi::MS_REMOUNT == 0 && (bind || flags & abi::MS_MOVE != 0) {
        match resolve_mount_path(&source) {
            Ok(path) => path,
            Err(error) => return error.to_errno(),
        }
    } else {
        source
    };
    let result = if bind && flags & vfs::abi::MS_REMOUNT != 0 {
        vfs::remount_bind(&target, flags)
    } else if flags & vfs::abi::MS_REMOUNT != 0 {
        vfs::remount(&target, flags)
    } else if bind {
        vfs::bind_mount(&source, &target, flags)
    } else if flags
        & (vfs::abi::MS_PRIVATE
            | vfs::abi::MS_SLAVE
            | vfs::abi::MS_SHARED
            | vfs::abi::MS_UNBINDABLE)
        != 0
    {
        vfs::set_mount_propagation(&target, flags, flags & vfs::abi::MS_REC != 0)
    } else if flags & vfs::abi::MS_MOVE != 0 {
        vfs::move_mount_path(&source, &target)
    } else {
        vfs::mount_by_type_flags(&source, &target, &fstype, flags, &data)
    };
    match result {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Resolve a user path for mount(2)/umount2(2): relative to cwd, following
/// every symlink (including `/proc/<pid>/fd/N` magic links).
fn resolve_mount_path(path: &str) -> Result<String, vfs::VfsError> {
    let abs = vfs::resolve_at_path(abi::AT_FDCWD, path)?;
    let (_, resolved) = vfs::lookup_abs(&abs, true)?;
    Ok(resolved)
}

fn sys_pivot_root(new_root_ptr: *const u8, put_old_ptr: *const u8) -> i64 {
    let new_root = match read_c_string(new_root_ptr, uaccess::PATH_MAX) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let put_old = match read_c_string(put_old_ptr, uaccess::PATH_MAX) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let new_root = match vfs::resolve_at_path(abi::AT_FDCWD, &new_root) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let put_old = match vfs::resolve_at_path(abi::AT_FDCWD, &put_old) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    match vfs::pivot_root(&new_root, &put_old) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

fn sys_chroot(path_ptr: *const u8) -> i64 {
    let task = match sched::current() {
        Some(task) => task,
        None => return -abi::ESRCH,
    };
    if !task.caps().has(sched::cap::CAP_SYS_CHROOT) {
        return -abi::EPERM;
    }
    let path = match read_c_string(path_ptr, uaccess::PATH_MAX) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(abi::AT_FDCWD, &path) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let (inode, resolved) = match vfs::lookup_abs(&abs_path, true) {
        Ok(value) => value,
        Err(error) => return error.to_errno(),
    };
    let meta = match inode.metadata() {
        Ok(meta) => meta,
        Err(error) => return error.to_errno(),
    };
    if meta.kind != vfs::InodeKind::Directory {
        return -abi::ENOTDIR;
    }
    if let Err(error) = vfs::permission::permission(&*inode, vfs::permission::MAY_EXEC) {
        return error.to_errno();
    }
    vfs::current_fs().lock().root = resolved;
    0
}

fn sys_umount2(target_ptr: *const u8, _flags: u32) -> i64 {
    if let Err(error) = vfs::may_mount() {
        return error.to_errno();
    }
    let target = match read_c_string(target_ptr, uaccess::PATH_MAX) {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let target = match vfs::resolve_at_path(abi::AT_FDCWD, &target) {
        Ok(path) => path,
        Err(error) => return error.to_errno(),
    };
    let target = if _flags & vfs::abi::UMOUNT_NOFOLLOW == 0 {
        match vfs::lookup_abs(&target, true) {
            Ok((_, resolved)) => resolved,
            Err(error) => return error.to_errno(),
        }
    } else {
        String::from(&*target)
    };
    match vfs::umount_with_flags(&target, _flags & vfs::abi::MNT_DETACH != 0) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

fn sys_sched_yield() -> i64 {
    sched::yield_now();
    0
}

fn sys_nanosleep(req_ptr: u64) -> i64 {
    if req_ptr == 0 {
        return -abi::EFAULT;
    }
    let ts = match uaccess::read_value::<[u64; 2]>(req_ptr) {
        Ok(ts) => ts,
        Err(e) => return e.to_errno(),
    };
    let [sec, nsec] = ts;
    if sec > i64::MAX as u64 || nsec >= 1_000_000_000 {
        return -abi::EINVAL;
    }
    let micros = sec
        .saturating_mul(1_000_000)
        .saturating_add(nsec.div_ceil(1_000));
    let deadline = crate::time::uptime_micros().saturating_add(micros);
    loop {
        if crate::time::uptime_micros() >= deadline {
            return 0;
        }
        if crate::signal::pending_for_current() {
            return -abi::EINTR;
        }
        sched::park(Some(deadline));
    }
}

fn sys_exit(code: i32, group: bool) -> i64 {
    if let Some(task) = sched::current() {
        let stats = task.stats();
        if group || stats.ltid == stats.tgid {
            crate::tty::vt::release_owner(stats.tgid);
            if stats.tgid == stats.sid {
                crate::tty::release_session(stats.sid)
            }
        }
    }
    let leader = sched::current()
        .map(|task| {
            let stats = task.stats();
            stats.ltid == stats.tgid
        })
        .unwrap_or(true);
    if leader {
        crate::verbose::log(format_args!(
            "Linux ABI: user process exited with code {}",
            code
        ));
        set_last_user_exit_code(code);
    }
    // wait(2) encodes a normal exit in bits 8..15.
    let status = (code & 0xff) << 8;
    if group {
        sched::exit_group(status)
    } else {
        sched::exit(status)
    }
}

fn sys_set_tid_address(tidptr: u64) -> i64 {
    process::set_tid_address(tidptr)
}

fn sys_brk(addr: u64) -> i64 {
    let space = match uaccess::current_space() {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let mut guard = space.lock();
    if addr == 0 {
        guard.brk as i64
    } else {
        guard.resize_brk(addr) as i64
    }
}

#[cfg(target_arch = "x86_64")]
fn sys_arch_prctl(code: u32, addr: u64) -> i64 {
    const ARCH_SET_GS: u32 = 0x1001;
    const ARCH_SET_FS: u32 = 0x1002;
    const ARCH_GET_FS: u32 = 0x1003;
    const ARCH_GET_GS: u32 = 0x1004;

    let base = match code {
        ARCH_SET_GS | ARCH_SET_FS if addr >= crate::user::UserAddressSpace::user_limit() => {
            return -abi::EPERM;
        }
        ARCH_SET_GS => {
            crate::arch::write_user_gs_base(addr);
            return 0;
        }
        ARCH_SET_FS => {
            crate::arch::write_fs_base(addr);
            return 0;
        }
        ARCH_GET_FS => crate::arch::read_fs_base(),
        ARCH_GET_GS => crate::arch::read_user_gs_base(),
        _ => return -abi::EINVAL,
    };
    uaccess::write_value(addr, &base).map_or_else(|error| error.to_errno(), |()| 0)
}

#[cfg(feature = "boot-self-test")]
pub fn run_vfs_syscall_self_test() {
    // Exercise Linux ABI syscalls directly through `dispatch`
    let path = b"/mnt/syscall_test.txt\0";
    let fd = dispatch(
        SYS_OPENAT,
        abi::AT_FDCWD as i64 as u64,
        path.as_ptr() as u64,
        (abi::O_CREAT | abi::O_RDWR | abi::O_TRUNC) as u64,
        0o644,
        0,
        0,
    );
    assert!(fd >= 3, "syscall SYS_OPENAT failed: {}", fd);

    let payload = b"linux-abi-vfs-syscall-verified";
    let written = dispatch(
        SYS_WRITE,
        fd as u64,
        payload.as_ptr() as u64,
        payload.len() as u64,
        0,
        0,
        0,
    );
    assert_eq!(written, payload.len() as i64);

    let mut st = LinuxStat::default();
    let fstat_rc = dispatch(
        SYS_FSTAT,
        fd as u64,
        (&mut st as *mut LinuxStat) as u64,
        0,
        0,
        0,
        0,
    );
    assert_eq!(fstat_rc, 0);
    assert_eq!(st.st_size, payload.len() as i64);

    let pos = dispatch(SYS_LSEEK, fd as u64, 0, abi::SEEK_SET as u64, 0, 0, 0);
    assert_eq!(pos, 0);

    let mut read_buf = [0u8; 64];
    let read_n = dispatch(
        SYS_READ,
        fd as u64,
        read_buf.as_mut_ptr() as u64,
        payload.len() as u64,
        0,
        0,
        0,
    );
    assert_eq!(read_n, payload.len() as i64);
    assert_eq!(&read_buf[..payload.len()], payload);

    // Test getdents64 on /mnt
    let mnt_path = b"/mnt\0";
    let dir_fd = dispatch(
        SYS_OPENAT,
        abi::AT_FDCWD as i64 as u64,
        mnt_path.as_ptr() as u64,
        (abi::O_RDONLY | abi::O_DIRECTORY_GENERIC) as u64,
        0,
        0,
        0,
    );
    assert!(dir_fd >= 3);
    let mut dirent_buf = [0u8; 512];
    let dents_n = dispatch(
        SYS_GETDENTS64,
        dir_fd as u64,
        dirent_buf.as_mut_ptr() as u64,
        dirent_buf.len() as u64,
        0,
        0,
        0,
    );
    assert!(dents_n > 0, "SYS_GETDENTS64 returned {}", dents_n);
    assert_eq!(dispatch(SYS_CLOSE, dir_fd as u64, 0, 0, 0, 0, 0), 0);

    // Test pipe2, dup, close, unlinkat
    let mut pipefds = [0i32; 2];
    assert_eq!(
        dispatch(SYS_PIPE2, pipefds.as_mut_ptr() as u64, 0, 0, 0, 0, 0),
        0
    );
    let msg = b"pipe-ok";
    assert_eq!(
        dispatch(
            SYS_WRITE,
            pipefds[1] as u64,
            msg.as_ptr() as u64,
            msg.len() as u64,
            0,
            0,
            0
        ),
        msg.len() as i64
    );
    let mut pbuf = [0u8; 16];
    assert_eq!(
        dispatch(
            SYS_READ,
            pipefds[0] as u64,
            pbuf.as_mut_ptr() as u64,
            msg.len() as u64,
            0,
            0,
            0
        ),
        msg.len() as i64
    );
    assert_eq!(&pbuf[..msg.len()], msg);
    assert_eq!(dispatch(SYS_CLOSE, pipefds[0] as u64, 0, 0, 0, 0, 0), 0);
    assert_eq!(dispatch(SYS_CLOSE, pipefds[1] as u64, 0, 0, 0, 0, 0), 0);

    assert_eq!(dispatch(SYS_FSYNC, fd as u64, 0, 0, 0, 0, 0), 0);
    assert_eq!(dispatch(SYS_CLOSE, fd as u64, 0, 0, 0, 0, 0), 0);

    // openat2(2): scoped resolution, O_NOFOLLOW/O_PATH and RESOLVE_* flags.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let open2 = |dirfd: i32, path: &[u8], how: &OpenHow| {
        dispatch(
            SYS_OPENAT2,
            dirfd as i64 as u64,
            path.as_ptr() as u64,
            (how as *const OpenHow) as u64,
            core::mem::size_of::<OpenHow>() as u64,
            0,
            0,
        )
    };
    assert!(vfs::mkdir_abs("/p3test", 0o755).is_ok());
    assert!(vfs::write_file("/p3test/file", b"openat2").is_ok());
    let mnt = b"/p3test\0";
    let dir_fd = dispatch(
        SYS_OPENAT,
        abi::AT_FDCWD as i64 as u64,
        mnt.as_ptr() as u64,
        (abi::O_RDONLY | abi::O_DIRECTORY_GENERIC) as u64,
        0,
        0,
        0,
    );
    assert!(dir_fd >= 3);
    assert!(vfs::symlink_abs("/p3test/file", "/p3test/openat2-link").is_ok());

    let mut how = OpenHow {
        flags: abi::O_RDONLY as u64,
        mode: 0,
        resolve: 0,
    };
    let scoped = open2(dir_fd as i32, b"file\0", &how);
    assert!(scoped >= 3, "openat2 BENEATH baseline failed: {scoped}");
    assert_eq!(dispatch(SYS_CLOSE, scoped as u64, 0, 0, 0, 0, 0), 0);

    how.resolve = abi::RESOLVE_BENEATH;
    let escaped = open2(dir_fd as i32, b"../file\0", &how);
    assert_eq!(escaped, -abi::EXDEV);
    let absolute = open2(dir_fd as i32, b"/file\0", &how);
    assert_eq!(absolute, -abi::EXDEV);

    how.resolve = abi::RESOLVE_IN_ROOT;
    let in_root = open2(dir_fd as i32, b"/file\0", &how);
    assert!(in_root >= 3, "openat2 IN_ROOT failed: {in_root}");
    assert_eq!(dispatch(SYS_CLOSE, in_root as u64, 0, 0, 0, 0, 0), 0);
    let in_root_escape = open2(dir_fd as i32, b"/../file\0", &how);
    assert!(
        in_root_escape >= 3,
        "IN_ROOT .. clamp failed: {in_root_escape}"
    );
    assert_eq!(dispatch(SYS_CLOSE, in_root_escape as u64, 0, 0, 0, 0, 0), 0);

    how.resolve = abi::RESOLVE_NO_SYMLINKS;
    let no_symlink = open2(dir_fd as i32, b"openat2-link\0", &how);
    assert_eq!(no_symlink, -abi::ELOOP);

    how.flags = (abi::O_PATH | abi::O_NOFOLLOW) as u64;
    let path_link = open2(dir_fd as i32, b"openat2-link\0", &how);
    assert!(path_link >= 3, "O_PATH symlink failed: {path_link}");
    assert_eq!(
        dispatch(
            SYS_READ,
            path_link as u64,
            read_buf.as_mut_ptr() as u64,
            1,
            0,
            0,
            0
        ),
        -abi::EBADF
    );
    assert_eq!(dispatch(SYS_CLOSE, path_link as u64, 0, 0, 0, 0, 0), 0);

    how.flags = abi::O_RDONLY as u64;
    how.resolve = abi::RESOLVE_NO_SYMLINKS;
    let path_link = open2(dir_fd as i32, b"openat2-link\0", &how);
    assert_eq!(path_link, -abi::ELOOP);

    how.flags = abi::O_RDONLY as u64;
    how.resolve = 0;
    let nofollow = open2(dir_fd as i32, b"openat2-link\0", &how);
    assert!(nofollow >= 3);
    assert_eq!(dispatch(SYS_CLOSE, nofollow as u64, 0, 0, 0, 0, 0), 0);
    how.flags = (abi::O_RDONLY | abi::O_NOFOLLOW) as u64;
    let nofollow = open2(dir_fd as i32, b"openat2-link\0", &how);
    assert_eq!(nofollow, -abi::ELOOP);

    how.flags = (abi::O_RDONLY | abi::O_NOFOLLOW) as u64;
    how.resolve = abi::RESOLVE_NO_SYMLINKS;
    let nofollow = open2(dir_fd as i32, b"openat2-link\0", &how);
    assert_eq!(nofollow, -abi::ELOOP);

    how.flags = (abi::O_RDONLY | abi::O_DIRECTORY_GENERIC | abi::OPENAT2_REGULAR as u32) as u64;
    how.resolve = 0;
    // OPENAT2_REGULAR lives in the upper 32 bits of open_how.flags.
    how.flags = abi::O_RDONLY as u64 | abi::OPENAT2_REGULAR;
    let regular = open2(dir_fd as i32, b"file\0", &how);
    assert!(regular >= 3);
    assert_eq!(dispatch(SYS_CLOSE, regular as u64, 0, 0, 0, 0, 0), 0);
    let not_regular = open2(dir_fd as i32, b".\0", &how);
    assert_eq!(not_regular, -134);

    // NO_XDEV: /dev is a separate mount, so a path from / into /dev must fail.
    how.flags = abi::O_RDONLY as u64;
    how.resolve = abi::RESOLVE_NO_XDEV;
    let xdev = open2(abi::AT_FDCWD, b"dev/null\0", &how);
    assert_eq!(xdev, -abi::EXDEV);

    assert_eq!(dispatch(SYS_CLOSE, dir_fd as u64, 0, 0, 0, 0, 0), 0);
    assert!(vfs::unlink_abs("/p3test/openat2-link", false).is_ok());
    assert!(vfs::unlink_abs("/p3test/file", false).is_ok());
    assert!(vfs::unlink_abs("/p3test", true).is_ok());

    assert_eq!(
        dispatch(
            SYS_UNLINKAT,
            abi::AT_FDCWD as i64 as u64,
            path.as_ptr() as u64,
            0,
            0,
            0,
            0,
        ),
        0
    );

    crate::verbose::log(format_args!("Linux ABI VFS syscall self-test passed"));
}

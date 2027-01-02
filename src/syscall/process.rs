/*
 *       src/syscall/process.rs
 *       Transactional execve, polling, clocks and random ABI boundaries
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
use crate::sched::ns::uid_to_user;
use crate::{
    arch, sched,
    sync::{Mutex, SpinLock},
    user::{UserAddressSpace, elf, exec::Program, stack, uaccess},
    vfs::{self, VfsError, abi},
};
use alloc::{sync::Arc, vec::Vec};
// Linux fs/exec.c: bprm_stack_limits and copy_strings. Include the
// executable name, NUL terminators and one pointer per argv/envp entry.
const MAX_ARG_STRLEN: usize = 32 * 4096;

fn charge(remaining: &mut usize, bytes: usize) -> Result<(), VfsError> {
    *remaining = remaining.checked_sub(bytes).ok_or(VfsError::TooBig)?;
    Ok(())
}

fn strings(pointer: u64, remaining: &mut usize) -> Result<Vec<Vec<u8>>, VfsError> {
    let mut result = Vec::new();
    if pointer == 0 {
        return Ok(result);
    }
    let mut address = pointer;
    loop {
        let string = uaccess::read_value::<u64>(address)?;
        if string == 0 {
            return Ok(result);
        }
        charge(remaining, 8)?;
        let value =
            uaccess::c_string(string, MAX_ARG_STRLEN.min(*remaining)).map_err(|err| match err {
                VfsError::NameTooLong => VfsError::TooBig,
                other => other,
            })?;
        charge(remaining, value.len() + 1)?;
        result.try_reserve(1).map_err(|_| VfsError::NoMemory)?;
        result.push(value);
        address = address.checked_add(8).ok_or(VfsError::Fault)?;
    }
}
const S_ISUID: u32 = 0o4000;
const S_ISGID: u32 = 0o2000;
const MS_NOSUID: u64 = 2;
const MS_NOEXEC: u64 = 8;

/// Apply Linux set-user-ID / set-group-ID exec semantics. The real IDs stay
/// unchanged; effective and saved IDs take the file owner's IDs for the bits
/// present. `no_new_privs` and a `nosuid` mount suppress both bits.
fn exec_credentials(
    mut creds: sched::Credentials,
    meta: &vfs::Stat,
    no_new_privs: bool,
    nosuid: bool,
) -> (sched::Credentials, bool) {
    let old_euid = creds.euid;
    let old_egid = creds.egid;
    if !no_new_privs && !nosuid {
        if meta.mode & S_ISUID != 0 {
            creds.euid = meta.uid;
            creds.suid = meta.uid;
        }
        if meta.mode & S_ISGID != 0 {
            creds.egid = meta.gid;
            creds.sgid = meta.gid;
        }
    }
    // execve resets the filesystem IDs to the effective IDs.
    creds.fsuid = creds.euid;
    creds.fsgid = creds.egid;
    let secure = creds.euid != old_euid || creds.egid != old_egid;
    (creds, secure)
}

/// Linux `get_file_caps`: no file capabilities on a nosuid mount or without a
/// `security.capability` xattr; a malformed xattr fails the exec.
fn exec_file_caps(
    program: &Program,
    nosuid: bool,
) -> Result<Option<sched::cap::FileCaps>, VfsError> {
    if nosuid {
        return Ok(None);
    }
    match program.inode.getxattr(sched::cap::XATTR_NAME_CAPS) {
        Ok(bytes) => {
            // `rootid_owns_currentns`: only for the namespaces of that root.
            let caps = sched::cap::FileCaps::from_xattr(&bytes)?;
            Ok(sched::ns::current_ns_proxy()
                .user
                .has_root(caps.rootid)
                .then_some(caps))
        }
        Err(VfsError::NoData | VfsError::NotSupported) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn execveat(dirfd: i32, path: u64, argv: u64, envp: u64, flags: u32) -> i64 {
    let prepared = (|| -> Result<_, VfsError> {
        if flags & !(abi::AT_EMPTY_PATH | abi::AT_SYMLINK_NOFOLLOW) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let name = uaccess::string(path, 4096)?;
        if name.is_empty() && flags & abi::AT_EMPTY_PATH == 0 {
            return Err(VfsError::NotFound);
        }
        let relative_fd = dirfd != abi::AT_FDCWD && !name.starts_with('/');
        let entry = relative_fd
            .then(|| super::get_open_file(dirfd))
            .transpose()?;
        let inaccessible = entry.as_ref().is_some_and(|fd| fd.cloexec);
        let (inode, resolved_path) = if name.is_empty() {
            let fd = entry.as_ref().ok_or(VfsError::PermissionDenied)?;
            (fd.file.inode.clone(), fd.file.abs_path.clone())
        } else {
            let absolute = vfs::resolve_at_path(dirfd, &name)?;
            vfs::lookup_abs(&absolute, flags & abi::AT_SYMLINK_NOFOLLOW == 0)?
        };
        let program = Program::from_file(vfs::open_exec_inode(inode, resolved_path)?)?;
        let path = if !relative_fd {
            name
        } else if name.is_empty() {
            alloc::format!("/dev/fd/{dirfd}")
        } else {
            alloc::format!("/dev/fd/{dirfd}/{name}")
        };
        let mut remaining =
            (super::current_stack_limit() / 4).clamp(131072, 6 * 1024 * 1024) as usize;
        charge(&mut remaining, path.len() + 1)?;
        let mut argv = strings(argv, &mut remaining)?;
        if argv.is_empty() {
            charge(&mut remaining, 9)?;
            argv.push(Vec::new());
        }
        let env = strings(envp, &mut remaining)?;
        let original_bytes: usize = argv.iter().map(|arg| arg.len() + 9).sum();
        let resolved = crate::user::exec::resolve_program(program, &path, argv, inaccessible)?;
        let final_bytes: usize = resolved.argv.iter().map(|arg| arg.len() + 9).sum();
        charge(&mut remaining, final_bytes.saturating_sub(original_bytes))?;
        let task = sched::current().ok_or(VfsError::InvalidArgument)?;
        let program = &resolved.program;
        // `mnt_may_suid`, and `bprm_fill_uid`: a user namespace has to know the
        // owner to become them.
        let nosuid = super::ptrace::traced(&task)
            || vfs::find_mount(&program.path)?.0.flags & MS_NOSUID != 0;
        let known = task
            .ns_proxy()
            .user
            .has_ids(program.meta.uid, program.meta.gid);
        let (new_creds, secure) = exec_credentials(
            task.credentials(),
            &program.meta,
            task.no_new_privs(),
            nosuid || !known,
        );
        // cap_bprm_creds_from_file: a set-user-ID-root image (or a root real
        // UID) gains the bounding set, file capabilities apply otherwise.
        let file_caps = exec_file_caps(program, nosuid)?;
        let old_caps = task.caps();
        let mut new_caps = old_caps;
        sched::cap::apply_exec(
            &mut new_caps,
            // Root is whoever has UID 0 in the task's namespace.
            uid_to_user(new_creds.euid),
            uid_to_user(new_creds.uid),
            file_caps,
            task.no_new_privs(),
        );
        // AT_SECURE also when a non-root caller gains capabilities.
        let secure = secure
            || (uid_to_user(new_creds.uid) != 0 && new_caps.permitted & !old_caps.permitted != 0);
        let mut space = UserAddressSpace::new().map_err(|_| VfsError::NoMemory)?;
        let loaded = elf::load_elf(&mut space, elf::Image::File(program))?;
        let args: Vec<_> = resolved.argv.iter().map(Vec::as_slice).collect();
        let environment: Vec<_> = env.iter().map(Vec::as_slice).collect();
        let sp = stack::setup(&mut space, &loaded, &path, &args, &environment, secure)
            .map_err(|_| VfsError::TooBig)?;
        // AT_EXECFN keeps the pathname passed to execve; /proc/<pid>/exe follows
        // the resolved executable file (Linux mm->exe_file).
        if let Some(image) = space.image.as_mut() {
            image.executable = program.path.clone();
        }
        Ok((
            Arc::new(Mutex::new(space)),
            loaded.initial_pc,
            sp,
            loaded.tls_tp,
            path,
            new_creds,
            new_caps,
            secure,
        ))
    })();
    let (space, pc, sp, tls_tp, path, new_creds, new_caps, secure) = match prepared {
        Ok(p) => p,
        Err(e) => return e.to_errno(),
    };
    let task = match sched::current() {
        Some(t) => t,
        None => return -abi::ESRCH,
    };
    let old = task.address_space();
    // No fallible operation remains after descriptor/image publication.
    if let Err(error) = crate::signal::prepare_exec(&task) {
        return error.to_errno();
    }
    task.set_comm_from_path(&path);
    super::rseq::clear(&task);
    super::posix_timers::cleanup_process(task.stats().tgid);
    if new_creds != task.credentials() {
        task.set_credentials(new_creds);
    }
    // Also promotes ambient capabilities, including for services which dropped
    // uid before exec with KEEP_CAPS.
    if new_caps != task.caps() {
        task.set_caps(new_caps);
    }
    task.set_dumpable(
        if secure || new_creds.euid != new_creds.uid || new_creds.egid != new_creds.gid {
            vfs::procfs::SUID_DUMPABLE.get()
        } else {
            1
        },
    );
    if task.files_shared() {
        let replacement = Arc::new(crate::sync::RwLock::new(task.files().read().clone()));
        let mut locked = task.lock();
        let shared = core::mem::replace(&mut locked.fd_table, replacement);
        locked.files_shared = false;
        drop(locked);
        drop(shared);
    }
    let closed = task.files().write().close_on_exec();
    drop(closed);
    if let Some(space) = &old {
        task.record_peak(space.lock().peak_resident_pages());
    }
    let mut oom = Arc::new(crate::sync::SpinLock::new(Default::default()));
    arch::disable_interrupts();
    {
        let mut t = task.lock();
        *oom.lock() = *t.oom.lock();
        core::mem::swap(&mut t.oom, &mut oom);
        t.set_address_space(space.clone());
        if let Some(top) = t.kernel_stack_top() {
            arch::set_kernel_stack(crate::smp::current_cpu(), top as u64);
        }
        // SAFETY: this CPU exclusively owns the running task, IRQs are disabled.
        unsafe {
            if let Some(state) = (&mut *t.fpu_state.get()).as_mut() {
                state.reset().expect("valid task FPU reset");
                crate::fpu::restore_current(state).expect("valid task FPU restore");
            }
        }
    }
    UserAddressSpace::activate_shared(&space);
    // The new image no longer borrows a vfork parent's address space.
    task.complete_vfork();
    task.set_syscall_frame(0);
    drop(old);
    drop(oom);
    // enter_user_mode never returns, so anything still owned by this frame would
    // never be dropped; a leaked space would keep every page of this image alive.
    drop(space);
    drop(path);
    if super::ptrace::traced(&task) {
        arch::enable_interrupts();
        super::ptrace::exec(&task, sp, pc);
        arch::disable_interrupts();
    }
    drop(task);
    unsafe {
        crate::user::process::install_tls(tls_tp);
        // See fpu::enable_user: no interrupt may run between opening the
        // gate and the return to user mode.
        arch::disable_interrupts();
        let _ = crate::fpu::enable_user();
        arch::set_in_kernel(0);
        arch::enter_user_mode(pc, sp)
    }
}
pub fn poll(pointer: u64, count: u64, timeout_ms: i64) -> i64 {
    let result = (|| -> Result<usize, VfsError> {
        let count = usize::try_from(count).map_err(|_| VfsError::InvalidArgument)?;
        if count > 1024 {
            return Err(VfsError::InvalidArgument);
        }
        let mut bytes = uaccess::read_vec(pointer, count * 8, 8192)?;
        uaccess::check(pointer, bytes.len(), true)?;
        let deadline = if timeout_ms < 0 {
            u64::MAX
        } else {
            crate::time::uptime_micros().saturating_add((timeout_ms as u64).saturating_mul(1000))
        };
        // Like Linux, hold the files while waiting for them.
        let files: Vec<Option<Arc<vfs::OpenFile>>> = {
            let table = vfs::current_fd_table();
            let table = table.read();
            bytes
                .chunks_exact(8)
                .map(|item| {
                    let fd = i32::from_le_bytes(item[..4].try_into().unwrap());
                    let entry = usize::try_from(fd).ok().and_then(|fd| table.get(fd));
                    entry.map(|entry| entry.file)
                })
                .collect()
        };
        let mut wait = crate::ipc::pollwait::PollWait::new();
        loop {
            wait.arm_with(|sources| {
                if deadline != u64::MAX {
                    sources.expire_at(deadline);
                }
                for file in files.iter().flatten() {
                    file.inode.poll_sources(sources);
                }
            });
            let mut ready = 0;
            for (item, file) in bytes.chunks_exact_mut(8).zip(&files) {
                let fd = i32::from_le_bytes(item[..4].try_into().unwrap());
                let requested = u16::from_le_bytes(item[4..6].try_into().unwrap()) as u32;
                let available = match file {
                    Some(file) => file.inode.poll(),
                    None if fd < 0 => 0,
                    None => 0x20,
                };
                let events = available & (requested | 8 | 16 | 0x20);
                item[6..8].copy_from_slice(&(events as u16).to_le_bytes());
                ready += usize::from(events != 0);
            }
            if ready != 0 || crate::time::uptime_micros() >= deadline {
                uaccess::write(pointer, &bytes)?;
                return Ok(ready);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            wait.sleep();
        }
    })();
    match result {
        Ok(n) => n as i64,
        Err(e) => e.to_errno(),
    }
}
pub fn ppoll(pointer: u64, count: u64, timeout: u64, sigmask: u64, setsize: u64) -> i64 {
    if sigmask != 0 {
        if setsize != 8 {
            return -abi::EINVAL;
        }
        match uaccess::read_value::<u64>(sigmask) {
            Ok(mask) => crate::signal::install_wait_mask(mask),
            Err(e) => return e.to_errno(),
        }
    }
    let millis = if timeout == 0 {
        -1
    } else {
        let ts = match uaccess::read_value::<[u64; 2]>(timeout) {
            Ok(t) => t,
            Err(e) => return e.to_errno(),
        };
        if ts[0] > i64::MAX as u64 || ts[1] >= 1_000_000_000 {
            return -abi::EINVAL;
        }
        ts[0]
            .saturating_mul(1000)
            .saturating_add(ts[1].div_ceil(1_000_000))
            .min(i64::MAX as u64) as i64
    };
    poll(pointer, count, millis)
}
/// `getrandom(2)` with Linux 5.18+ semantics: block until the CRNG is
/// initialized unless GRND_NONBLOCK (EAGAIN) or GRND_INSECURE is given.
/// GRND_RANDOM is accepted and behaves like the default pool.
pub fn getrandom(pointer: u64, count: usize, flags: u32) -> i64 {
    const GRND_NONBLOCK: u32 = 1;
    const GRND_RANDOM: u32 = 2;
    const GRND_INSECURE: u32 = 4;
    /// Linux caps one call at MAX_RW_COUNT >> 8 ... keep a generous bound.
    const MAX_BYTES: usize = 32 << 20;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0
        || flags & (GRND_INSECURE | GRND_RANDOM) == (GRND_INSECURE | GRND_RANDOM)
    {
        return -abi::EINVAL;
    }
    let length = count.min(MAX_BYTES);
    if let Err(e) = uaccess::check(pointer, length, true) {
        return e.to_errno();
    }
    if length == 0 {
        return 0;
    }
    if flags & GRND_INSECURE == 0
        && let Err(error) = crate::random::wait_ready(flags & GRND_NONBLOCK != 0)
    {
        return error.to_errno();
    }
    let mut chunk = [0u8; 4096];
    let mut done = 0;
    while done < length {
        let take = (length - done).min(chunk.len());
        crate::random::get_random_bytes(&mut chunk[..take]);
        if let Err(e) = uaccess::write(pointer + done as u64, &chunk[..take]) {
            return if done == 0 { e.to_errno() } else { done as i64 };
        }
        done += take;
    }
    chunk.fill(0);
    length as i64
}

/// Return the parent task id of the current process.
#[inline]
pub fn getppid() -> i64 {
    crate::sched::with_current(|task| task.ns_proxy().pid.nr(task.ppid()) as i64).unwrap_or(0)
}

#[inline]
pub fn getpid() -> i64 {
    crate::sched::with_current(|task| task.ns_proxy().pid.nr(task.tgid()) as i64).unwrap_or(0)
}

#[inline]
pub fn gettid() -> i64 {
    crate::sched::with_current(|task| task.ns_proxy().pid.nr(task.ltid()) as i64).unwrap_or(0)
}

const WNOHANG: u32 = 1;
const WUNTRACED: u32 = 2;
const WCONTINUED: u32 = 8;
const __WNOTHREAD: u32 = 0x2000_0000;
const __WCLONE: u32 = 0x8000_0000;
const __WALL: u32 = 0x4000_0000;

/// Only a successful reap charges the parent, even when copyout later fails.
fn wait_usage(
    parent: &sched::TaskRef,
    child: &sched::TaskRef,
    exited: bool,
    reap: bool,
) -> [u64; 18] {
    let usage = child.wait_usage(exited);
    if reap {
        parent.account_child(usage);
    }
    usage.linux_rusage()
}

/// Linux wait4 copies status before the optional resource usage.
pub fn wait4(pid: i64, status: u64, options: u32, rusage: u64) -> i64 {
    if options & !(WNOHANG | WUNTRACED | WCONTINUED | __WNOTHREAD | __WCLONE | __WALL) != 0 {
        return -abi::EINVAL;
    }
    if pid == i32::MIN as i64 {
        return -abi::ESRCH;
    }
    // Normal wait4 ignores clone children whose exit signal is not SIGCHLD;
    // __WCLONE selects them and __WALL selects both.
    let exit_matches = |exit_signal: u32| -> bool {
        if options & __WALL != 0 {
            true
        } else if options & __WCLONE != 0 {
            exit_signal != crate::signal::SIGCHLD
        } else {
            exit_signal == crate::signal::SIGCHLD
        }
    };
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let ns = current.ns_proxy().pid.clone();
    let parent = current.stats().tgid;
    let pgid = current.stats().pgid;
    let report = |child: &sched::TaskRef, pid: u64, encoded: i32, exited: bool| {
        let usage = (exited || rusage != 0).then(|| wait_usage(&current, child, exited, exited));
        if status != 0 && uaccess::write_value(status, &encoded).is_err() {
            return -abi::EFAULT;
        }
        if rusage != 0
            && let Some(usage) = usage
            && uaccess::write_value(rusage, &usage).is_err()
        {
            return -abi::EFAULT;
        }
        ns.nr(pid) as i64
    };
    let matches = |child: u64, child_pgid: u64| -> bool {
        if pid == -1 {
            true
        } else if pid == 0 {
            child_pgid == pgid
        } else if pid > 0 {
            ns.nr(child) == pid as u64
        } else {
            ns.nr(child_pgid) == pid.unsigned_abs()
        }
    };
    let mut rechecked = false;
    let signals = current.signals();
    loop {
        // Read before scanning: a child event after this point ends the wait.
        let seen = signals.child_events();
        let (has_tracees, stopped) = super::ptrace::wait(current.ltid(), true, matches);
        if let Some((child, signal)) = stopped {
            return report(&child, child.ltid(), ((signal << 8) | 0x7f) as i32, false);
        }

        for zombie in crate::sched::zombies() {
            let stats = zombie.stats();
            if stats.ppid != parent
                || !matches(stats.tgid, stats.pgid)
                || !exit_matches(stats.exit_signal)
            {
                continue;
            }
            // A process with live threads cannot be reaped yet.
            if crate::sched::group_has_live_threads(stats.tgid) {
                continue;
            }
            let Some(zombie) = crate::sched::take_zombie(stats.tgid) else {
                continue;
            };
            return report(&zombie, stats.tgid, stats.exit_code, true);
        }
        if options & WUNTRACED != 0 {
            for task in crate::sched::tasks() {
                let stats = task.stats();
                if !stats.user
                    || stats.ppid != parent
                    || stats.ltid != stats.tgid
                    || stats.state == crate::sched::TaskState::Zombie
                    || !matches(stats.tgid, stats.pgid)
                    || !exit_matches(stats.exit_signal)
                {
                    continue;
                }
                let stopped = {
                    let mut task = task.lock();
                    if task.stop_signal != 0 && !task.stop_reported {
                        task.stop_reported = true;
                        Some(task.stop_signal)
                    } else {
                        None
                    }
                };
                if let Some(signal) = stopped {
                    let encoded = ((signal as i32) << 8) | 0x7f;
                    return report(&task, stats.tgid, encoded, false);
                }
            }
        }
        if options & WCONTINUED != 0 {
            for task in crate::sched::tasks() {
                let stats = task.stats();
                if !stats.user
                    || stats.ppid != parent
                    || stats.ltid != stats.tgid
                    || stats.state == crate::sched::TaskState::Zombie
                    || !matches(stats.tgid, stats.pgid)
                    || !exit_matches(stats.exit_signal)
                {
                    continue;
                }
                let continued = {
                    let mut task = task.lock();
                    core::mem::take(&mut task.continue_pending)
                };
                if continued {
                    let encoded = 0xffffi32;
                    return report(&task, stats.tgid, encoded, false);
                }
            }
        }
        if !has_tracees && !crate::sched::has_children(parent) {
            return -abi::ECHILD;
        }
        if options & WNOHANG != 0 {
            return 0;
        }
        if crate::signal::pending_for_current() {
            // A SIGCHLD handler may be pending because the child just exited;
            // scan once more before reporting EINTR.
            if !rechecked {
                rechecked = true;
                continue;
            }
            return -abi::EINTR;
        }
        rechecked = false;
        // An interrupted wait loops back to the signal check above.
        let _ = signals.wait_child_event(seen);
    }
}

#[cfg(target_arch = "x86_64")]
pub fn fork() -> i64 {
    clone(17, 0, 0, 0, 0)
}

const CLONE_VM: u64 = 0x0000_0100;
const CLONE_FS: u64 = 0x0000_0200;
const CLONE_FILES: u64 = 0x0000_0400;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_VFORK: u64 = 0x0000_4000;
const CLONE_PARENT: u64 = 0x0000_8000;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_NEWNS: u64 = 0x0002_0000;
const CLONE_NEWCGROUP: u64 = 0x0200_0000;
const CLONE_NEWUTS: u64 = 0x0400_0000;
const CLONE_NEWIPC: u64 = 0x0800_0000;
const CLONE_NEWUSER: u64 = 0x1000_0000;
const CLONE_NEWPID: u64 = 0x2000_0000;
const CLONE_NEWNET: u64 = 0x4000_0000;
const CLONE_NEW_OTHER: u64 =
    CLONE_NEWCGROUP | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET;
const CLONE_SYSVSEM: u64 = 0x0004_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
// CLONE_DETACHED is ignored by Linux for the classic clone syscall.
const CLONE_DETACHED: u64 = 0x0040_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
/// Only debuggers see a difference, and there is no tracing of clones.
const CLONE_UNTRACED: u64 = 0x0080_0000;
const CLONE_IO: u64 = 0x8000_0000;

const CLONE_KNOWN: u64 = CLONE_VM
    | CLONE_FS
    | CLONE_FILES
    | CLONE_SIGHAND
    | CLONE_VFORK
    | CLONE_PARENT
    | CLONE_THREAD
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_DETACHED
    | CLONE_CHILD_SETTID
    | CLONE_UNTRACED
    | CLONE_IO
    | CLONE_NEWNS
    | CLONE_NEW_OTHER
    | 0xff;

/// `unshare(2)` for mount, UTS, IPC, net, PID, user, and cgroup namespaces.
/// Mount namespace unsharing implies CLONE_FS, matching Linux.
pub fn unshare(flags: u64) -> i64 {
    const CLONE_FILES: u64 = 0x0000_0400;
    const CLONE_NEWNS: u64 = 0x0002_0000;
    let supported = CLONE_NEWNS | CLONE_NEW_OTHER | CLONE_FS | CLONE_FILES | CLONE_SYSVSEM;
    if flags & !supported != 0 {
        return -abi::EINVAL;
    }
    let Some(task) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let ns_other = flags & CLONE_NEW_OTHER;
    if flags & CLONE_NEWNS != 0
        && (flags & CLONE_NEWUSER == 0)
        && !crate::sched::cap::current_ns_capable(crate::sched::cap::CAP_SYS_ADMIN)
    {
        return -abi::EPERM;
    }
    let new_user = flags & CLONE_NEWUSER != 0;
    if (new_user || flags & CLONE_NEWPID != 0)
        && crate::sched::tasks_in_group(task.stats().tgid).len() > 1
    {
        return -abi::EINVAL;
    }
    // CLONE_NEWUSER implies CLONE_FS.
    let flags = if new_user { flags | CLONE_FS } else { flags };
    if ns_other != 0 {
        match crate::sched::ns::unshare_namespaces(ns_other) {
            Ok(proxy) => task.enter_namespaces(Arc::new(proxy), new_user),
            Err(error) => return error.to_errno(),
        }
    }
    if flags & CLONE_NEWNS != 0 {
        let ns =
            crate::vfs::copy_mount_namespace(&task.mount_namespace(), task.ns_proxy().user.clone());
        task.set_mount_namespace(ns);
        let fs = Arc::new(SpinLock::new((*task.fs().lock()).clone()));
        task.set_fs(fs);
    } else if flags & CLONE_FS != 0 {
        let fs = Arc::new(SpinLock::new((*task.fs().lock()).clone()));
        task.set_fs(fs);
    }
    if flags & (CLONE_SYSVSEM | CLONE_NEWIPC) != 0 {
        let undo = crate::ipc::sysv::Undo::new();
        let old = task.lock().sem_undo.replace(undo);
        drop(old);
    }
    if flags & CLONE_FILES != 0 {
        // File descriptor table sharing is not represented as a flag on the
        // task; a private copy is the safe unshare behaviour.
        let table = Arc::new(crate::sync::RwLock::new(task.files().read().clone()));
        task.set_fd_table(table);
    }
    0
}

/// Linux clone with process and thread semantics across x86_64, aarch64 and riscv64.
pub fn clone(flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
    clone_inner(flags, stack, parent_tid, child_tid, tls, None, None)
}

fn clone_inner(
    flags: u64,
    stack: u64,
    parent_tid: u64,
    child_tid: u64,
    tls: u64,
    pidfd_out: Option<u64>,
    override_cg: Option<Arc<crate::vfs::cgroup::CgroupNode>>,
) -> i64 {
    if flags & !CLONE_KNOWN != 0 {
        return -abi::ENOSYS;
    }
    if flags & CLONE_SYSVSEM != 0 && flags & CLONE_NEWIPC != 0 {
        return -abi::EINVAL;
    }
    let thread = flags & CLONE_THREAD != 0;
    if thread && (flags & (CLONE_SIGHAND | CLONE_VM)) != (CLONE_SIGHAND | CLONE_VM) {
        return -abi::EINVAL;
    }
    if flags & CLONE_SIGHAND != 0 && flags & CLONE_VM == 0 {
        return -abi::EINVAL;
    }
    if flags & CLONE_NEWNS != 0
        && flags & CLONE_NEWUSER == 0
        && !crate::sched::cap::current_ns_capable(crate::sched::cap::CAP_SYS_ADMIN)
    {
        return -abi::EPERM;
    }
    // One process, one user namespace and one PID namespace.
    if (thread && flags & (CLONE_NEWUSER | CLONE_NEWPID) != 0)
        || (flags & CLONE_FS != 0 && flags & CLONE_NEWUSER != 0)
    {
        return -abi::EINVAL;
    }
    let Some(parent) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let parent_stats = parent.stats();
    let parent_ns = parent.ns_proxy();
    if (thread && parent_ns.pid.id != parent_ns.pid_for_children.id)
        || (flags & CLONE_PARENT != 0 && parent_ns.pid.is_init_process(parent_stats.tgid))
    {
        return -abi::EINVAL;
    }
    if !parent_stats.user {
        return -abi::EINVAL;
    }
    let Some(parent_space) = parent.address_space() else {
        return -abi::EINVAL;
    };
    let Some(context) = crate::arch::syscall::capture_user_context() else {
        return -abi::EINVAL;
    };

    let child_space = if flags & CLONE_VM != 0 {
        parent_space.clone()
    } else {
        let mut space = parent_space.lock();
        match space.fork_copy() {
            Ok(space) => Arc::new(Mutex::new(space)),
            Err(_) => return -abi::ENOMEM,
        }
    };
    let files_shared = flags & CLONE_FILES != 0;
    let files = if files_shared {
        parent.files()
    } else {
        Arc::new(crate::sync::RwLock::new(parent.files().read().clone()))
    };
    let fs = if flags & CLONE_FS != 0 {
        parent.fs()
    } else {
        Arc::new(SpinLock::new((*parent.fs().lock()).clone()))
    };
    let signals = if flags & CLONE_SIGHAND != 0 {
        parent.signals()
    } else {
        Arc::new(parent.signals().fork_copy())
    };
    let mut thread_signals = crate::signal::ThreadSignals::new();
    {
        let parent_thread = parent.thread_signals();
        let state = parent_thread.lock();
        thread_signals.blocked = state.blocked;
        if flags & CLONE_VM == 0 {
            thread_signals.altstack_sp = state.altstack_sp;
            thread_signals.altstack_size = state.altstack_size;
            thread_signals.altstack_flags = state.altstack_flags;
        }
    }
    let thread_signals = Arc::new(SpinLock::new(thread_signals));

    let mut child_context = context;
    if stack != 0 {
        child_context.set_stack(stack);
    }
    if flags & CLONE_SETTLS != 0 {
        child_context.set_tls(tls);
    }
    let child_context = alloc::boxed::Box::new(child_context);

    let set_child_tid = (flags & CLONE_CHILD_SETTID != 0).then_some(child_tid);
    let cleared_tid = if flags & CLONE_CHILD_CLEARTID != 0 {
        child_tid
    } else {
        0
    };
    let child_space_for_tid = child_space.clone();

    let vfork_done = (flags & CLONE_VFORK != 0).then(|| Arc::new(crate::sched::Completion::new()));
    let child_cg = override_cg.unwrap_or_else(|| parent.cgroup());
    if let Err(error) = crate::vfs::cgroup::check_and_charge_pid(&child_cg) {
        return error.to_errno();
    }
    let parent_creds = parent.credentials();
    let child_ns_proxy = if flags & CLONE_NEW_OTHER != 0 {
        match crate::sched::ns::clone_namespaces(
            &parent.ns_proxy(),
            flags & CLONE_NEW_OTHER,
            parent_creds.euid,
            parent_creds.egid,
        ) {
            Ok(proxy) => Arc::new(proxy),
            Err(error) => {
                crate::vfs::cgroup::uncharge_pid(&child_cg);
                return error.to_errno();
            }
        }
    } else {
        let parent_proxy = parent.ns_proxy();
        if Arc::ptr_eq(&parent_proxy.pid, &parent_proxy.pid_for_children) {
            parent_proxy
        } else {
            let mut next = (*parent_proxy).clone();
            next.pid = parent_proxy.pid_for_children.clone();
            Arc::new(next)
        }
    };
    let limit = if parent_creds.uid == 0
        || crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_ADMIN)
        || crate::sched::cap::current_capable(crate::sched::cap::CAP_SYS_RESOURCE)
    {
        u64::MAX
    } else {
        super::linux::soft_limit(parent_stats.tgid, 6)
    };
    let reservation = match crate::sched::alloc_pid(&child_ns_proxy, parent_creds.uid, limit) {
        Ok(r) => r,
        Err(e) => {
            crate::vfs::cgroup::uncharge_pid(&child_cg);
            return e.to_errno();
        }
    };
    let pid = reservation.id.number;
    let tgid = if thread { parent_stats.tgid } else { pid };
    let ltid = pid;
    let ppid = if thread || flags & CLONE_PARENT != 0 {
        parent_stats.ppid
    } else {
        parent_stats.tgid
    };
    let exit_signal = if thread { 0 } else { (flags & 0xff) as u32 };

    let pid_ns = child_ns_proxy.pid.clone();
    let child_id = match pid_ns.register_hierarchy(ltid) {
        Ok(id) => id,
        Err(e) => {
            crate::vfs::cgroup::uncharge_pid(&child_cg);
            return e.to_errno();
        }
    };
    let parent_id = parent_ns.pid.nr(ltid);
    if flags & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
        let _ = uaccess::write_value(parent_tid, &(parent_id as i32));
    }
    let mount_ns = if flags & CLONE_NEWNS != 0 {
        crate::vfs::copy_mount_namespace(&parent.mount_namespace(), child_ns_proxy.user.clone())
    } else {
        parent.mount_namespace()
    };
    let (inherited_policy, inherited_rt, inherited_nice, requested_ns, inherited_landlock) = {
        let p = parent.lock();
        (
            if p.policy & 0x4000_0000 != 0 && p.rt_priority != 0 {
                0
            } else {
                p.policy & !0x4000_0000
            },
            if p.policy & 0x4000_0000 != 0 {
                0
            } else {
                p.rt_priority
            },
            if p.policy & 0x4000_0000 != 0 {
                p.nice.max(0)
            } else {
                p.nice
            },
            if p.policy & 0x4000_0000 == 0 {
                p.requested_ns
            } else {
                0
            },
            p.landlock.clone(),
        )
    };
    let _fork_pid = reservation.id.clone();
    let spec = crate::sched::UserTaskSpec {
        reservation,
        sem_undo: if flags & CLONE_SYSVSEM != 0 {
            parent
                .lock()
                .sem_undo
                .clone()
                .unwrap_or_else(crate::ipc::sysv::Undo::new)
        } else {
            crate::ipc::sysv::Undo::new()
        },
        fpu: parent.fork_fpu(),
        usage: if thread {
            parent.lock().usage.clone()
        } else {
            Arc::new(SpinLock::new(Default::default()))
        },
        oom: if thread || flags & (CLONE_VM | CLONE_VFORK) == CLONE_VM {
            parent.lock().oom.clone()
        } else {
            let policy = *parent.lock().oom.lock();
            Arc::new(crate::sync::SpinLock::new(policy))
        },
        vfork_done: vfork_done.clone(),
        tgid,
        ltid,
        ppid,
        pgid: parent_stats.pgid,
        sid: parent_stats.sid,
        exit_signal,
        clear_child_tid: cleared_tid,
        nice: inherited_nice,
        io_context: parent.io_context().and_then(|context| {
            if flags & CLONE_IO != 0 {
                Some(context)
            } else {
                context.fork()
            }
        }),
        creds: parent_creds,
        groups: parent.groups(),
        comm: parent.comm(),
        no_new_privs: parent.no_new_privs(),
        dumpable: parent.dumpable(),
        caps: if flags & CLONE_NEWUSER != 0 {
            crate::sched::cap::CapSet::root()
        } else {
            parent.caps()
        },
        ns_proxy: child_ns_proxy,
        cgroup: child_cg.clone(),
        fd_table: files,
        files_shared,
        fs,
        mount_ns,
        seccomp: parent.seccomp(),
        policy: inherited_policy,
        rt_priority: inherited_rt,
        requested_ns,
        landlock: inherited_landlock,
        signals,
        thread_signals,
        address_space: child_space,
    };
    let creator = (flags & CLONE_THREAD != 0).then(|| parent.clone());
    let inherited_rseq = if flags & CLONE_VM == 0 {
        parent.lock().rseq
    } else {
        None
    };
    if !thread {
        crate::syscall::inherit_limits(parent_stats.tgid, tgid);
    }
    let result = crate::sched::spawn_user(
        move || {
            if let Some(creator) = creator {
                crate::seccomp::settle(&creator);
            }
            if let Some(address) = set_child_tid {
                // Lock Mutex<UserAddressSpace> while interrupts are enabled,
                // then publish the store and keep interrupts masked through
                // the GS/SYSRET handoff.
                let _ = child_space_for_tid
                    .lock()
                    .write_bytes(address, &(child_id as i32).to_le_bytes());
                crate::arch::disable_interrupts();
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            }
            // enter_user_context never returns, so a capture still alive here
            // is never dropped: this Arc kept every exited child's address
            // space (page tables and private pages) allocated forever. The
            // task's own reference keeps the space alive.
            drop(child_space_for_tid);
            let mut ctx = *child_context;
            drop(child_context);
            if let Some(reg) = inherited_rseq {
                use sched::task::{TIF_RSEQ, TIF_RSEQ_UPDATE};
                let child = sched::current().unwrap();
                child.lock().rseq = Some(reg);
                child.set_tif(TIF_RSEQ | TIF_RSEQ_UPDATE);
                arch::disable_interrupts();
                while child.tif_flags() & TIF_RSEQ_UPDATE != 0 {
                    arch::enable_interrupts();
                    #[cfg(target_arch = "x86_64")]
                    super::rseq::resume(&child, &mut ctx.rip);
                    #[cfg(target_arch = "aarch64")]
                    super::rseq::resume(&child, &mut ctx.elr);
                    #[cfg(target_arch = "riscv64")]
                    super::rseq::resume(&child, &mut ctx.frame.sepc);
                    arch::disable_interrupts();
                }
            }
            // SAFETY: the child owns this address space and the captured user
            // context; it never returns to kernel mode here.
            unsafe { crate::arch::syscall::enter_user_context(&ctx) }
        },
        inherited_nice,
        parent_stats.affinity,
        spec,
    );
    match result {
        Ok(child) => {
            if let Some(pidfd_ptr) = pidfd_out {
                let inode = crate::vfs::fd::PidFdInode::new(child.downgrade());
                let file = Arc::new(crate::vfs::fd::OpenFile::new(
                    inode,
                    alloc::string::String::from("anon_inode:[pidfd]"),
                    abi::O_RDWR,
                ));
                let fd = crate::vfs::fd::install(
                    0,
                    crate::vfs::fd::FdEntry {
                        file,
                        cloexec: true,
                    },
                );
                match fd {
                    Ok(fd) => {
                        if let Err(error) = uaccess::write_value(pidfd_ptr, &(fd as i32)) {
                            let _ = crate::vfs::fd::close(fd);
                            return error.to_errno();
                        }
                    }
                    Err(error) => return error.to_errno(),
                }
            }
            if let Some(done) = &vfork_done {
                // The parent stays suspended until the child gives the address
                // space back, by exec or by exit (both complete `vfork_done`).
                done.wait();
            }
            parent_id as i64
        }
        Err(_) => {
            if !thread {
                crate::syscall::drop_limits(tgid);
            }
            pid_ns.cancel_pid(ltid);
            crate::vfs::cgroup::uncharge_pid(&child_cg);
            -abi::ENOMEM
        }
    }
}

pub fn set_tid_address(pointer: u64) -> i64 {
    if let Some(task) = crate::sched::current() {
        task.lock().clear_child_tid = pointer;
    }
    gettid()
}

pub fn getpgid(pid: i64) -> i64 {
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let target = if pid == 0 {
        current.stats().tgid
    } else if pid > 0 {
        current
            .ns_proxy()
            .pid
            .vpid_to_global(pid as u64)
            .unwrap_or(0)
    } else {
        return -abi::ESRCH;
    };
    match crate::sched::tasks()
        .into_iter()
        .find(|task| task.stats().tgid == target && task.stats().user)
    {
        Some(task) => current.ns_proxy().pid.nr(task.stats().pgid) as i64,
        None => -abi::ESRCH,
    }
}

pub fn setpgid(pid: i64, pgid: i64) -> i64 {
    if pid < 0 || pgid < 0 {
        return -abi::EINVAL;
    }
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let current_stats = current.stats();
    let target_pid = if pid == 0 {
        current_stats.tgid
    } else {
        current
            .ns_proxy()
            .pid
            .vpid_to_global(pid as u64)
            .unwrap_or(0)
    };
    let Some(target) = crate::sched::tasks().into_iter().find(|task| {
        let stats = task.stats();
        stats.user && stats.tgid == target_pid
    }) else {
        return -abi::ESRCH;
    };
    let target_stats = target.stats();
    if target_stats.tgid != current_stats.tgid && target_stats.ppid != current_stats.tgid {
        return -abi::ESRCH;
    }
    if target_stats.tgid == target_stats.sid {
        return -abi::EPERM;
    }
    let new_pgid = if pgid == 0 {
        target_stats.tgid
    } else {
        current
            .ns_proxy()
            .pid
            .vpid_to_global(pgid as u64)
            .unwrap_or(0)
    };
    let group_exists = crate::sched::tasks().into_iter().any(|task| {
        let stats = task.stats();
        stats.user
            && (stats.pgid == new_pgid || (new_pgid == target_pid && stats.tgid == target_pid))
            && stats.sid == target_stats.sid
    });
    if !group_exists {
        return -abi::EPERM;
    }
    for member in crate::sched::tasks_in_group(target_pid) {
        member.lock().set_group(new_pgid, target_stats.sid);
    }
    0
}

pub fn setsid() -> i64 {
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let stats = current.stats();
    if stats.tgid == stats.pgid {
        return -abi::EPERM;
    }
    for member in crate::sched::tasks_in_group(stats.tgid) {
        member.lock().set_group(stats.tgid, stats.tgid);
    }
    current.ns_proxy().pid.nr(stats.tgid) as i64
}

pub fn getsid(pid: i64) -> i64 {
    if pid < 0 {
        return -abi::EINVAL;
    }
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let target = if pid == 0 {
        current.stats().tgid
    } else {
        current
            .ns_proxy()
            .pid
            .vpid_to_global(pid as u64)
            .unwrap_or(0)
    };
    match crate::sched::tasks()
        .into_iter()
        .find(|task| task.stats().tgid == target && task.stats().user)
    {
        Some(task) => current.ns_proxy().pid.nr(task.stats().sid) as i64,
        None => -abi::ESRCH,
    }
}

const P_ALL: u32 = 0;
const P_PID: u32 = 1;
const P_PGID: u32 = 2;
const P_PIDFD: u32 = 3;
const PIDFD_NONBLOCK: u32 = abi::O_NONBLOCK;
const CLONE_PIDFD: u64 = 0x0000_1000;
const CLONE_INTO_CGROUP: u64 = 0x0000_0002_0000_0000;

fn pidfd_from_fd(fd: i32) -> Result<Arc<crate::vfs::fd::PidFdInode>, i64> {
    if fd < 0 {
        return Err(-abi::EBADF);
    }
    let entry = crate::vfs::current_fd_table()
        .read()
        .get(fd as usize)
        .ok_or(-abi::EBADF)?;
    let any: Arc<dyn core::any::Any + Send + Sync> = entry.file.inode.clone();
    any.downcast::<crate::vfs::fd::PidFdInode>()
        .map_err(|_| -abi::EBADF)
}

pub fn pidfd_open(pid: i64, flags: u32) -> i64 {
    if pid <= 0 || (flags & !PIDFD_NONBLOCK) != 0 {
        return -abi::EINVAL;
    }
    let Some(task) = crate::sched::ns::current_ns_proxy()
        .pid
        .vpid_to_global(pid as u64)
        .and_then(crate::sched::find_tgid)
    else {
        return -abi::ESRCH;
    };
    match install_pidfd(task.downgrade(), flags & PIDFD_NONBLOCK) {
        Ok(fd) => fd as i64,
        Err(e) => e.to_errno(),
    }
}

/// Give the current task a pidfd for `process`.
pub fn install_pidfd(
    process: crate::sched::TaskWeak,
    flags: u32,
) -> Result<usize, crate::vfs::VfsError> {
    let file = Arc::new(crate::vfs::fd::OpenFile::new(
        crate::vfs::fd::PidFdInode::new(process),
        alloc::string::String::from("anon_inode:[pidfd]"),
        abi::O_RDWR | flags,
    ));
    crate::vfs::fd::install(
        0,
        crate::vfs::fd::FdEntry {
            file,
            cloexec: true,
        },
    )
}

pub fn pidfd_getfd(pidfd: i32, fd: i32, flags: u32) -> i64 {
    if flags != 0 {
        return -abi::EINVAL;
    }
    let pid = match pidfd_from_fd(pidfd) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Some(target) = pid.target().upgrade() else {
        return -abi::ESRCH;
    };
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let caller = current.credentials();
    let caps = current.caps();
    let group = current.stats().tgid;
    // PTRACE_MODE_ATTACH_REALCREDS. Snapshot the checked task's files
    // together with its credentials, then release it before allocating.
    let user_ns = target.ns_proxy().user.clone();
    let privileged = crate::sched::cap::ns_capable(&user_ns, crate::sched::cap::CAP_SYS_PTRACE);
    let files = {
        let task = target.lock();
        if matches!(
            task.state,
            crate::sched::TaskState::Zombie | crate::sched::TaskState::Dead
        ) {
            return -abi::ESRCH;
        }
        let c = &task.creds;
        if group != task.tgid
            && !privileged
            && (task.dumpable != 1
                || [c.uid, c.euid, c.suid] != [caller.uid; 3]
                || [c.gid, c.egid, c.sgid] != [caller.gid; 3]
                || task.caps.permitted & !caps.permitted != 0)
        {
            return -abi::EPERM;
        }
        task.fd_table.clone()
    };
    let Some(mut entry) = files.read().get(fd as usize) else {
        return -abi::EBADF;
    };
    entry.cloexec = true;
    crate::vfs::fd::install(0, entry).map_or_else(|e| e.to_errno(), |n| n as i64)
}

pub fn pidfd_send_signal(pidfd: i32, sig: i32, _info: u64, flags: u32) -> i64 {
    if flags != 0 || sig < 0 || sig > crate::signal::SIGRTMAX as i32 {
        return -abi::EINVAL;
    }
    let pidfd_inode = match pidfd_from_fd(pidfd) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Some(target) = pidfd_inode.target().upgrade() else {
        return -abi::ESRCH;
    };
    if !crate::sched::ns::current_ns_proxy()
        .pid
        .contains(&target.ns_proxy().pid)
    {
        return -abi::EINVAL;
    }
    let tstats = target.stats();
    if matches!(
        tstats.state,
        crate::sched::TaskState::Zombie | crate::sched::TaskState::Dead
    ) {
        return -abi::ESRCH;
    }
    if let Some(current) = crate::sched::current() {
        let cc = current.credentials();
        let tc = target.credentials();
        if cc.euid != 0
            && cc.euid != tc.uid
            && cc.euid != tc.suid
            && cc.uid != tc.uid
            && cc.uid != tc.suid
            && current.stats().tgid != tstats.tgid
        {
            return -abi::EPERM;
        }
    }
    if sig == 0 {
        return 0;
    }
    let signal = crate::signal::Signal::user(
        sig as u32,
        target
            .ns_proxy()
            .pid
            .nr(crate::signal::current_pid() as u64) as u32,
    );
    if crate::signal::send_to_process(tstats.tgid, signal) {
        0
    } else {
        -abi::ESRCH
    }
}
const WSTOPPED: u32 = 2;
const WEXITED: u32 = 4;
const WNOWAIT: u32 = 0x0100_0000;

fn write_waitid_info(pointer: u64, code: i32, pid: u64, uid: u32, status: i32) -> i64 {
    if pointer == 0 {
        return 0;
    }
    let signo = if code == 0 { 0 } else { crate::signal::SIGCHLD };
    // Leave siginfo padding and fields outside the waitid ABI untouched.
    let header = [signo, 0, code as u32];
    let child = [pid as u32, uid, status as u32];
    if uaccess::write_value(pointer, &header).is_err()
        || uaccess::write_value(pointer.wrapping_add(16), &child).is_err()
    {
        return -abi::EFAULT;
    }
    0
}

/// Linux waitid(2): idtype/id select the child, WEXITED/WSTOPPED/WCONTINUED
/// select event classes and WNOWAIT reports without consuming the event.
pub fn waitid(idtype: u32, id: u32, info: u64, options: u32, rusage: u64) -> i64 {
    if options & !(WNOHANG | WSTOPPED | WEXITED | WCONTINUED | WNOWAIT) != 0
        || options & (WSTOPPED | WEXITED | WCONTINUED) == 0
        || idtype > P_PIDFD
    {
        return -abi::EINVAL;
    }
    let Some(current) = crate::sched::current() else {
        return -abi::ESRCH;
    };
    let ns = current.ns_proxy().pid.clone();
    let parent = current.stats().tgid;
    let caller_pgid = current.stats().pgid;
    let report = |child: &sched::TaskRef, pid: u64, code: i32, status: i32, exited: bool| {
        let reap = exited && options & WNOWAIT == 0;
        if reap || rusage != 0 {
            let usage = wait_usage(&current, child, exited, reap);
            if rusage != 0 && uaccess::write_value(rusage, &usage).is_err() {
                return -abi::EFAULT;
            }
        }
        write_waitid_info(
            info,
            code,
            ns.nr(pid),
            uid_to_user(child.credentials().uid),
            status,
        )
    };
    let selector_pid = if idtype == P_PID {
        ns.vpid_to_global(id as u64).unwrap_or(0)
    } else if idtype == P_PIDFD {
        let pidfd_inode = match pidfd_from_fd(id as i32) {
            Ok(p) => p,
            Err(e) => return e,
        };
        match pidfd_inode.target_tgid() {
            Some(tgid) => tgid,
            None => return -abi::ECHILD,
        }
    } else {
        0
    };
    let selector_pgid = if idtype == P_PGID {
        if id == 0 {
            caller_pgid
        } else {
            ns.vpid_to_global(id as u64).unwrap_or(0)
        }
    } else {
        0
    };
    let matches = |tgid: u64, pgid: u64| -> bool {
        match idtype {
            P_ALL => true,
            P_PID | P_PIDFD => tgid == selector_pid,
            _ => pgid == selector_pgid,
        }
    };
    let mut rechecked = false;
    let signals = current.signals();
    loop {
        // Read before scanning: a child event after this point ends the wait.
        let seen = signals.child_events();
        let (has_tracees, stopped) =
            super::ptrace::wait(current.ltid(), options & WNOWAIT == 0, matches);
        if let Some((child, signal)) = stopped {
            return report(&child, child.ltid(), 4, signal as i32, false);
        }

        if options & WEXITED != 0 {
            for zombie in crate::sched::zombies() {
                let stats = zombie.stats();
                if stats.ppid != parent
                    || !matches(stats.tgid, stats.pgid)
                    || crate::sched::group_has_live_threads(stats.tgid)
                {
                    continue;
                }
                let encoded = stats.exit_code;
                let (code, status) = if encoded & 0x7f == 0 {
                    (crate::signal::CLD_EXITED, (encoded >> 8) & 0xff)
                } else if encoded & 0x80 != 0 {
                    (crate::signal::CLD_DUMPED, encoded & 0x7f)
                } else {
                    (crate::signal::CLD_KILLED, encoded & 0x7f)
                };
                if options & WNOWAIT == 0 && crate::sched::take_zombie(stats.tgid).is_none() {
                    continue;
                }
                return report(&zombie, stats.tgid, code, status, true);
            }
        }
        if options & WSTOPPED != 0 {
            for task in crate::sched::tasks() {
                let stats = task.stats();
                if !stats.user
                    || stats.ppid != parent
                    || stats.ltid != stats.tgid
                    || stats.state == crate::sched::TaskState::Zombie
                    || !matches(stats.tgid, stats.pgid)
                {
                    continue;
                }
                let stopped = {
                    let mut task = task.lock();
                    if task.stop_signal != 0 && (!task.stop_reported || options & WNOWAIT != 0) {
                        if options & WNOWAIT == 0 {
                            task.stop_reported = true;
                        }
                        Some(task.stop_signal)
                    } else {
                        None
                    }
                };
                if let Some(signal) = stopped {
                    return report(
                        &task,
                        stats.tgid,
                        crate::signal::CLD_STOPPED,
                        signal as i32,
                        false,
                    );
                }
            }
        }
        if options & WCONTINUED != 0 {
            for task in crate::sched::tasks() {
                let stats = task.stats();
                if !stats.user
                    || stats.ppid != parent
                    || stats.ltid != stats.tgid
                    || stats.state == crate::sched::TaskState::Zombie
                    || !matches(stats.tgid, stats.pgid)
                {
                    continue;
                }
                let continued = {
                    let mut task = task.lock();
                    if task.continue_pending {
                        if options & WNOWAIT == 0 {
                            task.continue_pending = false;
                        }
                        true
                    } else {
                        false
                    }
                };
                if continued {
                    return report(
                        &task,
                        stats.tgid,
                        crate::signal::CLD_CONTINUED,
                        crate::signal::SIGCONT as i32,
                        false,
                    );
                }
            }
        }
        if !has_tracees && !crate::sched::has_children(parent) {
            return -abi::ECHILD;
        }
        if options & WNOHANG != 0 {
            return write_waitid_info(info, 0, 0, 0, 0);
        }
        if crate::signal::pending_for_current() {
            if !rechecked {
                rechecked = true;
                continue;
            }
            return -abi::EINTR;
        }
        rechecked = false;
        // An interrupted wait loops back to the signal check above.
        let _ = signals.wait_child_event(seen);
    }
}

/// `clone3(2)` over the classic entry point. `args` is `struct clone_args`.
pub fn clone3(args: u64, size: u64) -> i64 {
    if !(64..=4096).contains(&size) {
        return -abi::EINVAL;
    }
    let mut buf = [0u8; 88];
    let copy_len = (size as usize).min(buf.len());
    if let Err(error) = uaccess::read(args, &mut buf[..copy_len]) {
        return error.to_errno();
    }
    let field = |idx: usize| -> u64 {
        let off = idx * 8;
        u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
    };
    let flags = field(0);
    let pidfd = field(1);
    let child_tid = field(2);
    let parent_tid = field(3);
    let exit_signal = field(4);
    let stack = field(5);
    let stack_size = field(6);
    let tls = field(7);
    let set_tid_size = field(9);
    let cgroup_fd = field(10);
    if exit_signal > 64 || flags & 0xff != 0 || set_tid_size != 0 {
        return -abi::EINVAL;
    }
    if (stack == 0) != (stack_size == 0) {
        return -abi::EINVAL;
    }
    let want_pidfd = (flags & CLONE_PIDFD) != 0;
    if want_pidfd && (pidfd == 0 || (flags & (CLONE_DETACHED | CLONE_THREAD)) != 0) {
        return -abi::EINVAL;
    }
    let override_cg = if (flags & CLONE_INTO_CGROUP) != 0 {
        if copy_len < 88 {
            return -abi::EINVAL;
        }
        let fd = cgroup_fd as i32;
        if fd < 0 {
            return -abi::EBADF;
        }
        let entry = match crate::vfs::current_fd_table().read().get(fd as usize) {
            Some(e) => e,
            None => return -abi::EBADF,
        };
        let any: Arc<dyn core::any::Any + Send + Sync> = entry.file.inode.clone();
        match any.downcast::<crate::vfs::cgroup::CgroupDirInode>() {
            Ok(dir) => Some(dir.node()),
            Err(_) => return -abi::EBADF,
        }
    } else {
        None
    };
    let top = stack.saturating_add(stack_size);
    let clean_flags = flags & !(CLONE_PIDFD | CLONE_INTO_CGROUP);
    clone_inner(
        clean_flags | exit_signal,
        top,
        parent_tid,
        child_tid,
        tls,
        want_pidfd.then_some(pidfd),
        override_cg,
    )
}

struct IntervalTimer {
    /// Absolute expiry in monotonic microseconds, zero when disarmed.
    expiry: u64,
    interval: u64,
}

static ALARMS: SpinLock<alloc::collections::BTreeMap<u64, IntervalTimer>> =
    SpinLock::new(alloc::collections::BTreeMap::new());
static ALARM_THREAD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Bumped by setitimer; the alarm thread parks until the earliest expiry or
/// until the set of timers changes.
static ALARM_GENERATION: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static ALARM_WAIT: sched::WaitQueueHead = sched::WaitQueueHead::new();

fn alarms_changed() {
    ALARM_GENERATION.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    ALARM_WAIT.wake_all();
}

fn start_alarm_thread() {
    if ALARM_THREAD.swap(true, core::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let _ = sched::spawn(
        || {
            loop {
                let seen = ALARM_GENERATION.load(core::sync::atomic::Ordering::Acquire);
                let next = ALARMS
                    .lock()
                    .values()
                    .map(|timer| timer.expiry)
                    .filter(|&expiry| expiry != 0)
                    .min();
                if next.is_none_or(|next| next > crate::time::uptime_micros()) {
                    ALARM_WAIT.wait_event(
                        || ALARM_GENERATION.load(core::sync::atomic::Ordering::Acquire) != seen,
                        false,
                        next,
                    );
                    continue;
                }
                let now = crate::time::uptime_micros();
                let mut fired = alloc::vec::Vec::new();
                {
                    let mut alarms = ALARMS.lock();
                    alarms.retain(|&pid, timer| {
                        if timer.expiry == 0 || timer.expiry > now {
                            return true;
                        }
                        fired.push(pid);
                        if timer.interval == 0 {
                            return false;
                        }
                        timer.expiry = now + timer.interval;
                        true
                    });
                }
                for pid in fired {
                    let _ = crate::signal::send_to_process(
                        pid,
                        crate::signal::Signal::kernel(crate::signal::SIGALRM),
                    );
                }
            }
        },
        0,
    );
}

/// `ITIMER_REAL` for a process; the virtual and profiling timers would need CPU
/// accounting hooks that nothing here uses, so they report `EINVAL`.
pub fn setitimer(which: u32, new_value: u64, old_value: u64) -> i64 {
    if which != 0 {
        return -abi::EINVAL;
    }
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let pid = task.stats().tgid;
    let value: [u64; 4] = if new_value != 0 {
        match uaccess::read_value(new_value) {
            Ok(value) => value,
            Err(error) => return error.to_errno(),
        }
    } else {
        [0; 4]
    };
    if value[1] >= 1_000_000 || value[3] >= 1_000_000 {
        return -abi::EINVAL;
    }
    let now = crate::time::uptime_micros();
    let previous = {
        let mut alarms = ALARMS.lock();
        let previous = alarms.get(&pid).map_or([0u64; 4], |timer| {
            let left = timer.expiry.saturating_sub(now);
            [
                timer.interval / 1_000_000,
                timer.interval % 1_000_000,
                left / 1_000_000,
                left % 1_000_000,
            ]
        });
        if new_value != 0 {
            let delay = value[2] * 1_000_000 + value[3];
            if delay == 0 {
                alarms.remove(&pid);
            } else {
                alarms.insert(
                    pid,
                    IntervalTimer {
                        expiry: now + delay,
                        interval: value[0] * 1_000_000 + value[1],
                    },
                );
            }
        }
        previous
    };
    start_alarm_thread();
    alarms_changed();
    if old_value != 0 {
        return match uaccess::write_value(old_value, &previous) {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    0
}

pub fn getitimer(which: u32, value: u64) -> i64 {
    if which != 0 {
        return -abi::EINVAL;
    }
    setitimer(0, 0, value)
}

pub fn alarm(seconds: u32) -> i64 {
    let Some(task) = sched::current() else {
        return -abi::ESRCH;
    };
    let pid = task.stats().tgid;
    let now = crate::time::uptime_micros();
    let mut alarms = ALARMS.lock();
    let previous = alarms.get(&pid).map_or(0, |timer| {
        timer.expiry.saturating_sub(now).div_ceil(1_000_000)
    });
    if seconds == 0 {
        alarms.remove(&pid);
    } else {
        alarms.insert(
            pid,
            IntervalTimer {
                expiry: now + u64::from(seconds) * 1_000_000,
                interval: 0,
            },
        );
    }
    drop(alarms);
    start_alarm_thread();
    alarms_changed();
    previous as i64
}

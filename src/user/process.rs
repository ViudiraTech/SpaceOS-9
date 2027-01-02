/*
 *
 *       src/user/process.rs
 *       User process creation, address space binding and lifecycle execution
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! User process creation and execution.

use crate::{
    arch, sched,
    sync::{Mutex, SpinLock},
    user::{address_space::UserAddressSpace, elf, stack},
};
use alloc::sync::Arc;

pub unsafe fn install_tls(tp: u64) {
    #[cfg(target_arch = "x86_64")]
    {
        crate::arch::write_fs_base(tp);
        crate::arch::write_user_gs_base(0);
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("msr tpidr_el0, {}", in(reg) tp, options(nostack));
    }
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("mv tp, {}", in(reg) tp, options(nostack));
    }
}

/// Start the init process as PID 1.  `path` may be an ELF image or a `#!`
/// script; must be called before any other user process so the PID allocator
/// yields 1.
pub fn spawn_init(path: &str) -> Result<u64, &'static str> {
    if sched::init_pid() != 0 {
        return Err("init already started");
    }
    let argv = [alloc::string::String::from(path)];
    let resolved = match crate::user::exec::resolve(path, &argv) {
        Ok(resolved) => resolved,
        Err(error) => {
            crate::kwarn!("init {} resolve failed: {:?}", path, error);
            return Err("init image unavailable or not executable");
        }
    };
    let mut space = UserAddressSpace::new()?;
    let loaded = elf::load_elf(&mut space, elf::Image::File(&resolved.program))?;
    let args: alloc::vec::Vec<_> = resolved.argv.iter().map(|arg| arg.as_slice()).collect();
    let user_sp = stack::setup(&mut space, &loaded, path, &args, &[], false)?;
    if let Some(image) = space.image.as_mut() {
        image.executable = resolved.program.path.clone();
    }
    let reservation = sched::resources::init_process().map_err(|_| "task resource limit")?;
    if reservation.id.number != 1 {
        return Err("PID 1 was already allocated");
    }
    let space_arc = Arc::new(Mutex::new(space));
    let entry_va = loaded.initial_pc;
    let tls_tp = loaded.tls_tp;
    let spec = sched::UserTaskSpec {
        reservation,
        sem_undo: crate::ipc::sysv::Undo::new(),
        usage: Arc::new(SpinLock::new(Default::default())),
        fpu: None,
        vfork_done: None,
        oom: Arc::new(SpinLock::new(Default::default())),
        tgid: 1,
        ltid: 1,
        ppid: 0,
        pgid: 1,
        sid: 1,
        exit_signal: crate::signal::SIGCHLD,
        clear_child_tid: 0,
        nice: 0,
        io_context: None,
        creds: sched::Credentials::default(),
        groups: alloc::vec::Vec::new(),
        comm: sched::comm_from_path(path),
        no_new_privs: false,
        dumpable: 1,
        caps: sched::cap::CapSet::root(),
        ns_proxy: sched::ns::init_ns_proxy(),
        cgroup: crate::vfs::cgroup::root_cgroup(),
        fd_table: Arc::new(crate::sync::RwLock::new(
            crate::vfs::FileDescriptorTable::new_with_stdio(),
        )),
        files_shared: false,
        fs: Arc::new(SpinLock::new(crate::vfs::FsContext::new())),
        mount_ns: crate::vfs::init_mount_namespace(),
        policy: 0,
        rt_priority: 0,
        requested_ns: 0,
        landlock: None,
        seccomp: crate::seccomp::Seccomp::Disabled,
        signals: Arc::new(crate::signal::SignalState::new()),
        thread_signals: Arc::new(SpinLock::new(crate::signal::ThreadSignals::new())),
        address_space: space_arc,
    };
    sched::spawn_user(
        move || {
            crate::verbose::log(format_args!(
                "Entering user mode: entry={:#x} sp={:#x}",
                entry_va, user_sp
            ));
            // SAFETY: the scheduler installed and activated this address space.
            unsafe {
                install_tls(tls_tp);
                // See fpu::enable_user: no interrupt may run between opening
                // the gate and the return to user mode.
                arch::disable_interrupts();
                let _ = crate::fpu::enable_user();
                arch::set_in_kernel(0);
                arch::enter_user_mode(entry_va, user_sp);
            }
        },
        0,
        sched::CpuMask::all(),
        spec,
    )
    .map_err(|_| "failed to spawn init")?;
    sched::set_init_pid(1);
    Ok(1)
}

pub fn spawn_user_elf(data: &[u8], name: &str) -> Result<u64, &'static str> {
    let mut space = UserAddressSpace::new()?;
    let loaded = elf::load_elf(&mut space, elf::Image::Memory(data))?;
    let user_sp = stack::setup_user_stack(&mut space, &loaded, name)?;
    spawn_image(
        space,
        loaded,
        user_sp,
        name,
        crate::vfs::FileDescriptorTable::new_with_stdio(),
        false,
    )
}

pub(super) fn spawn_image(
    space: UserAddressSpace,
    loaded: elf::LoadedElf,
    user_sp: u64,
    name: &str,
    files: crate::vfs::FileDescriptorTable,
    core_helper: bool,
) -> Result<u64, &'static str> {
    let space_arc = Arc::new(Mutex::new(space));

    let entry_va = loaded.initial_pc;
    let tls_tp = loaded.tls_tp;
    let reservation = sched::alloc_pid(&sched::ns::init_ns_proxy(), 0, u64::MAX)
        .map_err(|_| "task resource limit")?;
    let pid = reservation.id.number;
    let spec = sched::UserTaskSpec {
        reservation,
        sem_undo: crate::ipc::sysv::Undo::new(),
        usage: Arc::new(SpinLock::new(Default::default())),
        fpu: None,
        vfork_done: None,
        oom: Arc::new(SpinLock::new(Default::default())),
        tgid: pid,
        ltid: pid,
        ppid: 1,
        pgid: pid,
        sid: pid,
        exit_signal: crate::signal::SIGCHLD,
        clear_child_tid: 0,
        nice: 0,
        io_context: None,
        creds: sched::Credentials::default(),
        groups: alloc::vec::Vec::new(),
        comm: sched::comm_from_path(name),
        no_new_privs: false,
        dumpable: 1,
        caps: sched::cap::CapSet::root(),
        ns_proxy: sched::ns::init_ns_proxy(),
        cgroup: crate::vfs::cgroup::root_cgroup(),
        fd_table: Arc::new(crate::sync::RwLock::new(files)),
        files_shared: false,
        fs: Arc::new(SpinLock::new(crate::vfs::FsContext::new())),
        mount_ns: crate::vfs::init_mount_namespace(),
        policy: 0,
        rt_priority: 0,
        requested_ns: 0,
        landlock: None,
        seccomp: crate::seccomp::Seccomp::Disabled,
        signals: Arc::new(crate::signal::SignalState::new()),
        thread_signals: Arc::new(SpinLock::new(crate::signal::ThreadSignals::new())),
        address_space: space_arc,
    };

    let cg = spec.cgroup.clone();
    crate::vfs::cgroup::check_and_charge_pid(&cg).map_err(|_| "user task limit")?;
    if core_helper {
        crate::syscall::mark_core_helper(pid);
    }
    let task = sched::spawn_user(
        move || {
            crate::verbose::log(format_args!(
                "Entering user mode: entry={:#x} sp={:#x}",
                entry_va, user_sp
            ));
            // SAFETY: the address space is installed and activated by the
            // scheduler before this closure runs.
            unsafe {
                install_tls(tls_tp);
                // See fpu::enable_user: no interrupt may run between opening
                // the gate and the return to user mode.
                arch::disable_interrupts();
                let _ = crate::fpu::enable_user();
                arch::set_in_kernel(0);
                arch::enter_user_mode(entry_va, user_sp);
            }
        },
        0,
        sched::CpuMask::all(),
        spec,
    )
    .map_err(|_| {
        crate::vfs::cgroup::uncharge_pid(&cg);
        if core_helper {
            crate::syscall::drop_limits(pid);
        }
        "failed to spawn user task"
    })?;

    Ok(task.stats().tgid)
}

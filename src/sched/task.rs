/*
 *
 *       src/sched/task.rs
 *       Kernel task ownership, CPU affinity and checked stack lifetime
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Only kernel threads exist today. User processes, fork, signals and VFS
//! handles are deliberately absent until their resource ownership is implemented.

use crate::{
    arch, fpu,
    sync::{Mutex, SpinLock},
};
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    cell::UnsafeCell,
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering},
};

/// Linux signal_struct OOM policy. CLONE_VM peers share updates until exec;
/// a vfork child borrows the mapping but not the policy.
#[derive(Clone, Copy, Default)]
pub(crate) struct OomPolicy {
    pub adjustment: i16,
    pub minimum: i16,
}

pub const PARKED_NONE: u8 = 0;
pub const PARKED_UNTIMED: u8 = 1;
pub const PARKED_TIMED: u8 = 2;

pub const TIF_SIGPENDING: u32 = 1 << 0;
pub const TIF_SECCOMP: u32 = 1 << 1;
pub const TIF_SIGSUSPEND_RESTORE: u32 = 1 << 2;
pub const TIF_NEED_RESCHED: u32 = 1 << 3;
pub const TIF_PTRACE: u32 = 1 << 6;
pub const TIF_RSEQ: u32 = 1 << 4;
pub const TIF_RSEQ_UPDATE: u32 = 1 << 5;

use crate::signal::{SignalState, ThreadSignals};
use crate::vfs::FsContext;

/// Opaque ownership handle; callers can inspect metadata without borrowing the
/// scheduler-private context or changing task/queue identity.
#[derive(Clone)]
pub struct TaskRef(Arc<SpinLock<Task>>);
static TASKS: SpinLock<Vec<(u64, Weak<SpinLock<Task>>)>> = SpinLock::new(Vec::new());
static ZOMBIES: SpinLock<Vec<TaskRef>> = SpinLock::new(Vec::new());
#[derive(Clone)]
pub struct TaskWeak {
    tid: u64,
    inner: Weak<SpinLock<Task>>,
}
impl TaskWeak {
    pub fn upgrade(&self) -> Option<TaskRef> {
        let task = TaskRef(self.inner.upgrade()?);
        if task.stats().state == TaskState::Dead {
            None
        } else {
            Some(task)
        }
    }
    pub fn tid(&self) -> u64 {
        self.tid
    }

    /// The object that `ipc::wake_object` announces when the task has exited.
    pub(crate) fn exit_event(&self) -> *const TaskLock {
        self.inner.as_ptr()
    }
}
pub fn find(tid: u64) -> Option<TaskRef> {
    let weak = TASKS
        .lock()
        .iter()
        .find(|(id, _)| *id == tid)
        .map(|(_, w)| w.clone())?;
    let task = TaskRef(weak.upgrade()?);
    if task.stats().state == TaskState::Dead {
        None
    } else {
        Some(task)
    }
}

/// Linux thread-group IDs are independent of the scheduler's internal keys.
pub fn find_tgid(tgid: u64) -> Option<TaskRef> {
    if tgid == 0 {
        return None;
    }
    let mut group = None;
    for t in all() {
        if t.tgid() == tgid {
            if t.ltid() == tgid {
                return Some(t);
            }
            group = Some(t);
        }
    }
    group
}
pub fn all() -> Vec<TaskRef> {
    let weak: Vec<_> = TASKS.lock().iter().map(|(_, w)| w.clone()).collect();
    weak.into_iter()
        .filter_map(|w| w.upgrade().map(TaskRef))
        .filter(|t| t.stats().state != TaskState::Dead)
        .collect()
}
pub(crate) fn push_zombie(task: TaskRef) {
    ZOMBIES.lock().push(task);
}
pub(crate) fn zombies() -> Vec<TaskRef> {
    ZOMBIES.lock().clone()
}
pub(crate) fn take_zombie(pid: u64) -> Option<TaskRef> {
    let mut list = ZOMBIES.lock();
    let index = list.iter().position(|task| task.stats().tgid == pid)?;
    let reaped = list.remove(index);
    reaped.lock().state = TaskState::Dead;
    Some(reaped)
}
pub(crate) fn has_children(ppid: u64) -> bool {
    if ZOMBIES.lock().iter().any(|task| task.ppid() == ppid) {
        return true;
    }
    all()
        .iter()
        .any(|task| task.is_user() && task.ppid() == ppid)
}
/// Deliver PR_SET_PDEATHSIG to direct children when their parent dies.
pub(crate) fn deliver_pdeathsig(parent: u64) {
    for child in all() {
        let signal = {
            let task = child.lock();
            if task.user && task.ppid.load(Ordering::Relaxed) == parent {
                task.pdeathsig
            } else {
                0
            }
        };
        if signal != 0 {
            crate::signal::send_to_thread(&child, crate::signal::Signal::kernel(signal));
        }
    }
}

/// Linux subreaper adoption: the nearest living ancestor marked as a child
/// subreaper inherits orphaned descendants, otherwise PID 1 does.
pub(crate) fn nearest_reaper(exiting: u64, mut parent: u64, ns: &super::ns::PidNamespace) -> u64 {
    for _ in 0..64 {
        if parent == 0 {
            break;
        }
        match find_tgid(parent) {
            Some(task) => {
                if task.ns_proxy().pid.id != ns.id {
                    break;
                }
                if task.child_subreaper() {
                    return parent;
                }
                parent = task.ppid();
            }
            None => break,
        }
    }
    ns.reaper_for_exit(exiting)
}

/// Re-parent live children and already-exited zombies after their parent dies.
pub(crate) fn reparent_children(old: u64, new: u64) {
    for task in all() {
        let task = task.lock();
        if task.ppid.load(Ordering::Relaxed) == old {
            task.ppid.store(new, Ordering::Release);
        }
    }
    for task in zombies() {
        let task = task.lock();
        if task.ppid.load(Ordering::Relaxed) == old {
            task.ppid.store(new, Ordering::Release);
        }
    }
}
pub fn last_tid() -> u64 {
    NEXT_TID.load(Ordering::Relaxed).saturating_sub(1)
}
/// Linux `struct io_context`: what a task's I/O is scheduled by. A task has none
/// until it asks for something special, and shares it with `CLONE_IO`.
#[derive(Default)]
pub struct IoContext {
    ioprio: core::sync::atomic::AtomicU16,
}

impl IoContext {
    /// `copy_io` without `CLONE_IO`: a child starts with the same priority.
    pub fn fork(&self) -> Option<Arc<Self>> {
        let ioprio = self.ioprio.load(Ordering::Relaxed);
        (ioprio != 0).then(|| {
            Arc::new(Self {
                ioprio: ioprio.into(),
            })
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    pub uid: u32,
    pub gid: u32,
    pub euid: u32,
    pub egid: u32,
    pub suid: u32,
    pub sgid: u32,
    pub fsuid: u32,
    pub fsgid: u32,
}

/// Build a Linux `task_struct.comm` value from an executable path.
pub fn comm_from_path(path: &str) -> [u8; 16] {
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut comm = [0u8; 16];
    let length = name.len().min(15);
    comm[..length].copy_from_slice(&name.as_bytes()[..length]);
    comm
}

#[derive(Clone, Copy, Debug)]
pub struct TaskStats {
    pub policy: u32,
    pub rt_priority: u32,
    pub io_delay_us: u64,
    pub in_iowait: bool,
    pub tid: u64,
    pub tgid: u64,
    pub ltid: u64,
    pub ppid: u64,
    pub pgid: u64,
    pub sid: u64,
    pub user: bool,
    pub exit_signal: u32,
    pub nice: i32,
    pub start_ns: u64,
    pub state: TaskState,
    pub cpu: usize,
    pub affinity: CpuMask,
    pub runtime_ns: u64,
    pub run_delay_ns: u64,
    pub timer_stats: TimerStats,
    pub wake_delay_ns: u64,
    pub max_wake_delay_ns: u64,
    pub wakeups: u64,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub user_ns: u64,
    pub system_ns: u64,
    pub switches: u64,
    pub voluntary_switches: u64,
    pub involuntary_switches: u64,
    pub migrations: u64,
    pub exit_code: i32,
    pub creds: Credentials,
    /// NUL-padded Linux task command name.
    pub comm: [u8; 16],
    pub pdeathsig: u32,
    pub child_subreaper: bool,
}
impl TaskRef {
    /// Release a vfork parent, once. Must be called without this task's lock.
    pub fn complete_vfork(&self) {
        let done = self.lock().vfork_done.take();
        if let Some(done) = done {
            done.complete();
        }
    }

    /// See `TaskWeak::exit_event`.
    pub(super) fn exit_event(&self) -> *const TaskLock {
        Arc::as_ptr(&self.0)
    }

    /// Kernel thread id without taking the task lock (it never changes).
    #[inline]
    pub fn tid(&self) -> u64 {
        // SAFETY: `tid` is written once before the task is shared and is
        // immutable afterwards; no reference to the locked value is formed.
        unsafe { core::ptr::addr_of!((*self.0.as_ptr()).tid).read() }
    }

    #[inline]
    pub fn tgid(&self) -> u64 {
        // SAFETY: `tgid` is immutable after task construction.
        unsafe { core::ptr::addr_of!((*self.0.as_ptr()).tgid).read() }
    }

    #[inline]
    pub fn ltid(&self) -> u64 {
        // SAFETY: atomic field lives inside the permanent Task allocation.
        unsafe { (*core::ptr::addr_of!((*self.0.as_ptr()).ltid)).load(Ordering::Acquire) }
    }

    #[inline]
    pub fn ppid(&self) -> u64 {
        // SAFETY: atomic field lives inside the permanent Task allocation.
        unsafe { (*core::ptr::addr_of!((*self.0.as_ptr()).ppid)).load(Ordering::Acquire) }
    }

    #[inline]
    pub fn uid(&self) -> u32 {
        unsafe {
            (*core::ptr::addr_of!((*self.0.as_ptr()).uid_euid)).load(Ordering::Acquire) as u32
        }
    }

    #[inline]
    pub fn euid(&self) -> u32 {
        unsafe {
            ((*core::ptr::addr_of!((*self.0.as_ptr()).uid_euid)).load(Ordering::Acquire) >> 32)
                as u32
        }
    }

    #[inline]
    pub fn gid(&self) -> u32 {
        unsafe {
            (*core::ptr::addr_of!((*self.0.as_ptr()).gid_egid)).load(Ordering::Acquire) as u32
        }
    }

    #[inline]
    pub fn egid(&self) -> u32 {
        unsafe {
            ((*core::ptr::addr_of!((*self.0.as_ptr()).gid_egid)).load(Ordering::Acquire) >> 32)
                as u32
        }
    }

    #[inline]
    pub fn tif_flags(&self) -> u32 {
        unsafe { (*core::ptr::addr_of!((*self.0.as_ptr()).tif_flags)).load(Ordering::Acquire) }
    }

    #[inline]
    pub fn set_tif(&self, bit: u32) {
        unsafe {
            (*core::ptr::addr_of!((*self.0.as_ptr()).tif_flags)).fetch_or(bit, Ordering::Release);
        }
    }

    #[inline]
    pub fn clear_tif(&self, bit: u32) {
        unsafe {
            (*core::ptr::addr_of!((*self.0.as_ptr()).tif_flags)).fetch_and(!bit, Ordering::Release);
        }
    }

    #[inline]
    pub fn set_cur_syscall(&self, nr: u64, args: [u64; 6]) {
        unsafe {
            let p = self.0.as_ptr();
            for (slot, arg) in (*core::ptr::addr_of!((*p).cur_syscall_args))
                .iter()
                .zip(args)
            {
                slot.store(arg, Ordering::Relaxed);
            }
            (*core::ptr::addr_of!((*p).cur_syscall_nr)).store(nr, Ordering::Release);
        }
    }

    #[inline]
    pub fn clear_cur_syscall(&self) {
        unsafe {
            (*core::ptr::addr_of!((*self.0.as_ptr()).cur_syscall_nr))
                .store(u64::MAX, Ordering::Release);
        }
    }

    #[inline]
    pub fn mm_root_phys(&self) -> u64 {
        unsafe { (*core::ptr::addr_of!((*self.0.as_ptr()).mm_root_phys)).load(Ordering::Acquire) }
    }

    #[inline]
    pub(super) fn is_saving(&self) -> bool {
        unsafe { (*core::ptr::addr_of!((*self.0.as_ptr()).on_cpu_saving)).load(Ordering::Acquire) }
    }

    /// Link of the `WakeQueue` holding this task; null when on none.
    #[inline]
    pub(super) fn wake_q_next(&self) -> &AtomicPtr<TaskLock> {
        // SAFETY: atomic field of the live task; never accessed non-atomically.
        unsafe { &*core::ptr::addr_of!((*self.0.as_ptr()).wake_q_next) }
    }

    #[inline]
    pub fn cur_syscall(&self) -> Option<(u64, [u64; 6])> {
        unsafe {
            let p = self.0.as_ptr();
            let nr = (*core::ptr::addr_of!((*p).cur_syscall_nr)).load(Ordering::Acquire);
            (nr != u64::MAX).then(|| {
                let args = &*core::ptr::addr_of!((*p).cur_syscall_args);
                (
                    nr,
                    core::array::from_fn(|index| args[index].load(Ordering::Relaxed)),
                )
            })
        }
    }

    /// The user stack pointer and program counter at the last system call.
    #[inline]
    pub fn set_user_position(&self, sp: u64, pc: u64) {
        unsafe {
            let position = &*core::ptr::addr_of!((*self.0.as_ptr()).user_position);
            position[0].store(sp, Ordering::Relaxed);
            position[1].store(pc, Ordering::Relaxed);
        }
    }

    pub fn user_position(&self) -> [u64; 2] {
        unsafe {
            let position = &*core::ptr::addr_of!((*self.0.as_ptr()).user_position);
            core::array::from_fn(|index| position[index].load(Ordering::Relaxed))
        }
    }

    /// Borrow a live task pointer without modifying the Arc refcount.
    ///
    /// # Safety
    /// Caller guarantees the task remains alive for the whole duration of `f`.
    #[inline]
    pub(super) unsafe fn with_raw<R>(raw: *const SpinLock<Task>, f: impl FnOnce(&Self) -> R) -> R {
        let task = ManuallyDrop::new(Self(unsafe { Arc::from_raw(raw) }));
        f(&task)
    }

    /// Give up this reference as a raw pointer; undone by `from_raw`.
    pub(super) fn into_raw(self) -> *const TaskLock {
        Arc::into_raw(self.0)
    }

    /// # Safety
    /// `raw` came from `into_raw` and its reference is not used again.
    pub(super) unsafe fn from_raw(raw: *const TaskLock) -> Self {
        // SAFETY: forwarded to the caller.
        Self(unsafe { Arc::from_raw(raw) })
    }

    /// Raw identity for the per-CPU current-task slot.
    pub(super) fn as_raw(&self) -> *const SpinLock<Task> {
        Arc::as_ptr(&self.0)
    }

    /// Take a new reference from a pointer published by `as_raw`.
    ///
    /// # Safety
    /// Some other reference must keep the task alive for the whole call.
    pub(super) unsafe fn clone_from_raw(raw: *const SpinLock<Task>) -> Self {
        // SAFETY: the caller guarantees a live strong reference exists.
        unsafe {
            Arc::increment_strong_count(raw);
            Self(Arc::from_raw(raw))
        }
    }

    pub(crate) fn try_lock(&self) -> Option<crate::sync::Guard<'_, Task>> {
        self.0.try_lock()
    }
    pub(crate) fn lock(&self) -> crate::sync::Guard<'_, Task> {
        self.0.lock()
    }
    pub fn downgrade(&self) -> TaskWeak {
        TaskWeak {
            tid: self.tid(),
            inner: Arc::downgrade(&self.0),
        }
    }
    pub fn address_space(&self) -> Option<Arc<Mutex<crate::user::UserAddressSpace>>> {
        self.lock().address_space.clone()
    }
    pub fn set_syscall_frame(&self, frame: usize) {
        self.lock().syscall_frame = frame;
    }
    pub fn syscall_frame(&self) -> usize {
        self.lock().syscall_frame
    }
    pub fn files(&self) -> crate::vfs::SharedFdTable {
        self.lock().fd_table.clone()
    }
    pub fn set_fd_table(&self, table: crate::vfs::SharedFdTable) {
        self.lock().fd_table = table;
    }
    pub fn credentials(&self) -> Credentials {
        self.lock().creds
    }
    pub fn set_credentials(&self, creds: Credentials) {
        let mut task = self.lock();
        task.uid_euid.store(
            u64::from(creds.uid) | (u64::from(creds.euid) << 32),
            Ordering::Release,
        );
        task.gid_egid.store(
            u64::from(creds.gid) | (u64::from(creds.egid) << 32),
            Ordering::Release,
        );
        let user = task.ns_proxy.user.clone();
        if let Some(c) = &mut task.charge {
            c.transfer(&user, creds.uid)
        }
        task.creds = creds;
    }
    pub fn groups(&self) -> Vec<u32> {
        self.lock().groups.clone()
    }
    pub fn set_groups(&self, groups: Vec<u32>) {
        self.lock().groups = groups;
    }
    pub fn set_affinity(&self, affinity: CpuMask) {
        self.lock().affinity = affinity;
    }
    pub fn comm(&self) -> [u8; 16] {
        self.lock().comm
    }
    pub fn set_comm(&self, name: &[u8]) {
        let mut comm = [0u8; 16];
        let length = name.len().min(15);
        comm[..length].copy_from_slice(&name[..length]);
        self.lock().comm = comm;
    }
    pub fn set_comm_from_path(&self, path: &str) {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.set_comm(name.as_bytes());
    }
    pub fn pdeathsig(&self) -> u32 {
        self.lock().pdeathsig
    }
    pub fn set_pdeathsig(&self, signal: u32) {
        self.lock().pdeathsig = signal;
    }
    pub fn dumpable(&self) -> u32 {
        self.lock().dumpable
    }
    pub fn set_dumpable(&self, dumpable: u32) {
        self.lock().dumpable = dumpable;
    }
    pub fn no_new_privs(&self) -> bool {
        self.lock().no_new_privs
    }
    pub fn set_no_new_privs(&self, enabled: bool) {
        self.lock().no_new_privs = enabled;
    }
    pub fn caps(&self) -> super::cap::CapSet {
        self.lock().caps
    }
    pub fn set_caps(&self, caps: super::cap::CapSet) {
        self.lock().caps = caps;
    }
    pub fn ns_proxy(&self) -> Arc<super::ns::NsProxy> {
        self.lock().ns_proxy.clone()
    }
    pub fn set_ns_proxy(&self, proxy: Arc<super::ns::NsProxy>) {
        self.enter_namespaces(proxy, false);
    }
    /// Switch namespaces. Entering a user namespace gives every capability in
    /// it and none outside of it (`set_cred_user_ns`).
    pub fn enter_namespaces(&self, proxy: Arc<super::ns::NsProxy>, new_user: bool) {
        let mut task = self.lock();
        let uid = task.creds.uid;
        if let Some(c) = &mut task.charge {
            c.transfer(&proxy.user, uid)
        }
        task.ns_proxy = proxy;
        if new_user {
            task.caps = super::cap::CapSet::root();
        }
    }
    pub fn cgroup(&self) -> Arc<crate::vfs::cgroup::CgroupNode> {
        self.lock().cgroup.clone()
    }
    pub fn set_cgroup(&self, cgroup: Arc<crate::vfs::cgroup::CgroupNode>) {
        super::classes::move_group(self, cgroup);
    }
    pub fn child_subreaper(&self) -> bool {
        self.lock().child_subreaper
    }
    pub fn set_child_subreaper(&self, enabled: bool) {
        self.lock().child_subreaper = enabled;
    }
    pub fn robust_list(&self) -> u64 {
        self.lock().robust_list
    }

    pub fn set_robust_list(&self, head: u64) {
        self.lock().robust_list = head;
    }

    /// Record the POSIX nice value that `getpriority` and procfs report.
    pub fn set_nice(&self, nice: i32) {
        self.lock().nice = nice;
    }

    pub fn io_context(&self) -> Option<Arc<IoContext>> {
        self.lock().io_context.clone()
    }

    pub fn ioprio(&self) -> u16 {
        let task = self.lock();
        let context = task.io_context.as_ref();
        context.map_or(0, |context| context.ioprio.load(Ordering::Relaxed))
    }

    pub fn set_ioprio(&self, ioprio: u16) {
        let mut task = self.lock();
        let context = task.io_context.get_or_insert_default();
        context.ioprio.store(ioprio, Ordering::Relaxed);
    }

    pub fn clear_child_tid(&self) -> u64 {
        self.lock().clear_child_tid
    }
    pub fn fs(&self) -> Arc<SpinLock<FsContext>> {
        self.lock().fs.clone()
    }
    pub fn set_fs(&self, fs: Arc<SpinLock<FsContext>>) {
        self.lock().fs = fs;
    }
    pub fn mount_namespace(&self) -> crate::vfs::SharedMountNamespace {
        self.lock().mount_ns.clone()
    }
    pub fn set_mount_namespace(&self, ns: crate::vfs::SharedMountNamespace) {
        self.lock().mount_ns = ns;
    }
    pub fn seccomp(&self) -> crate::seccomp::Seccomp {
        self.lock().seccomp.clone()
    }
    pub fn set_seccomp(&self, seccomp: crate::seccomp::Seccomp) {
        let old = {
            let mut task = self.lock();
            task.tif_flags.fetch_or(TIF_SECCOMP, Ordering::Release);
            core::mem::replace(&mut task.seccomp, seccomp)
        };
        // The last reference to a chain frees it, which takes a while.
        drop(old);
    }
    pub fn signals(&self) -> Arc<SignalState> {
        self.lock().signals.clone()
    }
    pub fn thread_signals(&self) -> Arc<SpinLock<ThreadSignals>> {
        self.lock().thread_signals.clone()
    }
    pub fn exit_signal(&self) -> u32 {
        self.lock().exit_signal
    }
    pub fn files_shared(&self) -> bool {
        self.lock().files_shared
    }
    pub fn is_user(&self) -> bool {
        self.lock().user
    }

    /// Copy the current task's extended registers for a signal frame. Between
    /// switches the live registers are newer than the saved image, so write
    /// them back first (Linux `copy_fpstate_to_sigframe`).
    pub(crate) fn fpu_image(&self, out: &mut [u8]) -> usize {
        // Masks interrupts, so this CPU keeps the registers throughout.
        let task = self.lock();
        // SAFETY: the current task's registers are live on this CPU and only
        // this CPU touches its image.
        unsafe {
            match (&mut *task.fpu_state.get()).as_mut() {
                Some(state) => {
                    if fpu::save_current_full(state).is_err() {
                        return 0;
                    }
                    let bytes = state.bytes();
                    let count = bytes.len().min(out.len());
                    out[..count].copy_from_slice(&bytes[..count]);
                    count
                }
                None => 0,
            }
        }
    }

    /// Copy of the current task's extended registers for a clone child (Linux
    /// `fpu_clone`): MXCSR and the x87 control word survive fork.
    pub(crate) fn fork_fpu(&self) -> Option<fpu::State> {
        // Allocate before masking interrupts.
        let mut child = fpu::State::new().ok()?;
        let task = self.lock();
        // SAFETY: as in `fpu_image`.
        unsafe {
            let state = (&mut *task.fpu_state.get()).as_mut()?;
            fpu::save_current(state).ok()?;
            child.copy_from(state).ok()?;
        }
        Some(child)
    }

    /// Give the current task initial extended registers (signal handler entry).
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn reset_fpu(&self) {
        let task = self.lock();
        // SAFETY: as in `fpu_image`.
        unsafe {
            if let Some(state) = (&mut *task.fpu_state.get()).as_mut()
                && state.reset().is_ok()
            {
                let _ = fpu::restore_current(state);
            }
        }
    }

    pub(crate) fn fpu_size(&self) -> usize {
        let task = self.lock();
        // SAFETY: see `fpu_image`.
        unsafe {
            (&*task.fpu_state.get())
                .as_ref()
                .map(|state| state.bytes().len())
                .unwrap_or(0)
        }
    }

    /// Import and activate an image from `rt_sigreturn`.  IRQs are masked and
    /// this CPU exclusively owns the task.
    pub(crate) fn restore_fpu_image(&self, bytes: &[u8]) -> bool {
        let flags = arch::irq_save();
        let task = self.lock();
        // SAFETY: the caller runs with IRQs masked on the owning CPU.
        let result = unsafe {
            match (&mut *task.fpu_state.get()).as_mut() {
                Some(state) => state.import(bytes).is_ok() && fpu::restore_current(state).is_ok(),
                None => false,
            }
        };
        drop(task);
        arch::irq_restore(flags);
        result
    }
    pub fn stats(&self) -> TaskStats {
        let task = self.lock();
        TaskStats {
            rt_priority: task.rt_priority,
            policy: task.policy & !0x4000_0000,
            io_delay_us: task.io_delay_us,
            in_iowait: task.io_start.is_some(),
            tid: task.tid,
            tgid: task.tgid,
            ltid: task.ltid.load(Ordering::Relaxed),
            ppid: task.ppid.load(Ordering::Relaxed),
            pgid: task.pgid,
            sid: task.sid,
            user: task.user,
            exit_signal: task.exit_signal,
            nice: task.nice,
            start_ns: task.start_ns,
            state: task.state,
            cpu: task.on_cpu,
            affinity: task.affinity,
            runtime_ns: task.runtime_ns,
            run_delay_ns: task.run_delay_ns,
            timer_stats: task.timer_stats,
            wake_delay_ns: task.wake_delay_ns,
            max_wake_delay_ns: task.max_wake_delay_ns,
            wakeups: task.wakeups,
            minor_faults: task.minor_faults,
            major_faults: task.major_faults,
            user_ns: task.user_ns,
            system_ns: task.system_ns,
            switches: task.switches,
            voluntary_switches: task.voluntary_switches,
            involuntary_switches: task.involuntary_switches,
            migrations: task.migrations,
            exit_code: task.exit_code,
            creds: task.creds,
            comm: task.comm,
            pdeathsig: task.pdeathsig,
            child_subreaper: task.child_subreaper,
        }
    }
}
pub(super) const STACK_SIZE: usize = 64 * 1024;
const STACK_CANARY: u64 = 0x5350_4143_4553_544b;
static NEXT_TID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Blocked,
    Zombie,
    Dead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuMask([u64; 4]);
impl CpuMask {
    pub const fn all() -> Self {
        Self([u64::MAX; 4])
    }
    pub fn one(cpu: usize) -> Self {
        assert!(cpu < crate::smp::MAX_CPUS);
        let mut mask = Self([0; 4]);
        mask.0[cpu / 64] = 1 << (cpu % 64);
        mask
    }
    pub(crate) fn insert(&mut self, cpu: usize) {
        self.0[cpu / 64] |= 1 << (cpu % 64);
    }
    pub const fn empty() -> Self {
        Self([0; 4])
    }
    pub const fn from_words(words: [u64; 4]) -> Self {
        Self(words)
    }
    pub const fn words(self) -> [u64; 4] {
        self.0
    }
    pub fn is_empty(self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }
    pub fn with_cpu(mut self, cpu: usize) -> Self {
        assert!(cpu < crate::smp::MAX_CPUS);
        self.insert(cpu);
        self
    }
    pub(crate) fn cpus(self) -> impl Iterator<Item = usize> {
        self.0
            .into_iter()
            .enumerate()
            .flat_map(|(group, mut bits)| {
                core::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some(group * 64 + bit)
                })
            })
    }
    pub fn contains(self, cpu: usize) -> bool {
        cpu < 256 && self.0[cpu / 64] & (1 << (cpu % 64)) != 0
    }
}

/// The lock-wrapped task a `TaskRef` points to.
pub(crate) type TaskLock = SpinLock<Task>;

#[derive(Clone, Copy, Default)]
pub(crate) struct Usage {
    pub minor_faults: u64,
    pub major_faults: u64,
    pub user_ns: u64,
    pub system_ns: u64,
    peak_pages: usize,
    voluntary: u64,
    involuntary: u64,
}

impl Usage {
    pub fn merge(&mut self, other: Self) {
        self.minor_faults += other.minor_faults;
        self.major_faults += other.major_faults;
        self.user_ns += other.user_ns;
        self.system_ns += other.system_ns;
        self.peak_pages = self.peak_pages.max(other.peak_pages);
        self.voluntary += other.voluntary;
        self.involuntary += other.involuntary;
    }

    /// Linux LP64 struct rusage, with two timeval fields and RSS in KiB.
    pub fn linux_rusage(self) -> [u64; 18] {
        let mut ru = [0; 18];
        ru[0] = self.user_ns / 1_000_000_000;
        ru[1] = self.user_ns % 1_000_000_000 / 1000;
        ru[2] = self.system_ns / 1_000_000_000;
        ru[3] = self.system_ns % 1_000_000_000 / 1000;
        ru[4] = self.peak_pages as u64 * 4;
        ru[8] = self.minor_faults;
        ru[9] = self.major_faults;
        ru[16] = self.voluntary;
        ru[17] = self.involuntary;
        ru
    }
}

#[derive(Default)]
pub(crate) struct GroupUsage {
    exited: Usage,
    children: Usage,
    exits: u64,
}

impl Task {
    fn thread_usage(&self) -> Usage {
        Usage {
            minor_faults: self.minor_faults,
            major_faults: self.major_faults,
            user_ns: self.user_ns,
            system_ns: self.system_ns,
            peak_pages: 0,
            voluntary: self.voluntary_switches,
            involuntary: self.involuntary_switches,
        }
    }
}

impl TaskRef {
    pub(crate) fn record_peak(&self, pages: usize) {
        let group = self.lock().usage.clone();
        let mut usage = group.lock();
        usage.exited.peak_pages = usage.exited.peak_pages.max(pages);
    }

    pub(crate) fn child_usage(&self) -> Usage {
        self.lock().usage.lock().children
    }

    pub(crate) fn account_child(&self, child: Usage) {
        self.lock().usage.lock().children.merge(child);
    }

    pub(crate) fn thread_usage(&self) -> Usage {
        let mut usage = self.lock().thread_usage();
        if let Some(space) = self.address_space() {
            usage.peak_pages = space.lock().peak_resident_pages();
        }
        usage
    }

    pub(crate) fn process_usage(&self) -> Usage {
        let group = self.lock().usage.clone();
        loop {
            // Never acquire task locks under the group lock. Retry if a live
            // thread moved into the exited total while we sampled the group.
            let (mut usage, exits) = {
                let g = group.lock();
                (g.exited, g.exits)
            };
            for task in all() {
                let space = {
                    let t = task.lock();
                    if !Arc::ptr_eq(&t.usage, &group)
                        || matches!(t.state, TaskState::Zombie | TaskState::Dead)
                    {
                        continue;
                    }
                    usage.merge(t.thread_usage());
                    t.address_space()
                };
                if let Some(space) = space {
                    usage.peak_pages = usage.peak_pages.max(space.lock().peak_resident_pages());
                }
            }
            if group.lock().exits == exits {
                return usage;
            }
        }
    }

    pub(crate) fn wait_usage(&self, exited: bool) -> Usage {
        // A reapable group has no live threads, even if the leader exited first.
        let mut usage = if exited {
            self.lock().usage.lock().exited
        } else {
            self.process_usage()
        };
        usage.merge(self.child_usage());
        usage
    }
}

pub(crate) struct Task {
    charge: Option<super::resources::ThreadCharge>,
    ids: [Option<Arc<super::resources::Pid>>; 4],
    pub tid: u64,
    pub tgid: u64,
    pub ltid: AtomicU64,
    pub ppid: AtomicU64,
    pub uid_euid: AtomicU64,
    pub gid_egid: AtomicU64,
    pub tif_flags: AtomicU32,
    pub cur_syscall_nr: AtomicU64,
    pub cur_syscall_args: [AtomicU64; 6],
    pub user_position: [AtomicU64; 2],
    pub mm_root_phys: AtomicU64,
    pub pgid: u64,
    pub sid: u64,
    pub user: bool,
    pub exit_signal: u32,
    pub clear_child_tid: u64,
    pub sem_undo: Option<Arc<crate::ipc::sysv::Undo>>,
    pub rseq: Option<crate::syscall::rseq::Registration>,
    pub robust_list: u64,
    pub stop_signal: u32,
    pub stop_reported: bool,
    pub continue_pending: bool,
    pub files_shared: bool,
    pub nice: i32,
    pub io_context: Option<Arc<IoContext>>,
    pub start_ns: u64,
    pub(crate) state: TaskState,
    pub(crate) on_cpu: usize,
    pub(crate) affinity: CpuMask,
    pub runtime_ns: u64,
    pub run_delay_ns: u64,
    pub timer_stats: TimerStats,
    pub wake_delay_ns: u64,
    pub max_wake_delay_ns: u64,
    pub wakeups: u64,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub user_ns: u64,
    pub system_ns: u64,
    pub switches: u64,
    pub voluntary_switches: u64,
    pub involuntary_switches: u64,
    pub migrations: u64,
    pub exit_code: i32,
    pub creds: Credentials,
    pub groups: Vec<u32>,
    /// Linux `task_struct.comm`, including the trailing NUL slot.
    pub comm: [u8; 16],
    pub pdeathsig: u32,
    pub dumpable: u32,
    pub no_new_privs: bool,
    pub caps: super::cap::CapSet,
    pub ns_proxy: Arc<super::ns::NsProxy>,
    pub cgroup: Arc<crate::vfs::cgroup::CgroupNode>,
    pub child_subreaper: bool,
    /// Park state: `PARKED_NONE`, `PARKED_UNTIMED` (entity stored directly on
    /// `parked_entity`), or `PARKED_TIMED` (entity stored in `cpus[timer_cpu].queue.timers`).
    pub(crate) parked_state: u8,
    pub(crate) timer_cpu: usize,
    pub(crate) timer_deadline: i128,
    pub(crate) parked_entity: Option<super::Entity>,
    /// True while the outgoing CPU is still saving this task's context onto its stack.
    pub(crate) on_cpu_saving: AtomicBool,
    pub(crate) wake_q_next: AtomicPtr<TaskLock>,
    /// A wakeup that arrived before the task parked; consumed by `park`.
    pub wake_token: bool,
    pub in_softirq: bool,
    pub(super) psi_flags: u8,
    pub(super) stalling: bool,
    pub io_wait: bool,
    pub io_start: Option<u64>,
    pub io_delay_us: u64,
    /// Linux `vfork_done`: completed when this vfork child execs or exits.
    pub vfork_done: Option<Arc<super::Completion>>,
    /// Active user syscall trap frame pointer on this task's kernel stack,
    /// tracked per-task so cross-CPU migration mid-syscall stays sound.
    pub(crate) syscall_frame: usize,
    pub(crate) context: UnsafeCell<arch::Context>,
    pub(crate) fpu_state: UnsafeCell<Option<fpu::State>>,
    pub(crate) entry: Option<Entry>,
    pub(crate) stack: Option<KernelStack>,
    pub(crate) address_space: Option<Arc<Mutex<crate::user::UserAddressSpace>>>,
    pub(crate) fd_table: crate::vfs::SharedFdTable,
    pub(crate) fs: Arc<SpinLock<FsContext>>,
    pub(crate) mount_ns: crate::vfs::SharedMountNamespace,
    pub(crate) policy: u32,
    pub(crate) rt_priority: u32,
    pub(crate) rt_tail: bool,
    pub(crate) rt_next: Option<super::Entity>,
    pub(crate) rt_lane: usize,
    pub(crate) queue_key: super::rbtree::Key,
    pub(crate) sleep_group: Option<Arc<crate::vfs::cgroup::CgroupNode>>,
    pub(crate) rr_left: u64,
    pub(crate) requested_ns: u64,
    pub(crate) queued_us: Option<u64>,
    pub(crate) timer_tick_us: Option<(u64, u64)>,
    pub(crate) waking_us: Option<u64>,
    pub(crate) landlock: Option<Arc<crate::syscall::landlock::Domain>>,
    pub(crate) seccomp: crate::seccomp::Seccomp,
    pub(crate) usage: Arc<SpinLock<GroupUsage>>,
    pub(crate) oom: Arc<SpinLock<OomPolicy>>,
    pub(crate) signals: Arc<SignalState>,
    pub(crate) thread_signals: Arc<SpinLock<ThreadSignals>>,
}

/// A task's kernel stack: `STACK_SIZE` bytes mapped in the kernel VMM slot
/// directly above an unmapped guard page. Overflowing it faults on the guard
/// page (a double fault, reported with CR2) instead of silently overwriting
/// a neighbouring allocation such as another task's saved user registers;
/// Linux's CONFIG_VMAP_STACK does the same.
pub(crate) struct KernelStack {
    base: *mut u8,
}
// SAFETY: stacks move only as inactive owned allocations; switch handoff keeps
// the source runqueue locked until the outgoing stack is no longer executing.
unsafe impl Send for KernelStack {}

const STACK_PAGES: usize = STACK_SIZE / crate::mm::pmm::PAGE_SIZE as usize;
/// Stacks of exited tasks, still mapped, reused as they are (like Linux's
/// per-CPU cache of vmapped stacks). Reusing a mapping needs no TLB work;
/// past this many, a stack is unmapped and its address range retired, so a
/// translation another CPU might still cache can never name a new frame.
const STACK_CACHE_LIMIT: usize = 64;
static STACK_CACHE: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());

impl KernelStack {
    fn new() -> Result<Self, &'static str> {
        use crate::mm::{pmm, vmm};
        let page = pmm::PAGE_SIZE;
        let base = match STACK_CACHE.lock().pop() {
            Some(base) => base,
            None => {
                // One unmapped guard page below the stack.
                let base = vmm::reserve(STACK_PAGES + 1)
                    .map_err(|_| "kernel stack address space exhausted")?
                    .base()
                    + page;
                for index in 0..STACK_PAGES {
                    let mapped =
                        pmm::alloc(1)
                            .ok_or(vmm::MapError::OutOfMemory)
                            .and_then(|frame| {
                                vmm::map_kernel_new(
                                    base + index as u64 * page,
                                    frame,
                                    1,
                                    crate::arch::paging::KernelProt::ReadWrite,
                                )
                                .inspect_err(|_| {
                                    let _ = pmm::free(frame, 1);
                                })
                            });
                    if mapped.is_err() {
                        if index > 0 {
                            // Frees the frames mapped so far.
                            let _ = vmm::unmap(base, index);
                        }
                        return Err("kernel stack allocation failed");
                    }
                }
                base
            }
        };
        let base = base as *mut u8;
        // SAFETY: the bottom word is reserved exclusively for overflow checking.
        unsafe {
            (base as *mut u64).write(STACK_CANARY);
        }
        Ok(Self { base })
    }
    pub(crate) fn top(&self) -> usize {
        self.base as usize + STACK_SIZE
    }
    pub fn check(&self) {
        // SAFETY: allocation remains owned until the task is retired off-stack.
        assert_eq!(
            unsafe { (self.base as *const u64).read() },
            STACK_CANARY,
            "kernel stack overflow"
        );
    }
}
impl Drop for KernelStack {
    fn drop(&mut self) {
        self.check();
        // Retirement runs on another stack.
        let base = self.base as u64;
        let mut cache = STACK_CACHE.lock();
        if cache.len() < STACK_CACHE_LIMIT {
            cache.push(base);
            return;
        }
        drop(cache);
        let _ = crate::mm::vmm::unmap(base, STACK_PAGES);
    }
}

impl Task {
    pub fn cpu(&self) -> usize {
        self.on_cpu
    }
    pub fn kernel_stack_top(&self) -> Option<usize> {
        self.stack.as_ref().map(|s| s.top())
    }
    pub fn set_address_space(&mut self, space: Arc<Mutex<crate::user::UserAddressSpace>>) {
        let root = space.lock().root_physical();
        self.address_space = Some(space);
        self.mm_root_phys.store(root, Ordering::Release);
    }
    pub fn replace_address_space(
        &mut self,
        space: Option<Arc<Mutex<crate::user::UserAddressSpace>>>,
    ) {
        let root = space.as_ref().map_or(0, |s| s.lock().root_physical());
        self.address_space = space;
        self.mm_root_phys.store(root, Ordering::Release);
    }
    pub fn take_address_space(&mut self) -> Option<Arc<Mutex<crate::user::UserAddressSpace>>> {
        self.mm_root_phys.store(0, Ordering::Release);
        self.address_space.take()
    }
    pub fn address_space(&self) -> Option<Arc<Mutex<crate::user::UserAddressSpace>>> {
        self.address_space.clone()
    }
    pub(crate) fn become_zombie(&mut self, code: i32) {
        let mut group = self.usage.lock();
        group.exited.merge(self.thread_usage());
        group.exits += 1;
        self.state = TaskState::Zombie;
        self.exit_code = code;
    }
    pub(crate) fn create(
        entry: Option<Entry>,
        cpu: usize,
        affinity: CpuMask,
    ) -> Result<TaskRef, &'static str> {
        Self::create_with_fds(entry, cpu, affinity, None)
    }
    pub(crate) fn create_with_fds(
        entry: Option<Entry>,
        cpu: usize,
        affinity: CpuMask,
        fd_table: Option<crate::vfs::SharedFdTable>,
    ) -> Result<TaskRef, &'static str> {
        let idle = entry.is_none();
        let stack = if idle {
            None
        } else {
            Some(KernelStack::new()?)
        };
        let fpu_state = match fpu::State::new() {
            Ok(state) => Some(state),
            Err(fpu::Error::Unsupported) => None,
            Err(_) => return Err("task FPU allocation failed"),
        };
        let mut context = arch::Context::new();
        if let Some(stack) = &stack {
            // SAFETY: the exclusively owned stack is aligned and the no-argument
            // trampoline obtains its closure from this CPU's current task.
            unsafe {
                arch::context_init(&mut context, stack.top(), task_entry as *const () as usize);
            }
        }
        let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
        let start_ns = crate::time::uptime_micros().saturating_mul(1000);
        let (charge, id) = if idle {
            (None, None)
        } else {
            let r = super::resources::kernel_thread().map_err(|_| "kernel thread limit")?;
            (Some(r.charge), Some(r.id))
        };
        let pid = id.as_ref().map_or(0, |p| p.number);
        let result = TaskRef(Arc::new(SpinLock::new(Self {
            tid,
            charge,
            ids: [id, None, None, None],
            tgid: pid,
            ltid: AtomicU64::new(pid),
            ppid: AtomicU64::new(0),
            uid_euid: AtomicU64::new(0),
            gid_egid: AtomicU64::new(0),
            tif_flags: AtomicU32::new(0),
            cur_syscall_nr: AtomicU64::new(u64::MAX),
            cur_syscall_args: [const { AtomicU64::new(0) }; 6],
            user_position: [const { AtomicU64::new(0) }; 2],
            mm_root_phys: AtomicU64::new(0),
            pgid: 0,
            sid: 0,
            user: false,
            exit_signal: 0,
            clear_child_tid: 0,
            sem_undo: None,
            rseq: None,
            robust_list: 0,
            stop_signal: 0,
            stop_reported: false,
            continue_pending: false,
            files_shared: false,
            nice: 0,
            io_context: None,
            start_ns,
            state: TaskState::Ready,
            on_cpu: cpu,
            affinity,
            runtime_ns: 0,
            run_delay_ns: 0,
            timer_tick_us: None,
            timer_stats: TimerStats::default(),
            wake_delay_ns: 0,
            max_wake_delay_ns: 0,
            wakeups: 0,
            queued_us: None,
            waking_us: None,
            minor_faults: 0,
            major_faults: 0,
            user_ns: 0,
            system_ns: 0,
            switches: 0,
            voluntary_switches: 0,
            involuntary_switches: 0,
            migrations: 0,
            exit_code: 0,
            creds: Credentials::default(),
            groups: Vec::new(),
            comm: [0; 16],
            pdeathsig: 0,
            dumpable: 1,
            no_new_privs: false,
            caps: super::cap::CapSet::root(),
            ns_proxy: super::ns::init_ns_proxy(),
            cgroup: crate::vfs::cgroup::root_cgroup(),
            child_subreaper: false,
            parked_state: PARKED_NONE,
            timer_cpu: 0,
            timer_deadline: 0,
            parked_entity: None,
            on_cpu_saving: AtomicBool::new(false),
            wake_q_next: AtomicPtr::new(core::ptr::null_mut()),
            wake_token: false,
            in_softirq: false,
            psi_flags: 0,
            stalling: false,
            io_wait: false,
            io_start: None,
            io_delay_us: 0,
            vfork_done: None,
            syscall_frame: 0,
            context: UnsafeCell::new(context),
            fpu_state: UnsafeCell::new(fpu_state),
            entry,
            stack,
            address_space: None,
            fd_table: fd_table.unwrap_or_else(|| {
                Arc::new(crate::sync::RwLock::new(
                    crate::vfs::FileDescriptorTable::new_with_stdio(),
                ))
            }),
            fs: crate::vfs::kernel_fs(),
            mount_ns: crate::vfs::init_mount_namespace(),
            policy: 0,
            rt_priority: 0,
            rt_tail: true,
            rt_next: None,
            rt_lane: 0,
            queue_key: (0, 0),
            sleep_group: None,
            rr_left: super::RR_NS,
            requested_ns: 0,
            landlock: None,
            seccomp: crate::seccomp::Seccomp::Disabled,
            usage: Arc::new(SpinLock::new(GroupUsage::default())),
            oom: Arc::new(SpinLock::new(OomPolicy::default())),
            signals: Arc::new(SignalState::new()),
            thread_signals: Arc::new(SpinLock::new(ThreadSignals::new())),
        })));
        let tid = result.stats().tid;
        let mut tasks = TASKS.lock();
        tasks.retain(|(_, w)| w.strong_count() != 0);
        tasks.push((tid, Arc::downgrade(&result.0)));
        Ok(result)
    }

    /// Create a Linux user task with identity, shared resources and address
    /// space installed before the task can run on another CPU.
    pub(crate) fn create_user(
        entry: Entry,
        cpu: usize,
        affinity: CpuMask,
        spec: UserTaskSpec,
    ) -> Result<TaskRef, &'static str> {
        let stack = Some(KernelStack::new()?);
        let fpu_state = match spec.fpu.map_or_else(fpu::State::new, Ok) {
            Ok(state) => Some(state),
            Err(fpu::Error::Unsupported) => None,
            Err(_) => return Err("task FPU allocation failed"),
        };
        let mut context = arch::Context::new();
        if let Some(stack) = &stack {
            // SAFETY: exclusive stack, entry trampoline obtains the closure
            // from this CPU's current task.
            unsafe {
                arch::context_init(&mut context, stack.top(), task_entry as *const () as usize);
            }
        }
        let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
        let start_ns = crate::time::uptime_micros().saturating_mul(1000);
        spec.cgroup.register_tgid(spec.tgid);
        let init_tif = if spec.seccomp.mode() == 0 {
            0
        } else {
            TIF_SECCOMP
        };
        let init_uid_euid = u64::from(spec.creds.uid) | (u64::from(spec.creds.euid) << 32);
        let init_gid_egid = u64::from(spec.creds.gid) | (u64::from(spec.creds.egid) << 32);
        let init_root = spec.address_space.lock().root_physical();
        let result = TaskRef(Arc::new(SpinLock::new(Self {
            tid,
            charge: Some(spec.reservation.charge),
            ids: [
                Some(spec.reservation.id),
                super::resources::lookup(spec.tgid),
                super::resources::lookup(spec.pgid),
                super::resources::lookup(spec.sid),
            ],
            tgid: spec.tgid,
            ltid: AtomicU64::new(spec.ltid),
            ppid: AtomicU64::new(spec.ppid),
            uid_euid: AtomicU64::new(init_uid_euid),
            gid_egid: AtomicU64::new(init_gid_egid),
            tif_flags: AtomicU32::new(init_tif),
            cur_syscall_nr: AtomicU64::new(u64::MAX),
            cur_syscall_args: [const { AtomicU64::new(0) }; 6],
            user_position: [const { AtomicU64::new(0) }; 2],
            mm_root_phys: AtomicU64::new(init_root),
            pgid: spec.pgid,
            sid: spec.sid,
            user: true,
            exit_signal: spec.exit_signal,
            clear_child_tid: spec.clear_child_tid,
            sem_undo: Some(spec.sem_undo),
            rseq: None,
            robust_list: 0,
            stop_signal: 0,
            stop_reported: false,
            continue_pending: false,
            files_shared: spec.files_shared,
            nice: spec.nice,
            io_context: spec.io_context,
            start_ns,
            state: TaskState::Ready,
            on_cpu: cpu,
            affinity,
            runtime_ns: 0,
            run_delay_ns: 0,
            timer_tick_us: None,
            timer_stats: TimerStats::default(),
            wake_delay_ns: 0,
            max_wake_delay_ns: 0,
            wakeups: 0,
            queued_us: None,
            waking_us: None,
            minor_faults: 0,
            major_faults: 0,
            user_ns: 0,
            system_ns: 0,
            switches: 0,
            voluntary_switches: 0,
            involuntary_switches: 0,
            migrations: 0,
            exit_code: 0,
            creds: spec.creds,
            groups: spec.groups,
            comm: spec.comm,
            pdeathsig: 0,
            dumpable: spec.dumpable,
            no_new_privs: spec.no_new_privs,
            caps: spec.caps,
            ns_proxy: spec.ns_proxy,
            cgroup: spec.cgroup,
            child_subreaper: false,
            parked_state: PARKED_NONE,
            timer_cpu: 0,
            timer_deadline: 0,
            parked_entity: None,
            on_cpu_saving: AtomicBool::new(false),
            wake_q_next: AtomicPtr::new(core::ptr::null_mut()),
            wake_token: false,
            in_softirq: false,
            psi_flags: 0,
            stalling: false,
            io_wait: false,
            io_start: None,
            io_delay_us: 0,
            vfork_done: spec.vfork_done,
            syscall_frame: 0,
            context: UnsafeCell::new(context),
            fpu_state: UnsafeCell::new(fpu_state),
            entry: Some(entry),
            stack,
            address_space: Some(spec.address_space),
            fd_table: spec.fd_table,
            fs: spec.fs,
            mount_ns: spec.mount_ns,
            policy: spec.policy,
            rt_priority: spec.rt_priority,
            rt_tail: true,
            rt_next: None,
            rt_lane: 0,
            queue_key: (0, 0),
            sleep_group: None,
            rr_left: super::RR_NS,
            requested_ns: spec.requested_ns,
            landlock: spec.landlock,
            seccomp: spec.seccomp,
            usage: spec.usage,
            oom: spec.oom,
            signals: spec.signals,
            thread_signals: spec.thread_signals,
        })));
        let tid = result.stats().tid;
        let mut tasks = TASKS.lock();
        tasks.retain(|(_, w)| w.strong_count() != 0);
        tasks.push((tid, Arc::downgrade(&result.0)));
        Ok(result)
    }
}

impl Task {
    pub(crate) fn set_group(&mut self, pgid: u64, sid: u64) {
        self.ids[2] = super::resources::lookup(pgid);
        self.ids[3] = super::resources::lookup(sid);
        self.pgid = pgid;
        self.sid = sid;
    }
    pub(crate) fn assume_leader(&mut self) {
        self.ltid.store(self.tgid, Ordering::Release);
        self.ids[0] = self.ids[1].clone();
    }
}
pub(crate) struct UserTaskSpec {
    pub reservation: super::resources::Reservation,
    pub sem_undo: Arc<crate::ipc::sysv::Undo>,
    pub tgid: u64,
    pub ltid: u64,
    pub ppid: u64,
    pub pgid: u64,
    pub sid: u64,
    pub exit_signal: u32,
    pub clear_child_tid: u64,
    pub nice: i32,
    pub io_context: Option<Arc<IoContext>>,
    pub creds: Credentials,
    pub groups: Vec<u32>,
    pub comm: [u8; 16],
    pub no_new_privs: bool,
    pub dumpable: u32,
    pub caps: super::cap::CapSet,
    pub ns_proxy: Arc<super::ns::NsProxy>,
    pub cgroup: Arc<crate::vfs::cgroup::CgroupNode>,
    pub fd_table: crate::vfs::SharedFdTable,
    pub files_shared: bool,
    pub fs: Arc<SpinLock<FsContext>>,
    pub mount_ns: crate::vfs::SharedMountNamespace,
    pub policy: u32,
    pub rt_priority: u32,
    pub requested_ns: u64,
    pub landlock: Option<Arc<crate::syscall::landlock::Domain>>,
    pub seccomp: crate::seccomp::Seccomp,
    pub usage: Arc<SpinLock<GroupUsage>>,
    pub oom: Arc<SpinLock<OomPolicy>>,
    pub signals: Arc<SignalState>,
    pub thread_signals: Arc<SpinLock<ThreadSignals>>,
    pub address_space: Arc<Mutex<crate::user::UserAddressSpace>>,
    /// Extended registers inherited from the parent; `None` starts clean.
    pub fpu: Option<fpu::State>,
    /// Set for CLONE_VFORK children before they can run.
    pub vfork_done: Option<Arc<super::Completion>>,
}
/// A task's first code: a monomorphized runner and its boxed closure.
///
/// Calling a `Box<dyn FnOnce()>` frees the box only after the closure
/// returns, and user-mode entry closures never return, so every fork leaked
/// its closure allocation. The runner instead moves the closure onto the
/// stack, which frees the box, before calling it.
pub(crate) struct Entry {
    run: unsafe fn(*mut ()),
    closure: *mut (),
}

// SAFETY: built only from `Send` closures and run exactly once by the task.
unsafe impl Send for Entry {}

impl Entry {
    pub(crate) fn new<F: FnOnce() + Send + 'static>(closure: F) -> Self {
        unsafe fn run<F: FnOnce()>(closure: *mut ()) {
            // SAFETY: `closure` came from Box::into_raw::<F> in `new` and is
            // consumed once; the box is freed at the end of this statement.
            let closure: F = *unsafe { Box::from_raw(closure.cast::<F>()) };
            closure();
        }
        Self {
            run: run::<F>,
            closure: Box::into_raw(Box::new(closure)).cast(),
        }
    }

    fn call(self) {
        // SAFETY: `run` matches the type `closure` was created from.
        unsafe { (self.run)(self.closure) }
    }
}

extern "C" fn task_entry() -> ! {
    super::finish_switch();
    let entry = super::current()
        .expect("task entry without current task")
        .lock()
        .entry
        .take()
        .expect("task entered twice");
    arch::enable_interrupts();
    entry.call();
    super::exit(0)
}

/// Only include completed timer activations, excluding early signal or I/O wakes.
#[derive(Default, Clone, Copy, Debug)]
pub struct TimerStats {
    pub count: u64,
    pub late_us: u64,
    pub dispatch_us: u64,
    pub schedule_us: u64,
}
impl TimerStats {
    pub(super) fn record(&mut self, deadline: u64, tick: u64, wake: u64, run: u64) {
        self.count += 1;
        self.late_us += tick.saturating_sub(deadline);
        self.dispatch_us += wake.saturating_sub(tick);
        self.schedule_us += run.saturating_sub(wake);
    }
}

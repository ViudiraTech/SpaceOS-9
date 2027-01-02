/*
 *       src/vfs/procfs.rs
 *       Identity-bound process views and per-open telemetry snapshots
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
use super::{
    DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError,
    tree::{self, Snapshot},
};
use crate::{
    block, boot, cpuid, mm,
    sched::{
        self, TaskState, TaskWeak,
        ns::{gid_to_user, uid_to_user},
    },
    sync::Mutex,
    time,
};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::{
    fmt::Write,
    sync::atomic::{AtomicU32, Ordering},
};
const SYSTEM: &[&str] = &[
    "bootlog",
    "sched_trace",
    "cpuinfo",
    "meminfo",
    "swaps",
    "uptime",
    "version",
    "mounts",
    "filesystems",
    "devices",
    "partitions",
    "diskstats",
    "cmdline",
    "stat",
    "loadavg",
    "sysrq-trigger",
    #[cfg(feature = "kallsyms")]
    "kallsyms",
    #[cfg(feature = "modules")]
    "modules",
    #[cfg(feature = "sound")]
    "asound",
];
const PROCESS: &[&str] = &[
    "status",
    "stat",
    "statm",
    "schedstat",
    "sched",
    "syscall",
    "comm",
    "cmdline",
    "environ",
    "maps",
    "mem",
    "auxv",
    "cwd",
    "exe",
    "root",
    "fd",
    "fdinfo",
    "task",
    "mounts",
    "mountinfo",
    "cgroup",
    "ns",
    "uid_map",
    "gid_map",
    "setgroups",
    "oom_score",
    "oom_score_adj",
    "loginuid",
    "sessionid",
    "limits",
];
const NS_ENTRIES: &[&str] = &[
    "mnt",
    "uts",
    "ipc",
    "net",
    "pid",
    "pid_for_children",
    "user",
    "cgroup",
];
const SYS_FS: &[&str] = &[
    "dentry-state",
    "inode-nr",
    "inode-state",
    "file-max",
    "file-nr",
    "nr_open",
    "overflowuid",
    "overflowgid",
];
const SYS_FS_INOTIFY: &[&str] = &[
    "max_user_instances",
    "max_user_watches",
    "max_queued_events",
];
const SYS_KERNEL: &[&str] = &[
    "osrelease",
    "ostype",
    "hostname",
    "domainname",
    "cap_last_cap",
    "pid_max",
    "threads-max",
    "ngroups_max",
    "overflowuid",
    "overflowgid",
    "tainted",
    "printk",
    "printk_devkmsg",
    "core_pattern",
    "unprivileged_userns_clone",
    "unprivileged_bpf_disabled",
    "sched_rt_period_us",
    "sched_rt_runtime_us",
];
fn kernel_control_enabled(name: &str) -> bool {
    !matches!(name, "sched_rt_period_us" | "sched_rt_runtime_us") || sched::rt_enabled()
}
const SYS_KERNEL_RANDOM: &[&str] = &["boot_id", "uuid", "poolsize", "entropy_avail"];
const SYS_VM: &[&str] = &[
    "overcommit_memory",
    "overcommit_ratio",
    "overcommit_kbytes",
    "admin_reserve_kbytes",
    "user_reserve_kbytes",
];
static BOOT_ID: crate::sync::SpinLock<Option<String>> = crate::sync::SpinLock::new(None);
fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    crate::random::get_random_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}
fn boot_id() -> String {
    let mut guard = BOOT_ID.lock();
    if let Some(id) = guard.as_ref() {
        return id.clone();
    }
    let id = uuid_v4();
    *guard = Some(id.clone());
    id
}

pub(crate) struct IntControl {
    name: &'static str,
    value: AtomicU32,
    min: u32,
    max: u32,
}
impl IntControl {
    pub(crate) const fn new(name: &'static str, value: u32, min: u32, max: u32) -> Self {
        Self {
            name,
            value: AtomicU32::new(value),
            min,
            max,
        }
    }
    pub(crate) fn get(&self) -> u32 {
        self.value.load(Ordering::Relaxed)
    }
    pub(crate) fn store(&self, n: u32) {
        self.value.store(n, Ordering::Release);
    }
    pub(crate) fn set(&self, bytes: &[u8]) -> Result<usize, VfsError> {
        let n = core::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|v| (self.min..=self.max).contains(v))
            .ok_or(VfsError::InvalidArgument)?;
        self.value.store(n, Ordering::Relaxed);
        Ok(bytes.len())
    }
}
pub(crate) static MAX_USER_INSTANCES: IntControl =
    IntControl::new("max_user_instances", 1024, 0, i32::MAX as u32);
pub(crate) static MAX_USER_WATCHES: IntControl =
    IntControl::new("max_user_watches", 524288, 0, i32::MAX as u32);
pub(crate) static MAX_QUEUED_EVENTS: IntControl =
    IntControl::new("max_queued_events", 16384, 0, i32::MAX as u32);
pub(crate) static MAX_MAP_COUNT: IntControl =
    IntControl::new("max_map_count", 65530, 0, i32::MAX as u32);
pub(crate) static KEEPALIVE_TIME: IntControl =
    IntControl::new("tcp_keepalive_time", 7200, 1, i32::MAX as u32);
pub(crate) static SUID_DUMPABLE: IntControl = IntControl::new("suid_dumpable", 0, 0, 2);
pub(crate) static HARDLINKS: IntControl = IntControl::new("protected_hardlinks", 0, 0, 1);
pub(crate) static SYMLINKS: IntControl = IntControl::new("protected_symlinks", 0, 0, 1);
pub(crate) static REGULAR: IntControl = IntControl::new("protected_regular", 0, 0, 2);
pub(crate) static FIFOS: IntControl = IntControl::new("protected_fifos", 0, 0, 2);
pub(crate) static CORE_PIPE_LIMIT: IntControl =
    IntControl::new("core_pipe_limit", 0, 0, i32::MAX as u32);
pub(crate) static CORE_USES_PID: IntControl = IntControl::new("core_uses_pid", 0, 0, 1);

enum View {
    Control(&'static IntControl),
    IpConf(u32),
    IpSetting(u32, usize),
    Root(u8),
    Pressure,
    Stall(usize),
    Sys,
    SysKernel,
    SysKernelFile(String),
    SysKernelRandom,
    SysKernelRandomFile(String),
    SysFs,
    SysFsFile(String),
    SysFsInotify,
    SysFsInotifyFile(String),
    SysVm,
    SysVmFile(String),
    SysNet(u8),
    SysNetForward(bool),
    UnixQueueLimit,
    Process(TaskWeak),
    NsDir(TaskWeak),
    Tasks(TaskWeak),
    Fds(TaskWeak, bool),
    File(Option<TaskWeak>, String),
    Link(Option<TaskWeak>, String),
}
impl View {
    fn controls(&self) -> &'static [&'static IntControl] {
        match self {
            Self::SysVm => {
                static CONTROLS: &[&IntControl] = &[&MAX_MAP_COUNT];
                CONTROLS
            }
            Self::SysFs => {
                static CONTROLS: &[&IntControl] =
                    &[&SUID_DUMPABLE, &HARDLINKS, &SYMLINKS, &REGULAR, &FIFOS];
                CONTROLS
            }
            Self::SysKernel => {
                static CONTROLS: &[&IntControl] = &[
                    &CORE_PIPE_LIMIT,
                    &CORE_USES_PID,
                    &DMESG_RESTRICT,
                    #[cfg(feature = "kallsyms")]
                    &KPTR_RESTRICT,
                ];
                CONTROLS
            }
            Self::SysNet(1) => {
                static CONTROLS: &[&IntControl] = &[&KEEPALIVE_TIME];
                CONTROLS
            }
            _ => &[],
        }
    }
}
struct Node {
    thread_view: bool,
    pid_ns: Arc<sched::ns::PidNamespace>,
    id: u64,
    view: View,
}
// Linux fs/proc/base.c: PROC_NUMBUF includes space for a terminating NUL.
fn parse_oom_adjustment(bytes: &[u8]) -> Result<(i16, usize), VfsError> {
    let count = bytes.len().min(12);
    let field = bytes[..count].split(|&b| b == 0).next().unwrap_or_default();
    let text = core::str::from_utf8(field.trim_ascii()).map_err(|_| VfsError::InvalidArgument)?;
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (digits, radix) = if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        (hex, 16)
    } else if unsigned.starts_with('0') {
        (unsigned, 8)
    } else {
        (unsigned, 10)
    };
    if digits.starts_with(['+', '-']) {
        return Err(VfsError::InvalidArgument);
    }
    let magnitude = i64::from_str_radix(digits, radix).map_err(|_| VfsError::InvalidArgument)?;
    let value = if text.starts_with('-') {
        -magnitude
    } else {
        magnitude
    };
    let value = i32::try_from(value).map_err(|_| VfsError::Range)?;
    if !(-1000..=1000).contains(&value) {
        return Err(VfsError::InvalidArgument);
    }
    Ok((value as i16, count))
}

impl Node {
    fn make(&self, view: View, id: u64) -> Arc<dyn Inode> {
        Arc::new(Self {
            thread_view: self.thread_view || matches!(self.view, View::Tasks(_)),
            id,
            view,
            pid_ns: self.pid_ns.clone(),
        })
    }
    fn task(w: &TaskWeak) -> Result<crate::sched::TaskRef, VfsError> {
        w.upgrade().ok_or(VfsError::NotFound)
    }
    /// The process whose directory this is, or is in.
    fn process(&self) -> Option<&TaskWeak> {
        match &self.view {
            View::Process(w) | View::NsDir(w) | View::Tasks(w) | View::Fds(w, _) => Some(w),
            View::File(w, _) | View::Link(w, _) => w.as_ref(),
            _ => None,
        }
    }
    /// Links and memory of a process are for those who may inspect it
    /// (Linux `proc_fd_access_allowed` and `proc_mem_open`).
    fn check_inspect(task: &crate::sched::TaskRef) -> Result<(), VfsError> {
        if super::permission::may_inspect(task) {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }
    fn bytes(&self) -> Result<Vec<u8>, VfsError> {
        sched::sync_accounting();
        match &self.view {
            View::File(Some(w), name) => {
                let task = Self::task(w)?;
                if matches!(name.as_str(), "maps" | "environ" | "auxv" | "syscall") {
                    Self::check_inspect(&task)?;
                }
                let stats = task.stats();
                let files = task.files();
                // Linux `signal->nr_threads`: live threads of the thread group.
                let threads = crate::sched::tasks()
                    .iter()
                    .filter(|t| {
                        let s = t.stats();
                        s.user == stats.user
                            && s.tgid == stats.tgid
                            && !matches!(s.state, TaskState::Zombie | TaskState::Dead)
                    })
                    .count()
                    .max(1);
                let space = task.address_space();
                // Filesystem metadata may sleep, so collect it before locking.
                let map_entries = match space.as_ref() {
                    Some(space) if name == "maps" => {
                        crate::user::UserAddressSpace::map_entries(space)
                    }
                    _ => alloc::vec::Vec::new(),
                };
                // process_usage may lock the mm to sample peak RSS.
                let usage =
                    (name == "stat" && !self.thread_view && stats.ltid == stats.tgid && stats.user)
                        .then(|| task.process_usage());
                let inspect = name == "stat" && super::permission::may_inspect(&task);
                let space = space.as_ref().map(|s| s.lock());
                let image = space.as_ref().and_then(|s| s.image.as_ref());
                let comm_len = stats
                    .comm
                    .iter()
                    .position(|&byte| byte == 0)
                    .unwrap_or(stats.comm.len());
                let comm = String::from_utf8_lossy(&stats.comm[..comm_len]).into_owned();
                let taskname = if comm.is_empty() {
                    String::from(
                        image
                            .map(|i| i.executable.rsplit('/').next().unwrap_or("process"))
                            .unwrap_or("kthread"),
                    )
                } else {
                    comm
                };
                let state = match stats.state {
                    TaskState::Running | TaskState::Ready => "R",
                    TaskState::Blocked if stats.in_iowait => "D",
                    TaskState::Blocked => "S",
                    TaskState::Zombie => "Z",
                    TaskState::Dead => "Z",
                };
                let virtual_pages = space.as_ref().map_or(0, |s| s.virtual_pages());
                let pages = space.as_ref().map(|s| s.resident_pages()).unwrap_or(0);
                let text = match name.as_str() {
                    "cmdline" | "environ" => {
                        let (Some(mm), Some(img)) = (space.as_ref(), image) else {
                            return Ok(Vec::new());
                        };
                        let (addr, len) = if name == "cmdline" {
                            (img.arg_start, img.argv.len())
                        } else {
                            (img.env_start, img.environ.len())
                        };
                        let mut bytes = alloc::vec![0; len];
                        if len != 0 {
                            mm.read_bytes(addr, &mut bytes)?;
                        }
                        // setproctitle can extend argv[0] into the environment.
                        if name == "cmdline" && bytes.last().is_some_and(|b| *b != 0) {
                            let n = (len + img.environ.len()).min(4096);
                            bytes.resize(n, 0);
                            mm.read_bytes(addr, &mut bytes)?;
                            if let Some(i) = bytes.iter().position(|b| *b == 0) {
                                bytes.truncate(i + 1);
                            }
                        }
                        return Ok(bytes);
                    }
                    "auxv" => return Ok(image.map(|i| i.auxv.clone()).unwrap_or_default()),
                    "comm" => format!("{}\n", taskname),
                    "syscall" => {
                        let [sp, pc] = task.user_position();
                        match task.cur_syscall() {
                            _ if stats.state == TaskState::Running => String::from("running\n"),
                            Some((nr, [a, b, c, d, e, f])) => format!(
                                "{nr} {a:#x} {b:#x} {c:#x} {d:#x} {e:#x} {f:#x} {sp:#x} {pc:#x}\n"
                            ),
                            None => format!("-1 {sp:#x} {pc:#x}\n"),
                        }
                    }
                    "status" => {
                        let creds = task.credentials();
                        let groups = task.groups();
                        let groups_str = groups
                            .iter()
                            .map(|g| format!("{}", gid_to_user(*g)))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let caps_str = task.caps().format_proc_status();
                        let nnp = u8::from(task.no_new_privs());
                        let seccomp = task.seccomp();
                        // Linux fs/proc/array.c task_sig(): thread-private and
                        // shared pending sets, the blocked mask, and the
                        // ignored/caught dispositions as 16-digit hex masks.
                        let (sig_pending, sig_blocked) = {
                            let thread = task.thread_signals();
                            let thread = thread.lock();
                            (thread.pending_mask(), thread.blocked)
                        };
                        let signals = task.signals();
                        let shared_pending = signals.shared_pending_mask();
                        let (sig_ignored, sig_caught) = signals.disposition_masks();
                        let active = &task.ns_proxy().pid;
                        let mut ids = String::new();
                        for (key, id) in [
                            ("NStgid", stats.tgid),
                            ("NSpid", stats.ltid),
                            ("NSpgid", stats.pgid),
                            ("NSsid", stats.sid),
                        ] {
                            let _ = writeln!(ids, "{key}:\t{}", self.pid_ns.numbers(active, id));
                        }
                        format!(
                            "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nGroups:\t{}\n{ids}VmSize:\t{} kB\nVmRSS:\t{} kB\nVmLck:\t{} kB\nThreads:\t{}\nSigPnd:\t{:016x}\nShdPnd:\t{:016x}\nSigBlk:\t{:016x}\nSigIgn:\t{:016x}\nSigCgt:\t{:016x}\n{}NoNewPrivs:\t{}\nSeccomp:\t{}\nSeccomp_filters:\t{}\nvoluntary_ctxt_switches:\t{}\nnonvoluntary_ctxt_switches:\t{}\n",
                            taskname,
                            state,
                            self.pid_ns.nr(stats.tgid),
                            self.pid_ns.nr(stats.ltid),
                            self.pid_ns.nr(stats.ppid),
                            uid_to_user(creds.uid),
                            uid_to_user(creds.euid),
                            uid_to_user(creds.suid),
                            uid_to_user(creds.fsuid),
                            gid_to_user(creds.gid),
                            gid_to_user(creds.egid),
                            gid_to_user(creds.sgid),
                            gid_to_user(creds.fsgid),
                            groups_str,
                            virtual_pages * 4,
                            pages * 4,
                            space.as_ref().map_or(0, |s| s.locked_bytes() / 1024),
                            threads,
                            sig_pending,
                            shared_pending,
                            sig_blocked,
                            sig_ignored,
                            sig_caught,
                            caps_str,
                            nnp,
                            seccomp.mode(),
                            seccomp.filters(),
                            stats.voluntary_switches,
                            stats.involuntary_switches
                        )
                    }
                    "schedstat" => format!(
                        "{} {} {}\n",
                        stats.runtime_ns, stats.run_delay_ns, stats.switches
                    ),
                    "sched" => format!(
                        "se.sum_exec_runtime_ns : {}\nse.nr_migrations : {}\nnr_switches : {}\nse.statistics.wait_sum_ns : {}\nse.statistics.nr_wakeups : {}\nwakeup_to_run_sum_ns : {}\nwakeup_to_run_max_ns : {}\ntimer_activations : {}\ntimer_late_sum_us : {}\ntimer_dispatch_sum_us : {}\ntimer_schedule_sum_us : {}\n",
                        stats.runtime_ns,
                        stats.migrations,
                        stats.switches,
                        stats.run_delay_ns,
                        stats.wakeups,
                        stats.wake_delay_ns,
                        stats.max_wake_delay_ns,
                        stats.timer_stats.count,
                        stats.timer_stats.late_us,
                        stats.timer_stats.dispatch_us,
                        stats.timer_stats.schedule_us
                    ),
                    "statm" => {
                        let (shared, text, data) = space.as_ref().map_or((0, 0, 0), |s| s.statm());
                        format!("{virtual_pages} {pages} {shared} {text} 0 {data} 0\n")
                    }
                    "stat" => {
                        let (tty_nr, tpgid) = crate::tty::stat(stats.sid);
                        let tpgid = if tpgid < 0 {
                            -1
                        } else {
                            self.pid_ns.nr(tpgid as u64) as i32
                        };
                        let children = task.child_usage();
                        let (utime, stime) = usage.map_or((stats.user_ns, stats.system_ns), |u| {
                            (u.user_ns, u.system_ns)
                        });
                        let thread = task.thread_signals();
                        let (pending, blocked) = {
                            let t = thread.lock();
                            (t.pending_mask(), t.blocked)
                        };
                        let (ignored, caught) = task.signals().disposition_masks();
                        // Linux do_task_stat: legacy signal columns expose only bits 0..30.
                        let mask = 0x7fff_ffff;
                        let (mut code, mut data, mut stack, mut args, mut env, mut brk) =
                            ((0, 0), (0, 0), 0, (0, 0), (0, 0), 0);
                        if let Some(img) = image {
                            if inspect {
                                code = img.code;
                                data = img.data;
                                stack = img.initial_sp;
                                args = (img.arg_start, img.env_start);
                                env = (img.env_start, img.env_start + img.environ.len() as u64);
                                brk = space.as_ref().unwrap().brk_base;
                            } else {
                                code = (1, 1);
                            }
                        }
                        // Keep the Linux field boundaries visible. Reserved,
                        // obsolete and unsupported counters must retain their slots.
                        let mut out = format!(
                            "{} ({}) {} {} {} {} {tty_nr} {tpgid}",
                            self.pid_ns.nr(stats.ltid),
                            taskname,
                            state,
                            self.pid_ns.nr(stats.ppid),
                            self.pid_ns.nr(stats.pgid),
                            self.pid_ns.nr(stats.sid)
                        );
                        let flags = if stats.user { 0 } else { 0x0020_0000 }; // PF_KTHREAD
                        let (minor, major) = usage
                            .map_or((stats.minor_faults, stats.major_faults), |u| {
                                (u.minor_faults, u.major_faults)
                            });
                        let _ = write!(
                            out,
                            " {flags} {minor} {} {major} {} {} {} {} {}",
                            children.minor_faults,
                            children.major_faults,
                            utime / 10_000_000,
                            stime / 10_000_000,
                            children.user_ns / 10_000_000,
                            children.system_ns / 10_000_000
                        ); // 9..17
                        let _ = write!(
                            out,
                            " {} {} {threads} 0 {} {} {pages} {}",
                            if stats.rt_priority > 0 {
                                -1 - stats.rt_priority as i32
                            } else {
                                20 + stats.nice
                            },
                            stats.nice,
                            stats.start_ns / 10_000_000,
                            virtual_pages * 4096,
                            crate::syscall::rss_limit(stats.tgid)
                        ); // 18..25
                        let _ = write!(
                            out,
                            " {} {} {stack} 0 0 {} {} {} {}",
                            code.0,
                            code.1,
                            pending & mask,
                            blocked & mask,
                            ignored & mask,
                            caught & mask
                        ); // 26..34
                        let _ = write!(
                            out,
                            " 0 0 0 {} {} {} {} {} 0 0",
                            stats.exit_signal as i32,
                            stats.cpu,
                            stats.rt_priority,
                            stats.policy,
                            stats.io_delay_us / 10_000
                        ); // 35..44
                        let exit = if inspect { stats.exit_code } else { 0 };
                        let _ = writeln!(
                            out,
                            " {} {} {brk} {} {} {} {} {exit}",
                            data.0, data.1, args.0, args.1, env.0, env.1
                        );
                        out
                    }
                    "maps" => {
                        let mut out = String::new();
                        if let Some(s) = space.as_ref() {
                            let stack_top = crate::user::stack::stack_top();
                            let stack_base = s.image.as_ref().map_or(stack_top, |i| i.stack_base);
                            let brk_end =
                                crate::user::address_space::align_up(s.brk).unwrap_or(s.brk);
                            let exe_name = s.image.as_ref().map(|i| i.executable.as_str());
                            for (start, end, p, shared, rdev, ino, offset) in map_entries {
                                let label = if start == crate::user::vdso::vvar_addr()
                                    && end == start + 4096
                                {
                                    Some("[vvar]")
                                } else if start == crate::user::vdso::vdso_addr()
                                    && end == start + crate::user::vdso::vdso_size()
                                {
                                    Some("[vdso]")
                                } else if s.brk > s.brk_base
                                    && start >= s.brk_base
                                    && end <= brk_end
                                {
                                    Some("[heap]")
                                } else if start >= stack_base && end <= stack_top {
                                    Some("[stack]")
                                } else if ino == 0 && start < s.brk_base {
                                    exe_name
                                } else {
                                    None
                                };
                                if let Some(lbl) = label {
                                    out.push_str(&format!(
                                        "{:08x}-{:08x} {}{}{}{} {offset:08x} {:02x}:{:02x} {} {}\n",
                                        start,
                                        end,
                                        if p & 1 != 0 { "r" } else { "-" },
                                        if p & 2 != 0 { "w" } else { "-" },
                                        if p & 4 != 0 { "x" } else { "-" },
                                        if shared { "s" } else { "p" },
                                        super::abi::major(rdev),
                                        super::abi::minor(rdev),
                                        ino,
                                        lbl
                                    ));
                                } else {
                                    out.push_str(&format!(
                                        "{:08x}-{:08x} {}{}{}{} {offset:08x} {:02x}:{:02x} {}\n",
                                        start,
                                        end,
                                        if p & 1 != 0 { "r" } else { "-" },
                                        if p & 2 != 0 { "w" } else { "-" },
                                        if p & 4 != 0 { "x" } else { "-" },
                                        if shared { "s" } else { "p" },
                                        super::abi::major(rdev),
                                        super::abi::minor(rdev),
                                        ino
                                    ));
                                }
                            }
                        }
                        out
                    }
                    "mounts" => mounts_of(&task.mount_namespace()),
                    "mountinfo" => mountinfo_of(&task.mount_namespace()),
                    "cgroup" => super::cgroup::format_proc_cgroup(&task.cgroup()),
                    "uid_map" => task
                        .ns_proxy()
                        .user
                        .format_uid_map(&sched::ns::current_ns_proxy().user),
                    "gid_map" => task
                        .ns_proxy()
                        .user
                        .format_gid_map(&sched::ns::current_ns_proxy().user),
                    "setgroups" => format!("{}\n", task.ns_proxy().user.format_setgroups()),
                    "oom_score" => format!("{}\n", crate::mm::page_cache::oom_score(&task)),
                    "oom_score_adj" => {
                        let value = task.lock().oom.lock().adjustment;
                        format!("{value}\n")
                    }
                    "loginuid" | "sessionid" => String::from("4294967295\n"),
                    "limits" => crate::syscall::format_proc_limits(stats.tgid),
                    _ if name.starts_with("fdinfo/") => {
                        let fd = name[7..].parse::<usize>().map_err(|_| VfsError::NotFound)?;
                        let entry = files.read().get(fd).ok_or(VfsError::NotFound)?;
                        let mnt_id = super::find_mount(&entry.file.abs_path)
                            .map(|(m, _)| m.id)
                            .unwrap_or(0);
                        let mut text = format!(
                            "pos:\t{}\nflags:\t0{:o}\nmnt_id:\t{}\nino:\t{}\n",
                            entry.file.offset(),
                            entry.file.flags()
                                | if entry.cloexec {
                                    super::abi::O_CLOEXEC
                                } else {
                                    0
                                },
                            mnt_id,
                            entry.file.inode.metadata()?.ino
                        );
                        let any: Arc<dyn core::any::Any + Send + Sync> = entry.file.inode.clone();
                        if let Some(epoll) = any.downcast_ref::<crate::ipc::epoll::EpollInstance>()
                        {
                            epoll.fdinfo(&mut text);
                        }
                        if let Ok(file) = any.downcast::<super::fd::PidFdInode>() {
                            let pid = file
                                .target_tgid()
                                .map_or(-1, |pid| self.pid_ns.nr(pid) as i64);
                            let chain = file.target().upgrade().filter(|_| pid > 0).map_or_else(
                                || format!("{pid}"),
                                |target| {
                                    self.pid_ns
                                        .numbers(&target.ns_proxy().pid, target.stats().tgid)
                                },
                            );
                            text.push_str(&format!("Pid:\t{pid}\nNSpid:\t{chain}\n"));
                        }
                        text
                    }
                    _ => return Err(VfsError::NotFound),
                };
                Ok(text.into_bytes())
            }
            View::Stall(i) => Ok(super::cgroup::root_cgroup()
                .pressure
                .report(*i, true)
                .into_bytes()),
            View::File(None, name) => Ok(system(name)?.into_bytes()),
            View::SysKernelFile(name) => Ok(sys_kernel(name)?.into_bytes()),
            View::SysKernelRandomFile(name) => Ok(sys_kernel_random(name)?.into_bytes()),
            View::SysFsFile(name) => Ok(sys_fs(name)?.into_bytes()),
            View::SysFsInotifyFile(name) => Ok(sys_fs_inotify(name)?.into_bytes()),
            View::SysVmFile(name) => Ok(sys_vm(name)?.into_bytes()),
            View::UnixQueueLimit => Ok(format!(
                "{}\n",
                crate::ipc::unix::MAX_DGRAM_QLEN.load(core::sync::atomic::Ordering::Relaxed)
            )
            .into_bytes()),
            View::Control(c) => Ok(format!("{}\n", c.get()).into_bytes()),
            View::IpSetting(id, i) => Ok(format!(
                "{}\n",
                crate::net::ipv4::with_conf(*id, |c| c[*i].load(Ordering::Relaxed))?
            )
            .into_bytes()),
            View::SysNetForward(is_v6) => {
                let on = if *is_v6 {
                    crate::net::nat::ipv6_forwarding()
                } else {
                    crate::net::nat::ipv4_forwarding()
                };
                Ok(alloc::vec![if on { b'1' } else { b'0' }, b'\n'])
            }
            _ => Err(VfsError::IsADirectory),
        }
    }
}
/// Octal-escape the characters `seq_path` escapes in mount tables.
fn mangle(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            ' ' => out.push_str("\\040"),
            '\t' => out.push_str("\\011"),
            '\n' => out.push_str("\\012"),
            '\\' => out.push_str("\\134"),
            _ => out.push(ch),
        }
    }
    out
}

/// Per-mount options as Linux `show_mnt_opts()` prints them.
fn mount_opts(flags: u64) -> String {
    use super::abi::*;
    let mut out = String::from(if flags & MS_RDONLY != 0 { "ro" } else { "rw" });
    for (bit, name) in [
        (MS_NOSUID, ",nosuid"),
        (MS_NODEV, ",nodev"),
        (MS_NOEXEC, ",noexec"),
    ] {
        if flags & bit != 0 {
            out.push_str(name);
        }
    }
    if flags & MS_NOATIME != 0 {
        out.push_str(",noatime");
    } else if flags & MS_STRICTATIME == 0 {
        out.push_str(",relatime");
    }
    if flags & MS_NODIRATIME != 0 {
        out.push_str(",nodiratime");
    }
    out
}

/// Mounts of `ns` in mount order (parents before children).
fn ordered(ns: &super::SharedMountNamespace) -> Vec<Arc<super::MountEntry>> {
    let mut list = ns.read().mounts.clone();
    list.sort_by_key(|m| (m.mount_point != "/", m.id));
    list
}

fn mounts_of(ns: &super::SharedMountNamespace) -> String {
    let mut out = String::new();
    for m in ordered(ns) {
        out.push_str(&format!(
            "{} {} {} {} 0 0\n",
            mangle(&m.device),
            mangle(&m.mount_point),
            m.fs_type,
            mount_opts(m.flags)
        ));
    }
    out
}

fn mountinfo_of(ns: &super::SharedMountNamespace) -> String {
    let list = ordered(ns);
    let mut out = String::new();
    for m in &list {
        // A detached namespace root has itself as parent.
        let parent_id = if m.mount_point == "/" {
            m.id
        } else {
            list.iter()
                .filter(|p| {
                    p.mount_point != m.mount_point
                        && (p.mount_point == "/"
                            || m.mount_point
                                .strip_prefix(p.mount_point.as_str())
                                .is_some_and(|rest| rest.starts_with('/')))
                })
                .max_by_key(|p| p.mount_point.len())
                .map(|p| p.id)
                .unwrap_or(0)
        };
        let dev = super::mount_dev_id(m);
        let mut optional = String::new();
        if let Some(peer) = m.propagation.shared {
            let _ = write!(optional, " shared:{peer}");
        }
        if let Some(master) = m.propagation.master {
            let _ = write!(optional, " master:{master}");
        }
        if m.propagation.unbindable {
            optional.push_str(" unbindable");
        }
        out.push_str(&format!(
            "{} {} {}:{} {} {} {}{optional} - {} {} {}\n",
            m.id,
            parent_id,
            super::abi::major(dev),
            super::abi::minor(dev),
            mangle(&m.root),
            mangle(&m.mount_point),
            mount_opts(m.flags),
            m.fs_type,
            mangle(&m.device),
            format!(
                "{}{}",
                if m.flags & super::abi::MS_RDONLY != 0 {
                    "ro"
                } else {
                    "rw"
                },
                m.fs.super_options()
            )
        ));
    }
    out
}

fn mounts() -> String {
    mounts_of(&super::current_mount_namespace())
}

/// An open `/proc/<pid>/{mounts,mountinfo}`: like Linux's seq_file it
/// regenerates the table when read from offset 0, and `poll()` reports
/// POLLERR|POLLPRI once per change of the namespace's mount tree.
struct MountTableFile {
    id: u64,
    info: bool,
    ns: super::SharedMountNamespace,
    text: crate::sync::SpinLock<Vec<u8>>,
    seen: core::sync::atomic::AtomicU64,
}

impl MountTableFile {
    fn new(id: u64, info: bool, ns: super::SharedMountNamespace) -> Arc<Self> {
        let event = ns.read().event;
        let file = Arc::new(Self {
            id,
            info,
            ns,
            text: crate::sync::SpinLock::new(Vec::new()),
            seen: core::sync::atomic::AtomicU64::new(event),
        });
        file.refresh();
        file
    }
    fn refresh(&self) {
        let text = if self.info {
            mountinfo_of(&self.ns)
        } else {
            mounts_of(&self.ns)
        };
        *self.text.lock() = text.into_bytes();
    }
}

impl Inode for MountTableFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.id, InodeKind::Regular, 0o444, 0))
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if offset == 0 {
            self.refresh();
        }
        Ok(tree::read_slice(&self.text.lock(), offset, buf))
    }
    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(Arc::as_ptr(&self.ns));
    }
    fn poll_read_generation(&self) -> u64 {
        self.ns.read().event
    }
    fn poll(&self) -> u32 {
        const POLLIN: u32 = 0x001;
        const POLLPRI: u32 = 0x002;
        const POLLERR: u32 = 0x008;
        const POLLRDNORM: u32 = 0x040;
        let event = self.ns.read().event;
        let mut res = POLLIN | POLLRDNORM;
        if self.seen.swap(event, core::sync::atomic::Ordering::AcqRel) != event {
            res |= POLLERR | POLLPRI;
        }
        res
    }
}

/// `/proc/<pid>/mem`: the memory that the process had when it was opened.
/// Writing respects the protection of the mappings, as Linux does with
/// `proc_mem.force_override=never`.
struct MemoryFile {
    meta: Stat,
    space: Option<Arc<Mutex<crate::user::UserAddressSpace>>>,
}

impl MemoryFile {
    fn outcome(&self, length: usize, done: usize) -> Result<usize, VfsError> {
        if done == 0 && length != 0 && self.space.is_some() {
            Err(VfsError::IoError)
        } else {
            Ok(done)
        }
    }
}

impl Inode for MemoryFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(self.meta)
    }
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        let done = self.space.as_ref().map_or(0, |space| {
            crate::user::uaccess::read_remote(space, offset, buffer)
        });
        self.outcome(buffer.len(), done)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, VfsError> {
        let done = self.space.as_ref().map_or(0, |space| {
            crate::user::uaccess::write_remote(space, offset, data)
        });
        self.outcome(data.len(), done)
    }
}

fn system(name: &str) -> Result<String, VfsError> {
    Ok(match name {
        "sched_trace" => {
            if !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN) {
                return Err(VfsError::PermissionDenied);
            }
            sched::trace_snapshot()
        }
        "bootlog" => crate::tty::bootlog::snapshot(),
        "version" => crate::spk::version_line(),
        "cmdline" => format!("{}\n", boot::cmdline()),
        "mounts" => mounts(),
        "filesystems" => {
            let mut out = String::new();
            for &fs in super::FS_TYPES {
                let prefix = if matches!(
                    fs,
                    "ext4" | "ext3" | "ext2" | "vfat" | "fat32" | "msdos" | "fuseblk"
                ) {
                    ""
                } else {
                    "nodev"
                };
                let _ = writeln!(out, "{prefix}\t{fs}");
            }
            #[cfg(feature = "modules")]
            for fs in crate::module::fs::names() {
                let _ = writeln!(out, "\t{fs}");
            }
            out
        }
        "swaps" => block::zram::proc_swaps(),
        "meminfo" => {
            let s = mm::pmm::stats();
            let pc = mm::page_cache::stats();
            let (swap_total, swap_free) = block::zram::swap_stats();
            let (limit, committed) = mm::commit::stats_kb();
            let avail_kb =
                (s.free as u64 * 4).saturating_add(pc.cached_kb().saturating_sub(pc.dirty_kb()));
            format!(
                "MemTotal: {} kB\nMemFree: {} kB\nMemAvailable: {} kB\nBuffers: 0 kB\nCached: {} kB\nActive: {} kB\nInactive: {} kB\nDirty: {} kB\nSwapTotal: {} kB\nSwapFree: {} kB\nCommitLimit: {limit} kB\nCommitted_AS: {committed} kB\n",
                s.frames * 4,
                s.free * 4,
                avail_kb,
                pc.cached_kb(),
                pc.active_kb(),
                pc.inactive_kb(),
                pc.dirty_kb(),
                swap_total,
                swap_free,
            )
        }
        "uptime" => {
            let t = time::uptime_micros();
            let idle: u64 = (0..boot::cpu_count())
                .map(|c| sched::cpu_time(c)[3] / 1000)
                .sum();
            format!(
                "{}.{:02} {}.{:02}\n",
                t / 1_000_000,
                t / 10_000 % 100,
                idle / 1_000_000,
                idle / 10_000 % 100
            )
        }
        "cpuinfo" => {
            let mut out = String::new();
            for cpu in 0..boot::cpu_count() {
                if let Some(info) = crate::smp::cpu_info(cpu)
                    .or_else(|| (cpu == boot::bsp_cpu_index()).then(cpuid::info).flatten())
                {
                    out.push_str(&format!(
                        "processor\t: {}\nvendor_id\t: {}\nmodel name\t: {}\n\n",
                        cpu,
                        info.vendor.as_str(),
                        info.model.as_str()
                    ));
                }
            }
            out
        }
        "devices" => crate::device::proc_devices(),
        "partitions" => {
            let mut out = String::from("major minor  #blocks  name\n\n");
            for (id, dev) in block::devices_with_ids() {
                let info = dev.info();
                out.push_str(&format!(
                    "8 {} {} {}\n",
                    id,
                    info.capacity_bytes() / 1024,
                    info.name
                ));
            }
            out
        }
        "diskstats" => {
            let mut out = String::new();
            for (id, dev) in block::devices_with_ids() {
                let s = block::accounting::stats(id);
                out.push_str(&format!(
                    "8 {} {} {} 0 {} {} {} 0 {} {} {} {} {}\n",
                    id,
                    dev.info().name,
                    s.reads,
                    s.read_sectors,
                    s.read_us / 1000,
                    s.writes,
                    s.write_sectors,
                    s.write_us / 1000,
                    s.inflight,
                    s.busy_us / 1000,
                    s.weighted_us / 1000
                ));
            }
            out
        }
        "stat" => {
            let mut totals = [0; 7];
            let mut cpus = String::new();
            for c in 0..boot::cpu_count() {
                let t = sched::cpu_time(c);
                for i in 0..7 {
                    totals[i] += t[i];
                }
                if crate::smp::online(c) {
                    let _ = write!(cpus, "cpu{c}");
                    for ns in t {
                        let _ = write!(cpus, " {}", ns / 10_000_000);
                    }
                    cpus.push_str(" 0 0 0\n"); // steal, guest and guest_nice
                }
            }
            let mut intr = crate::irq::unhandled_count();
            let mut vectors = String::with_capacity(crate::irq::MAX_IRQS * 2);
            for irq in 0..crate::irq::MAX_IRQS {
                let count = crate::irq::count(irq as u32).unwrap_or_default();
                intr += count;
                let _ = write!(vectors, " {count}");
            }
            let tasks = sched::task_list();
            let soft = crate::irq::softirq_counts();
            let mut stat = format!(
                "cpu {} {} {} {} {} {} {} 0 0 0\n{cpus}intr {intr}{vectors}\nctxt {}\nbtime {}\nprocesses {}\nprocs_running {}\nprocs_blocked {}\nsoftirq {}",
                totals[0] / 10_000_000,
                totals[1] / 10_000_000,
                totals[2] / 10_000_000,
                totals[3] / 10_000_000,
                totals[4] / 10_000_000,
                totals[5] / 10_000_000,
                totals[6] / 10_000_000,
                sched::context_switches(),
                time::boot_time_secs(),
                tasks.len() as u64 + sched::completed_count(),
                tasks
                    .iter()
                    .filter(|t| matches!(t.state, TaskState::Ready | TaskState::Running))
                    .count(),
                tasks.iter().filter(|t| t.in_iowait).count(),
                soft.iter().sum::<u64>()
            );
            for count in soft {
                let _ = write!(stat, " {count}");
            }
            stat.push('\n');
            stat
        }
        "loadavg" => {
            let tasks = sched::task_list();
            let avg = sched::loadavg();
            format!(
                "{}.{:02} {}.{:02} {}.{:02} {}/{} {}\n",
                avg[0].0,
                avg[0].1,
                avg[1].0,
                avg[1].1,
                avg[2].0,
                avg[2].1,
                tasks
                    .iter()
                    .filter(|t| matches!(t.state, TaskState::Running | TaskState::Ready))
                    .count(),
                tasks.len(),
                sched::ns::current_ns_proxy().pid.last_pid()
            )
        }
        #[cfg(feature = "kallsyms")]
        "kallsyms" => {
            let mut out = String::new();
            crate::kallsyms::append(&mut out);
            #[cfg(feature = "modules")]
            crate::module::append_kallsyms(&mut out);
            let policy = KPTR_RESTRICT.get();
            if policy == 2 || (policy == 1 && !sched::cap::current_capable(sched::cap::CAP_SYSLOG))
            {
                let mut hidden = String::with_capacity(out.len());
                for line in out.lines() {
                    if let Some((_, rest)) = line.split_once(' ') {
                        hidden.push_str("0000000000000000 ");
                        hidden.push_str(rest);
                        hidden.push('\n');
                    }
                }
                out = hidden;
            }
            out
        }
        #[cfg(feature = "modules")]
        "modules" => crate::module::proc_modules(),
        _ => return Err(VfsError::NotFound),
    })
}
fn sys_fs(name: &str) -> Result<String, VfsError> {
    let stats = super::dcache::stats();
    Ok(match name {
        // Linux /proc/sys/fs/dentry-state:
        // nr_dentry nr_unused age_limit want_pages nr_negative
        "dentry-state" => format!(
            "{} {} 0 0 {}\n",
            stats.dentries, stats.unused, stats.negative
        ),
        // Linux /proc/sys/fs/inode-nr: nr_inodes nr_free_inodes
        "inode-nr" => format!("{} 0\n", stats.inodes),
        // Linux /proc/sys/fs/inode-state:
        // nr_inodes nr_free_inodes preshrink nr_unused
        "inode-state" => format!("{} 0 0 0\n", stats.inodes),
        "file-max" => format!("{}\n", super::fd::file_max()),
        "file-nr" => format!("{}\t0\t{}\n", super::fd::nr_files(), super::fd::file_max()),
        "overflowuid" | "overflowgid" => {
            let ids = &FS_OVERFLOW_IDS[usize::from(name == "overflowgid")];
            format!("{}\n", ids.load(Ordering::Relaxed))
        }
        "nr_open" => format!("{}\n", super::fd::nr_open()),
        _ => return Err(VfsError::NotFound),
    })
}
fn sys_fs_inotify(name: &str) -> Result<String, VfsError> {
    Ok(match name {
        "max_user_instances" => format!("{}\n", MAX_USER_INSTANCES.get()),
        "max_user_watches" => format!("{}\n", MAX_USER_WATCHES.get()),
        "max_queued_events" => format!("{}\n", MAX_QUEUED_EVENTS.get()),
        _ => return Err(VfsError::NotFound),
    })
}
/// `fs.overflowuid` and `fs.overflowgid`, for filesystems with 16-bit IDs.
static FS_OVERFLOW_IDS: [AtomicU32; 2] = [
    AtomicU32::new(sched::ns::OVERFLOW_UID),
    AtomicU32::new(sched::ns::OVERFLOW_GID),
];

fn overflow_id(text: &str) -> Result<u32, VfsError> {
    text.trim()
        .parse()
        .ok()
        .filter(|&id| id <= 65535)
        .ok_or(VfsError::InvalidArgument)
}
fn sys_vm(name: &str) -> Result<String, VfsError> {
    Ok(format!("{}\n", mm::commit::read(name)?))
}
pub(crate) static DMESG_RESTRICT: IntControl = IntControl::new("dmesg_restrict", 0, 0, 1);
#[cfg(feature = "kallsyms")]
static KPTR_RESTRICT: IntControl = IntControl::new("kptr_restrict", 0, 0, 2);
pub(crate) static CONSOLE_LEVEL: core::sync::atomic::AtomicI32 =
    core::sync::atomic::AtomicI32::new(7);
static KERNEL_VALUES: crate::sync::SpinLock<alloc::collections::BTreeMap<String, String>> =
    crate::sync::SpinLock::new(alloc::collections::BTreeMap::new());

fn write_kernel_value(name: &str, text: &str) -> Result<(), VfsError> {
    let invalid = VfsError::InvalidArgument;
    let mut values = KERNEL_VALUES.lock();
    let value = match name {
        "core_pattern" if text.len() < 128 && !text.contains('\0') => format!("{text}\n"),
        "printk" => {
            let old = values.get(name).map_or("7 4 1 7", String::as_str);
            let mut levels: Vec<_> = old.split_ascii_whitespace().map(String::from).collect();
            if text.trim().is_empty() {
                return Err(invalid);
            }
            for (i, word) in text.split_ascii_whitespace().enumerate() {
                let n = word.parse::<i32>().map_err(|_| VfsError::InvalidArgument)?;
                *levels.get_mut(i).ok_or(VfsError::InvalidArgument)? = format!("{n}");
            }
            CONSOLE_LEVEL.store(levels[0].parse().map_err(|_| invalid)?, Ordering::Release);
            format!("{}\n", levels.join("\t"))
        }
        _ => return Err(invalid),
    };
    values.insert(String::from(name), value);
    Ok(())
}

pub(crate) fn core_pattern() -> String {
    sys_kernel("core_pattern")
        .unwrap_or_default()
        .trim_end_matches('\n')
        .into()
}
fn sys_kernel(name: &str) -> Result<String, VfsError> {
    if let Some(value) = KERNEL_VALUES.lock().get(name).cloned() {
        return Ok(value);
    }
    Ok(match name {
        "osrelease" => format!("{}\n", crate::spk::release()),
        "ostype" => format!("{}\n", crate::spk::UTS_SYSNAME),
        "hostname" => format!("{}\n", sched::ns::current_ns_proxy().uts.nodename()),
        "domainname" => format!("{}\n", sched::ns::current_ns_proxy().uts.domainname()),
        "cap_last_cap" => format!("{}\n", sched::cap::CAP_LAST_CAP),
        "sched_rt_period_us" => format!("{}\n", sched::rt_bandwidth().0),
        "sched_rt_runtime_us" => format!("{}\n", sched::rt_bandwidth().1),
        "pid_max" => format!("{}\n", sched::ns::current_ns_proxy().pid.pid_max.get()),
        "threads-max" => format!("{}\n", sched::resources::THREADS_MAX.get()),
        "ngroups_max" => format!("{}\n", crate::syscall::identity::NGROUPS_MAX),
        "overflowuid" | "overflowgid" => {
            let ids = &sched::ns::OVERFLOW_IDS[usize::from(name == "overflowgid")];
            format!("{}\n", ids.load(Ordering::Relaxed))
        }
        "tainted" => String::from("0\n"),
        "printk_devkmsg" => format!("{}\n", super::devfs::devkmsg_sysctl()),
        "printk" => String::from("7\t4\t1\t7\n"),
        "core_pattern" => String::from("core\n"),
        "unprivileged_bpf_disabled" => String::from("2\n"),
        "unprivileged_userns_clone" => String::from("1\n"),
        _ => return Err(VfsError::NotFound),
    })
}
fn sys_kernel_random(name: &str) -> Result<String, VfsError> {
    Ok(match name {
        "boot_id" => format!("{}\n", boot_id()),
        "uuid" => format!("{}\n", uuid_v4()),
        "poolsize" => format!("{}\n", crate::random::READY_BITS),
        "entropy_avail" => format!("{}\n", crate::random::entropy_available()),
        _ => return Err(VfsError::NotFound),
    })
}

// proc_sys_permission uses the effective global uid, not fsuid or DAC overrides.
fn file_max_writable() -> bool {
    sched::current().is_none_or(|t| t.credentials().euid == 0)
}

// One unsigned long, as in proc_doulongvec_minmax with strict sysctl writes.
fn write_file_max(offset: u64, bytes: &[u8]) -> Result<usize, VfsError> {
    if !file_max_writable() {
        return Err(VfsError::NotPermitted);
    }
    if offset != 0 || bytes.is_empty() {
        return Ok(bytes.len());
    }
    let space = |b: &u8| b.is_ascii_whitespace() || *b == 0x0b;
    let input = &bytes[..bytes.len().min(4095)];
    let field = &input[input.iter().take_while(|b| space(b)).count()..];
    let end = field
        .iter()
        .position(|b| matches!(b, b' ' | b'\t' | b'\n'))
        .unwrap_or(field.len());
    // proc_get_long needs room for a delimiter and the terminating NUL.
    if end >= 21 || !field.first().is_some_and(u8::is_ascii_digit) {
        return Err(VfsError::InvalidArgument);
    }
    let text = core::str::from_utf8(&field[..end]).map_err(|_| VfsError::InvalidArgument)?;
    let (digits, radix) =
        if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (hex, 16)
        } else if text.starts_with('0') {
            (text, 8)
        } else {
            (text, 10)
        };
    if digits.starts_with('+') {
        return Err(VfsError::InvalidArgument);
    }
    let value = usize::from_str_radix(digits, radix).map_err(|_| VfsError::InvalidArgument)?;
    if value > isize::MAX as usize {
        return Err(VfsError::InvalidArgument);
    }
    super::fd::set_file_max(value);
    let tail = &field[end..];
    Ok(bytes.len() - (tail.len() - tail.iter().take_while(|b| space(b)).count()))
}

impl Node {
    fn file_table_sysctl(&self) -> bool {
        matches!(&self.view, View::SysFsFile(n) if matches!(n.as_str(), "file-max" | "file-nr"))
    }
}

impl Inode for Node {
    fn check_permission(&self, want: u32) -> Option<Result<(), VfsError>> {
        use super::permission::{MAY_EXEC, MAY_WRITE};
        if !self.file_table_sysctl() {
            return None;
        }
        let writable =
            matches!(&self.view, View::SysFsFile(n) if n == "file-max") && file_max_writable();
        Some(
            if want & MAY_EXEC != 0 || (want & MAY_WRITE != 0 && !writable) {
                Err(VfsError::PermissionDenied)
            } else {
                Ok(())
            },
        )
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let kind = match &self.view {
            View::Root(_)
            | View::Pressure
            | View::Sys
            | View::SysKernel
            | View::SysKernelRandom
            | View::SysFs
            | View::SysFsInotify
            | View::SysVm
            | View::IpConf(_)
            | View::SysNet(_) => InodeKind::Directory,
            View::Process(w) | View::NsDir(w) | View::Tasks(w) | View::Fds(w, _) => {
                Self::task(w)?;
                InodeKind::Directory
            }
            View::Link(w, _) => {
                if let Some(w) = w {
                    Self::task(w)?;
                }
                InodeKind::Symlink
            }
            View::File(w, _) => {
                if let Some(w) = w {
                    Self::task(w)?;
                }
                InodeKind::Regular
            }
            View::Stall(_)
            | View::SysKernelFile(_)
            | View::SysKernelRandomFile(_)
            | View::SysFsFile(_)
            | View::SysFsInotifyFile(_)
            | View::SysVmFile(_)
            | View::UnixQueueLimit
            | View::Control(_)
            | View::IpSetting(..)
            | View::SysNetForward(_) => InodeKind::Regular,
        };
        let writable = matches!(
            &self.view,
            View::UnixQueueLimit
                | View::Control(_)
                | View::IpSetting(..)
                | View::SysNetForward(_)
                | View::SysFsInotifyFile(_)
                | View::SysVmFile(_)
        ) || matches!(&self.view, View::SysKernelFile(n) if n != "unprivileged_bpf_disabled")
            || matches!(&self.view, View::SysFsFile(n) if matches!(n.as_str(), "file-max" | "nr_open" | "overflowuid" | "overflowgid"));
        // Linux `tgid_base_stuff`.
        let mode = match &self.view {
            View::NsDir(_) => 0o511,
            View::Fds(_, false) => 0o500,
            View::File(Some(_), name) => match name.as_str() {
                "environ" | "auxv" | "syscall" => 0o400,
                "mem" => 0o600,
                "comm" | "limits" | "oom_score_adj" | "loginuid" => 0o644,
                _ => 0o444,
            },
            _ if kind == InodeKind::Directory => 0o555,
            _ if kind == InodeKind::Symlink => 0o777,
            View::File(None, name) if name == "sysrq-trigger" => 0o200,
            _ if writable => 0o644,
            _ => 0o444,
        };
        let mut stat = Stat::simple(self.id, kind, mode, 0);
        if let View::Tasks(w) = &self.view {
            // Linux proc_task_getattr counts the thread directories in addition
            // to the two links of the task directory itself.
            let task = Self::task(w)?;
            let stats = task.stats();
            let threads = if stats.user {
                let live = sched::tasks_in_group(stats.tgid);
                let contains_task = live.iter().any(|thread| thread.stats().ltid == stats.ltid);
                live.len() + usize::from(!contains_task)
            } else {
                1
            };
            stat.nlink = stat
                .nlink
                .saturating_add(u32::try_from(threads).unwrap_or(u32::MAX));
        }
        // `task_dump_owner`: what a program that changed its identity has open
        // or in memory does not belong to its user.
        if let Some(task) = self.process().and_then(|w| w.upgrade()) {
            let task = task.lock();
            if task.dumpable == 1 || (kind == InodeKind::Directory && mode == 0o555) {
                (stat.uid, stat.gid) = (task.creds.euid, task.creds.egid);
            }
        }
        Ok(stat)
    }
    fn permits_anyway(&self) -> bool {
        // `proc_fd_permission`
        matches!(self.view, View::Fds(..))
            && self
                .process()
                .and_then(|w| w.upgrade())
                .zip(sched::current())
                .is_some_and(|(task, current)| task.stats().tgid == current.stats().tgid)
    }
    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        if let View::File(Some(w), name) = &self.view
            && matches!(name.as_str(), "mounts" | "mountinfo")
        {
            let task = Self::task(w)?;
            return Ok(Some(MountTableFile::new(
                self.id,
                name == "mountinfo",
                task.mount_namespace(),
            )));
        }
        if let View::File(Some(w), name) = &self.view
            && name == "mem"
        {
            let task = Self::task(w)?;
            Self::check_inspect(&task)?;
            return Ok(Some(Arc::new(MemoryFile {
                meta: self.metadata()?,
                space: task.address_space(),
            })));
        }
        // A seek back to zero must resample both the count and the limit.
        if self.file_table_sysctl() {
            return Ok(None);
        }
        // OOM state is sampled on read, including after a seek on an open fd.
        if matches!(&self.view, View::File(Some(_), n) if matches!(n.as_str(), "oom_score_adj" | "oom_score"))
        {
            return Ok(None);
        }
        if (flags & 3) == super::abi::O_RDONLY
            && matches!(
                self.view,
                View::File(..)
                    | View::Stall(_)
                    | View::SysKernelFile(_)
                    | View::UnixQueueLimit
                    | View::SysKernelRandomFile(_)
                    | View::SysFsFile(_)
                    | View::SysFsInotifyFile(_)
                    | View::SysVmFile(_)
            )
        {
            Ok(Some(Snapshot::new(self.id, self.bytes()?)))
        } else {
            Ok(None)
        }
    }
    fn truncate(&self, _size: u64) -> Result<(), VfsError> {
        Ok(())
    }
    fn read_at(&self, o: u64, b: &mut [u8]) -> Result<usize, VfsError> {
        if o != 0 && self.file_table_sysctl() {
            return Ok(0);
        }
        Ok(tree::read_slice(&self.bytes()?, o, b))
    }
    fn write_at(&self, o: u64, b: &[u8]) -> Result<usize, VfsError> {
        match &self.view {
            View::SysKernelFile(name)
                if name == "core_pattern"
                    && sched::current().is_some_and(|t| {
                        t.credentials().fsuid != 0
                            || t.ns_proxy().user.id != sched::ns::init_user_ns().id
                            || !t.caps().has(sched::cap::CAP_SYS_ADMIN)
                    }) =>
            {
                Err(VfsError::PermissionDenied)
            }
            View::File(None, name) if name == "sysrq-trigger" => {
                if !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN) {
                    return Err(VfsError::PermissionDenied);
                }
                // Only the first character counts, as with a line from `echo`.
                if let Some(&key) = b.first() {
                    crate::sysrq::handle(key);
                }
                Ok(b.len())
            }
            View::Control(_)
            | View::SysVmFile(_)
            | View::SysKernelFile(_)
            | View::IpSetting(..)
                if sched::current().is_some_and(|t| {
                    t.credentials().fsuid != 0
                        || t.ns_proxy().user.id != sched::ns::init_user_ns().id
                }) =>
            {
                Err(VfsError::PermissionDenied)
            }
            View::Control(c) => c.set(b),
            View::IpSetting(id, i) => {
                let n = core::str::from_utf8(b)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .filter(|v| {
                        *v <= if *i == crate::net::ipv4::RP_FILTER {
                            2
                        } else {
                            1
                        }
                    })
                    .ok_or(VfsError::InvalidArgument)?;
                crate::net::ipv4::with_conf(*id, |c| c[*i].store(n, Ordering::Relaxed))?;
                Ok(b.len())
            }
            View::UnixQueueLimit => {
                let n = core::str::from_utf8(b)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .filter(|n| *n >= 0)
                    .ok_or(VfsError::InvalidArgument)?;
                crate::ipc::unix::MAX_DGRAM_QLEN
                    .store(n as u32, core::sync::atomic::Ordering::Relaxed);
                Ok(b.len())
            }
            View::SysNetForward(is_v6) => {
                let text = core::str::from_utf8(b)
                    .map_err(|_| VfsError::InvalidArgument)?
                    .trim();
                let enabled = match text {
                    "0" => false,
                    "1" => true,
                    _ => return Err(VfsError::InvalidArgument),
                };
                if *is_v6 {
                    crate::net::nat::set_ipv6_forwarding(enabled);
                } else {
                    crate::net::nat::set_ipv4_forwarding(enabled);
                }
                Ok(b.len())
            }
            View::SysKernelFile(name) if name == "unprivileged_bpf_disabled" => {
                Err(VfsError::PermissionDenied)
            }
            View::SysKernelFile(name) => {
                let trimmed = core::str::from_utf8(b)
                    .map_err(|_| VfsError::InvalidArgument)?
                    .trim_end_matches(['\n', '\r']);
                if matches!(name.as_str(), "sched_rt_period_us" | "sched_rt_runtime_us") {
                    if !sched::cap::ns_capable(&sched::ns::init_user_ns(), sched::cap::CAP_SYS_NICE)
                    {
                        return Err(VfsError::PermissionDenied);
                    }
                    let value = trimmed
                        .trim()
                        .parse::<i32>()
                        .map_err(|_| VfsError::InvalidArgument)?;
                    if !sched::set_rt_bandwidth(name == "sched_rt_period_us", value) {
                        return Err(VfsError::InvalidArgument);
                    }
                    sched::bandwidth_changed();
                    return Ok(b.len());
                }
                if name == "pid_max" {
                    return sched::ns::current_ns_proxy().pid.pid_max.set(b);
                } else if name == "threads-max" {
                    return sched::resources::THREADS_MAX.set(b);
                } else if name == "hostname" {
                    let proxy = sched::ns::current_ns_proxy();
                    if proxy.uts.id == sched::ns::init_uts_ns().id {
                        crate::spk::set_hostname(trimmed.as_bytes())
                            .map_err(|_| VfsError::InvalidArgument)?;
                    }
                    proxy
                        .uts
                        .set_nodename(trimmed.as_bytes())
                        .map_err(|_| VfsError::InvalidArgument)?;
                } else if name == "domainname" {
                    let proxy = sched::ns::current_ns_proxy();
                    if proxy.uts.id == sched::ns::init_uts_ns().id {
                        crate::spk::set_domainname(trimmed.as_bytes())
                            .map_err(|_| VfsError::InvalidArgument)?;
                    }
                    proxy
                        .uts
                        .set_domainname(trimmed.as_bytes())
                        .map_err(|_| VfsError::InvalidArgument)?;
                } else if name == "printk_devkmsg" {
                    super::devfs::set_devkmsg_sysctl(trimmed)?;
                } else if matches!(name.as_str(), "overflowuid" | "overflowgid") {
                    let id = overflow_id(trimmed)?;
                    sched::ns::OVERFLOW_IDS[usize::from(name == "overflowgid")]
                        .store(id, Ordering::Relaxed);
                } else {
                    write_kernel_value(name, trimmed)?;
                }
                Ok(b.len())
            }
            View::SysFsFile(name) if name == "nr_open" => {
                let text = core::str::from_utf8(b).map_err(|_| VfsError::InvalidArgument)?;
                let value = text.trim().parse().map_err(|_| VfsError::InvalidArgument)?;
                super::fd::set_nr_open(value)?;
                Ok(b.len())
            }
            View::SysFsFile(name) if matches!(name.as_str(), "overflowuid" | "overflowgid") => {
                let text = core::str::from_utf8(b).map_err(|_| VfsError::InvalidArgument)?;
                FS_OVERFLOW_IDS[usize::from(name == "overflowgid")]
                    .store(overflow_id(text)?, Ordering::Relaxed);
                Ok(b.len())
            }
            View::SysFsInotifyFile(name) if name == "max_user_instances" => {
                MAX_USER_INSTANCES.set(b)
            }
            View::SysFsInotifyFile(name) if name == "max_user_watches" => MAX_USER_WATCHES.set(b),
            View::SysFsInotifyFile(name) if name == "max_queued_events" => MAX_QUEUED_EVENTS.set(b),
            View::SysFsFile(name) if name == "file-max" => write_file_max(o, b),
            View::SysFsFile(name) if name == "file-nr" => Err(VfsError::NotPermitted),
            View::SysVmFile(name) => mm::commit::write(name, b),
            View::SysFsInotifyFile(_) => Err(VfsError::NotSupported),
            View::File(Some(w), name) if name == "comm" => {
                // Linux comm_write: only threads in the caller's thread group may write.
                let task = Self::task(w)?;
                let current = sched::current().ok_or(VfsError::InvalidArgument)?;
                let caller = current.stats();
                let target = task.stats();
                if caller.user != target.user || caller.tgid != target.tgid {
                    return Err(VfsError::InvalidArgument);
                }
                let end = b
                    .iter()
                    .take(15)
                    .position(|&byte| byte == 0)
                    .unwrap_or(b.len().min(15));
                task.set_comm(&b[..end]);
                Ok(b.len())
            }
            View::File(Some(w), name) if name == "oom_score_adj" => {
                let (value, count) = parse_oom_adjustment(b)?;
                let privileged = sched::cap::current_capable(sched::cap::CAP_SYS_RESOURCE);
                let task = w.upgrade().ok_or(VfsError::NoSuchProcess)?;
                let target = task.lock();
                let mut policy = target.oom.lock();
                if privileged {
                    policy.minimum = value;
                } else if value < policy.minimum {
                    return Err(VfsError::PermissionDenied);
                }
                policy.adjustment = value;
                Ok(count)
            }
            View::File(Some(_), name) if name == "loginuid" => Err(VfsError::NotSupported),
            _ => Err(VfsError::InvalidArgument),
        }
    }
    fn magic_target(&self) -> Result<Option<(Arc<dyn Inode>, String)>, VfsError> {
        if let View::Link(Some(w), name) = &self.view {
            if name == "exe" {
                let task = Self::task(w)?;
                Self::check_inspect(&task)?;
                let space = task.address_space().ok_or(VfsError::NotFound)?;
                let guard = space.lock();
                let inode = guard
                    .executable_file
                    .as_ref()
                    .ok_or(VfsError::NotFound)?
                    .inode()
                    .clone();
                let path = guard
                    .image
                    .as_ref()
                    .ok_or(VfsError::NotFound)?
                    .executable
                    .clone();
                return Ok(Some((inode, path)));
            }
            if let Ok(fd) = name.parse::<usize>() {
                let task = Self::task(w)?;
                Self::check_inspect(&task)?;
                let entry = task.files().read().get(fd).ok_or(VfsError::NotFound)?;
                return Ok(Some((
                    entry.file.inode.clone(),
                    entry.file.abs_path.clone(),
                )));
            }
        }
        Ok(None)
    }
    fn readlink(&self) -> Result<String, VfsError> {
        match &self.view {
            View::Link(None, name) => {
                let stats = sched::current().ok_or(VfsError::NotFound)?.stats();
                let tid = self.pid_ns.nr(stats.ltid);
                let tgid = self.pid_ns.nr(stats.tgid);
                if tgid == 0 {
                    return Err(VfsError::NotFound);
                }
                Ok(if name == "self" {
                    format!("{}", tgid)
                } else {
                    format!("{}/task/{}", tgid, tid)
                })
            }
            View::Link(Some(w), name) => {
                let task = Self::task(w)?;
                Self::check_inspect(&task)?;
                match name.as_str() {
                    "cwd" => Ok(task.fs().lock().cwd.clone()),
                    "root" => Ok(task.fs().lock().root.clone()),
                    "exe" => {
                        let space = task.address_space().ok_or(VfsError::NotFound)?;
                        let guard = space.lock();
                        Ok(guard
                            .image
                            .as_ref()
                            .ok_or(VfsError::NotFound)?
                            .executable
                            .clone())
                    }
                    _ => {
                        let fd = name.parse::<usize>().map_err(|_| VfsError::NotFound)?;
                        Ok(task
                            .files()
                            .read()
                            .get(fd)
                            .ok_or(VfsError::NotFound)?
                            .file
                            .abs_path
                            .clone())
                    }
                }
            }
            _ => Err(VfsError::InvalidArgument),
        }
    }
    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if let Some((i, c)) = self
            .view
            .controls()
            .iter()
            .enumerate()
            .find(|(_, c)| c.name == name)
        {
            return Ok(self.make(View::Control(c), 0x10000 + self.id * 16 + i as u64));
        }
        match &self.view {
            View::Pressure => {
                let i = ["cpu", "io", "memory"]
                    .iter()
                    .position(|&n| n == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(View::Stall(i), 61 + i as u64))
            }
            View::Root(_hidepid) => {
                if name == "pressure" {
                    return Ok(self.make(View::Pressure, 60));
                }
                if name == "self" || name == "thread-self" {
                    return Ok(self.make(
                        View::Link(None, String::from(name)),
                        if name == "self" { 20 } else { 21 },
                    ));
                }
                if name == "sys" {
                    return Ok(self.make(View::Sys, 30));
                }
                #[cfg(feature = "sound")]
                if name == "asound" {
                    return Ok(crate::sound::procfs::root());
                }
                if let Some(index) = SYSTEM.iter().position(|n| *n == name) {
                    return Ok(self.make(View::File(None, String::from(name)), 100 + index as u64));
                }
                let hidepid = match &self.view {
                    View::Root(hidepid) => *hidepid,
                    _ => 0,
                };
                let pid = name.parse::<u64>().map_err(|_| VfsError::NotFound)?;
                let global = self.pid_ns.vpid_to_global(pid).ok_or(VfsError::NotFound)?;
                if pid == 0 {
                    return Err(VfsError::NotFound);
                }
                let task = sched::find_tgid(global)
                    .or_else(|| sched::find_by_ltid(global))
                    .ok_or(VfsError::NotFound)?;
                if hidepid >= 1 && !process_visible(&task) {
                    return Err(VfsError::NotFound);
                }
                Ok(self.make(View::Process(task.downgrade()), 0x10000 + pid * 64))
            }
            View::Sys => match name {
                "kernel" => Ok(self.make(View::SysKernel, 39)),
                "fs" => Ok(self.make(View::SysFs, 31)),
                "vm" => Ok(self.make(View::SysVm, 42)),
                "net" => Ok(self.make(View::SysNet(0), 32)),
                _ => Err(VfsError::NotFound),
            },
            View::SysKernel => {
                if name == "random" {
                    return Ok(self.make(View::SysKernelRandom, 40));
                }
                if !kernel_control_enabled(name) {
                    return Err(VfsError::NotFound);
                }
                let index = SYS_KERNEL
                    .iter()
                    .position(|entry| *entry == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(View::SysKernelFile(String::from(name)), 320 + index as u64))
            }
            View::SysKernelRandom => {
                let index = SYS_KERNEL_RANDOM
                    .iter()
                    .position(|entry| *entry == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(
                    View::SysKernelRandomFile(String::from(name)),
                    360 + index as u64,
                ))
            }
            View::IpConf(id) => {
                let i = crate::net::ipv4::CONF_NAMES
                    .iter()
                    .position(|&n| n == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(View::IpSetting(*id, i), self.id + 1 + i as u64))
            }
            View::SysNet(depth) => match (*depth, name) {
                (0, "unix") => Ok(self.make(View::SysNet(5), 390)),
                (5, "max_dgram_qlen") => Ok(self.make(View::UnixQueueLimit, 391)),
                (0, "ipv4") => Ok(self.make(View::SysNet(1), 33)),
                (0, "ipv6") => Ok(self.make(View::SysNet(2), 34)),
                (1, "conf") => Ok(self.make(View::SysNet(6), 42)),
                (6, n) => {
                    let id = match n {
                        "all" => 0,
                        "default" => u32::MAX,
                        _ => crate::net::dev::by_name(n)
                            .ok_or(VfsError::NotFound)?
                            .ifindex(),
                    };
                    Ok(self.make(View::IpConf(id), 0x20000 + 8 * id as u64))
                }
                (1, "ip_forward") => Ok(self.make(View::SysNetForward(false), 35)),
                (2, "conf") => Ok(self.make(View::SysNet(3), 36)),
                (3, "all") => Ok(self.make(View::SysNet(4), 37)),
                (4, "forwarding") => Ok(self.make(View::SysNetForward(true), 38)),
                _ => Err(VfsError::NotFound),
            },
            View::SysFs => {
                if name == "inotify" {
                    return Ok(self.make(View::SysFsInotify, 41));
                }
                let index = SYS_FS
                    .iter()
                    .position(|entry| *entry == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(View::SysFsFile(String::from(name)), 300 + index as u64))
            }
            View::SysFsInotify => {
                let index = SYS_FS_INOTIFY
                    .iter()
                    .position(|entry| *entry == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(
                    View::SysFsInotifyFile(String::from(name)),
                    380 + index as u64,
                ))
            }
            View::SysVm => {
                let index = SYS_VM
                    .iter()
                    .position(|entry| *entry == name)
                    .ok_or(VfsError::NotFound)?;
                Ok(self.make(View::SysVmFile(String::from(name)), 390 + index as u64))
            }
            View::Process(w) => {
                let task = Self::task(w)?;
                let index = PROCESS
                    .iter()
                    .position(|n| *n == name)
                    .ok_or(VfsError::NotFound)?;
                let map = match name {
                    "uid_map" => Some(sched::ns::uid_map_inode as fn(_, _) -> _),
                    "gid_map" => Some(sched::ns::gid_map_inode as _),
                    "setgroups" => Some(sched::ns::setgroups_inode as _),
                    _ => None,
                };
                if let Some(map) = map {
                    let creds = task.credentials();
                    let owner = if task.dumpable() == 1 {
                        (creds.euid, creds.egid)
                    } else {
                        (0, 0)
                    };
                    return Ok(map(task.ns_proxy().user.clone(), owner));
                }
                let view = match name {
                    "cwd" | "exe" | "root" => View::Link(Some(w.clone()), String::from(name)),
                    "fd" => View::Fds(w.clone(), false),
                    "fdinfo" => View::Fds(w.clone(), true),
                    "task" => View::Tasks(w.clone()),
                    "ns" => View::NsDir(w.clone()),
                    _ => View::File(Some(w.clone()), String::from(name)),
                };
                Ok(self.make(view, 0x10000 + w.tid() * 64 + index as u64 + 1))
            }
            View::NsDir(w) => {
                let task = Self::task(w)?;
                Ok(sched::ns::NsFileInode::for_task(&task, name)?)
            }
            View::Tasks(w) => {
                let task = Self::task(w)?;
                let stats = task.stats();
                let target_tid = name.parse::<u64>().map_err(|_| VfsError::NotFound)?;
                let target_tid = self
                    .pid_ns
                    .vpid_to_global(target_tid)
                    .ok_or(VfsError::NotFound)?;
                if target_tid == stats.ltid {
                    return Ok(self.make(View::Process(w.clone()), 0x10000 + w.tid() * 64));
                }
                if let Some(thread) = sched::tasks_in_group(stats.tgid)
                    .into_iter()
                    .find(|thread| thread.stats().ltid == target_tid)
                {
                    return Ok(self.make(
                        View::Process(thread.downgrade()),
                        0x10000 + thread.stats().tid * 64,
                    ));
                }
                Err(VfsError::NotFound)
            }
            View::Fds(w, info) => {
                let task = Self::task(w)?;
                let fd = name.parse::<usize>().map_err(|_| VfsError::NotFound)?;
                if task.files().read().get(fd).is_none() {
                    return Err(VfsError::NotFound);
                }
                Ok(self.make(
                    if *info {
                        View::File(Some(w.clone()), format!("fdinfo/{}", fd))
                    } else {
                        View::Link(Some(w.clone()), String::from(name))
                    },
                    0x1000_0000 + w.tid() * 512 + fd as u64 + if *info { 256 } else { 0 },
                ))
            }
            _ => Err(VfsError::NotADirectory),
        }
    }
    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        let mut names: Vec<String> = match &self.view {
            View::Pressure => ["cpu", "io", "memory"]
                .into_iter()
                .map(String::from)
                .collect(),
            View::Root(hidepid) => {
                let hidepid = *hidepid;
                let mut process_ids: Vec<u64> = sched::tasks()
                    .iter()
                    .filter(|task| hidepid < 2 || process_visible(task))
                    .map(|task| task.stats())
                    .filter(|task| task.tgid != 0)
                    .filter_map(|task| self.pid_ns.global_to_vpid(task.tgid))
                    .collect();
                process_ids.sort_unstable();
                process_ids.dedup();
                SYSTEM
                    .iter()
                    .copied()
                    .chain(["self", "thread-self", "sys", "pressure"])
                    .map(String::from)
                    .chain(process_ids.into_iter().map(|pid| format!("{}", pid)))
                    .collect()
            }
            View::Sys => alloc::vec![
                String::from("kernel"),
                String::from("fs"),
                String::from("vm"),
                String::from("net"),
            ],
            View::SysKernel => SYS_KERNEL
                .iter()
                .filter(|name| kernel_control_enabled(name))
                .copied()
                .chain(["random"])
                .map(String::from)
                .collect(),
            View::SysKernelRandom => SYS_KERNEL_RANDOM.iter().map(|n| String::from(*n)).collect(),
            View::SysFs => SYS_FS
                .iter()
                .copied()
                .chain(["inotify"])
                .map(String::from)
                .collect(),
            View::SysFsInotify => SYS_FS_INOTIFY.iter().map(|n| String::from(*n)).collect(),
            View::SysVm => SYS_VM.iter().map(|n| String::from(*n)).collect(),
            View::SysNet(0) => alloc::vec![
                String::from("ipv4"),
                String::from("ipv6"),
                String::from("unix")
            ],
            View::SysNet(5) => alloc::vec![String::from("max_dgram_qlen")],
            View::SysNet(1) => alloc::vec![String::from("ip_forward"), String::from("conf")],
            View::SysNet(6) => ["all".into(), "default".into()]
                .into_iter()
                .chain(crate::net::dev::devices().iter().map(|d| d.name()))
                .collect(),
            View::IpConf(_) => crate::net::ipv4::CONF_NAMES
                .iter()
                .map(|&n| String::from(n))
                .collect(),
            View::SysNet(2) => alloc::vec![String::from("conf")],
            View::SysNet(3) => alloc::vec![String::from("all")],
            View::SysNet(4) => alloc::vec![String::from("forwarding")],
            View::NsDir(w) => {
                Self::task(w)?;
                NS_ENTRIES.iter().map(|n| String::from(*n)).collect()
            }
            View::Process(w) => {
                Self::task(w)?;
                PROCESS.iter().map(|n| String::from(*n)).collect()
            }
            View::Tasks(w) => {
                let task = Self::task(w)?;
                let stats = task.stats();
                let mut list = alloc::vec![format!("{}", self.pid_ns.nr(stats.ltid))];
                if stats.user {
                    for member in sched::tasks_in_group(stats.tgid) {
                        let id_str = format!("{}", self.pid_ns.nr(member.stats().ltid));
                        if !list.contains(&id_str) {
                            list.push(id_str);
                        }
                    }
                }
                list
            }
            View::Fds(w, _) => Self::task(w)?
                .files()
                .read()
                .snapshot()
                .iter()
                .map(|(fd, _)| format!("{}", fd))
                .collect(),
            _ => return Err(VfsError::NotADirectory),
        };
        names.extend(self.view.controls().iter().map(|c| String::from(c.name)));
        let mut entries = alloc::vec![
            DirEntry {
                ino: self.id,
                name: String::from("."),
                kind: InodeKind::Directory
            },
            DirEntry {
                ino: 1,
                name: String::from(".."),
                kind: InodeKind::Directory
            }
        ];
        for name in names {
            if let Ok(node) = self.lookup(&name) {
                if let Ok(s) = node.metadata() {
                    entries.push(DirEntry {
                        ino: s.ino,
                        name,
                        kind: s.kind,
                    });
                }
            }
        }
        Ok(entries)
    }
}
pub struct ProcFs {
    pid_ns: Arc<sched::ns::PidNamespace>,
    hidepid: u8,
}
impl Default for ProcFs {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcFs {
    pub fn new() -> Self {
        Self::with_hidepid(0)
    }
    pub fn with_hidepid(hidepid: u8) -> Self {
        Self {
            hidepid: hidepid.min(2),
            pid_ns: sched::ns::current_ns_proxy().pid.clone(),
        }
    }
}

fn process_visible(target: &sched::TaskRef) -> bool {
    super::permission::may_inspect(target)
}

impl FileSystem for ProcFs {
    fn fs_type(&self) -> &'static str {
        "proc"
    }
    fn cache_mode(&self) -> super::CacheMode {
        super::CacheMode::Revalidate
    }
    fn root_inode(&self) -> Arc<dyn Inode> {
        Arc::new(Node {
            thread_view: false,
            view: View::Root(self.hidepid),
            id: 1,
            pid_ns: self.pid_ns.clone(),
        })
    }
    fn statfs(&self) -> Result<StatFs, VfsError> {
        Ok(StatFs {
            magic: 0x9fa0,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_files: sched::task_list().len() as u64,
            free_files: 0,
            max_name_len: 255,
        })
    }
}

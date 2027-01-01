/*
 *
 *       src/vfs/fd.rs
 *       Open file descriptions and per-process file descriptor tables
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Open file descriptions (`OpenFile`), per-task `FileDescriptorTable` and console FDs.

use super::{
    abi,
    inode::{DirEntry, Inode, InodeKind, Stat, VfsError},
    pipe::PipeEndInode,
};
use crate::{
    ipc::epoll::EpollInstance,
    sync::{Mutex, RwLock, SpinLock},
    tty::{self, ReadError, TtyDevice},
    user::uaccess::IoBuffer,
};
use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

// System-wide open descriptions, independent of fd numbers and RLIMIT_NOFILE.
static NR_FILES: AtomicUsize = AtomicUsize::new(0);
static FILE_MAX: AtomicUsize = AtomicUsize::new(8192);
static REPORTED_FILES: AtomicUsize = AtomicUsize::new(0);

pub(super) fn init_file_max() {
    // Linux files_maxfiles_init: 10% of available memory at 1 KiB per file.
    let s = crate::mm::pmm::stats();
    let reserve = ((s.frames - s.free) * 3 / 2).min(s.frames.saturating_sub(1));
    set_file_max(((s.frames - reserve) * 4 / 10).max(8192));
}

pub(super) fn nr_files() -> usize {
    NR_FILES.load(Ordering::Relaxed)
}

pub(super) fn file_max() -> usize {
    FILE_MAX.load(Ordering::Relaxed)
}

pub(super) fn set_file_max(value: usize) {
    FILE_MAX.store(value, Ordering::Relaxed);
}

/// One reservation per OpenFile, released on open failure or final Arc drop.
pub(super) struct FileCharge;

impl FileCharge {
    pub(super) fn reserve() -> Result<Self, VfsError> {
        use crate::sched::cap;
        let mut nr = nr_files();
        loop {
            let limit = file_max();
            if nr >= limit && !cap::current_capable(cap::CAP_SYS_ADMIN) {
                if nr > REPORTED_FILES.fetch_max(nr, Ordering::Relaxed) {
                    crate::kinfo!("VFS: file-max limit {} reached", limit);
                }
                return Err(VfsError::FileTableFull);
            }
            match NR_FILES.compare_exchange_weak(nr, nr + 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Ok(Self),
                Err(actual) => nr = actual,
            }
        }
    }

    // Bootstrap consoles are created even for kernel tasks, without a caller.
    fn console() -> Self {
        NR_FILES.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for FileCharge {
    fn drop(&mut self) {
        NR_FILES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// `fs.nr_open`: the most descriptors a table may hold and the ceiling for
/// `RLIMIT_NOFILE` (Linux fs/file.c, default 1024 * 1024).
static NR_OPEN: AtomicUsize = AtomicUsize::new(1024 * 1024);
/// Bounds Linux enforces on writes to `fs.nr_open`: `BITS_PER_LONG` and
/// `sysctl_nr_open_max`, `min(INT_MAX, ~0 / sizeof(void *)) & -BITS_PER_LONG`.
const NR_OPEN_MIN: usize = 64;
const NR_OPEN_MAX: usize = i32::MAX as usize & !63;

pub fn nr_open() -> usize {
    NR_OPEN.load(Ordering::Relaxed)
}

pub fn set_nr_open(value: usize) -> Result<(), VfsError> {
    if !(NR_OPEN_MIN..=NR_OPEN_MAX).contains(&value) {
        return Err(VfsError::InvalidArgument);
    }
    NR_OPEN.store(value, Ordering::Relaxed);
    Ok(())
}

/// Descriptors the calling process may use: its `RLIMIT_NOFILE` soft limit.
fn fd_limit() -> usize {
    crate::syscall::current_nofile_limit().min(nr_open())
}

pub struct PidFdInode {
    target: crate::sched::TaskWeak,
    ino: u64,
}

impl PidFdInode {
    pub fn new(target: crate::sched::TaskWeak) -> Arc<Self> {
        // pidfs identifies the task, not an individual pidfd open. The
        // scheduler's monotonic task ID survives exec and is never a PID
        // namespace-relative identifier.
        Arc::new(Self {
            ino: target.tid(),
            target,
        })
    }

    pub fn target(&self) -> &crate::sched::TaskWeak {
        &self.target
    }

    pub fn target_tgid(&self) -> Option<u64> {
        self.target.upgrade().map(|t| t.stats().tgid)
    }
}

impl Inode for PidFdInode {
    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        // PIDFD_GET_INFO uses the ioctl size field for ABI versioning.
        if cmd & 0xc000_ffff != 0xc000_ff0b {
            return Err(VfsError::NotATty);
        }
        let size = ((cmd >> 16) & 0x3fff) as usize;
        if size < 64 {
            return Err(VfsError::InvalidArgument);
        }
        let request = crate::user::uaccess::read_value::<u64>(arg)?;
        let task = self.target.upgrade().ok_or(VfsError::NoSuchProcess)?;
        let stats = task.stats();
        let cred = task.credentials();
        let mut info = [0u8; 88];
        let mut mask = 3u64; // PID and CREDS
        if size >= 88 && request & 32 != 0 {
            mask |= 32;
            info[80..88].copy_from_slice(&mask.to_ne_bytes());
        }
        info[..8].copy_from_slice(&mask.to_ne_bytes());
        let fields = [
            stats.ltid as u32,
            stats.tgid as u32,
            stats.ppid as u32,
            cred.uid,
            cred.gid,
            cred.euid,
            cred.egid,
            cred.suid,
            cred.sgid,
            cred.fsuid,
            cred.fsgid,
        ];
        for (chunk, value) in info[16..60].chunks_exact_mut(4).zip(fields) {
            chunk.copy_from_slice(&value.to_ne_bytes());
        }
        crate::user::uaccess::write(arg, &info[..size.min(info.len())])?;
        Ok(0)
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(self.target.exit_event());
    }

    fn poll(&self) -> u32 {
        match self.target.upgrade() {
            None => 0x0001 | 0x0040, // POLLIN | POLLRDNORM
            Some(task) => match task.stats().state {
                crate::sched::TaskState::Zombie | crate::sched::TaskState::Dead => 0x0001 | 0x0040,
                _ => 0,
            },
        }
    }
}

/// Console character device inode backing `/dev/console` and default FDs 0, 1, 2.
pub struct ConsoleInode {
    nonblock: AtomicBool,
    ino: u64,
    vt: usize,
    rdev: u64,
}

pub(crate) fn console_device(rdev: u64, vt: usize) -> TtyDevice {
    if rdev == abi::makedev(4, 64) {
        return TtyDevice::Serial0;
    }
    if rdev == abi::makedev(5, 1) {
        let status = tty::status();
        let preferred = crate::boot::cmdline()
            .split_ascii_whitespace()
            .filter_map(|word| word.strip_prefix("console="))
            .last();
        if status.serial && (!status.framebuffer || preferred == Some("ttyS0")) {
            return TtyDevice::Serial0;
        }
    }
    if vt == 0 {
        TtyDevice::Foreground
    } else {
        TtyDevice::Virtual(vt)
    }
}

impl ConsoleInode {
    pub fn new() -> Self {
        Self::with_ino(15)
    }

    pub fn with_ino(ino: u64) -> Self {
        Self {
            nonblock: AtomicBool::new(false),
            ino,
            vt: 0,
            rdev: if ino == 18 {
                abi::makedev(4, 64)
            } else {
                abi::makedev(5, 1)
            },
        }
    }

    /// `/dev/ttyN` for `vt` in 1..=8, or `/dev/tty0` for the foreground VT.
    pub fn for_vt(ino: u64, vt: usize) -> Self {
        Self {
            nonblock: AtomicBool::new(false),
            ino,
            vt,
            rdev: (4 << 8) | vt as u64,
        }
    }
}

impl Default for ConsoleInode {
    fn default() -> Self {
        Self::new()
    }
}

/// `/dev/tty`: the opener's controlling terminal, a pty or the console.
pub struct ControllingTty;

impl Inode for ControllingTty {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(0x6FFF_FFF0, InodeKind::CharDevice, 0o666, 0);
        stat.rdev = 5 << 8;
        Ok(stat)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        if let Some(slave) = crate::tty::pty::open_controlling() {
            return Ok(Some(slave));
        }
        ConsoleInode::new().open(flags)
    }
}

impl Inode for ConsoleInode {
    fn console_vt(&self) -> Option<usize> {
        Some(self.vt)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        // Linux assigns the controlling terminal when a session leader opens
        // it for reading and no session owns it yet.
        if flags & abi::O_NOCTTY == 0
            && self.rdev != abi::makedev(5, 1)
            && let Some(task) = crate::sched::current()
        {
            let stats = task.stats();
            if stats.user
                && stats.sid != 0
                && stats.tgid == stats.sid
                && tty::pty::session_info(stats.sid).is_none()
            {
                console_device(self.rdev, self.vt).assign(stats.sid, stats.pgid, false);
            }
        }
        // O_NONBLOCK belongs to this open description, not the device.
        Ok(Some(Arc::new(Self {
            nonblock: AtomicBool::new(flags & abi::O_NONBLOCK != 0),
            ino: self.ino,
            vt: self.vt,
            rdev: self.rdev,
        })))
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(self.ino, InodeKind::CharDevice, 0o666, 0);
        s.rdev = self.rdev;
        Ok(s)
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let device = console_device(self.rdev, self.vt);
        let mut wait = crate::ipc::pollwait::PollWait::new();
        loop {
            tty::tty_check_change(device.job(), true)?;
            wait.arm_object(device.input_key());
            tty::poll_serial();
            match tty::read(device, buf) {
                Ok(n) => return Ok(n),
                Err(ReadError::WouldBlock) => {
                    if self.nonblock.load(Ordering::Acquire) {
                        return Err(VfsError::WouldBlock);
                    }
                    if crate::signal::pending_for_current() {
                        return Err(VfsError::Interrupted);
                    }
                    wait.sleep();
                }
                Err(_) => return Err(VfsError::IoError),
            }
        }
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        let device = console_device(self.rdev, self.vt);
        if tty::termios(device).is_ok_and(|t| t.tostop) {
            tty::tty_check_change(device.job(), false)?;
        }
        if self.rdev == abi::makedev(5, 1)
            && crate::sched::current().is_some_and(|task| task.stats().tgid == 1)
        {
            tty::write_boot_console(buf);
        } else {
            tty::write(console_device(self.rdev, self.vt), buf);
        }
        Ok(buf.len())
    }

    fn ioctl(&self, cmd: u64, _arg: u64) -> Result<u64, VfsError> {
        match cmd {
            abi::TCGETS | abi::TIOCGWINSZ => Ok(0),
            _ => Err(VfsError::InvalidArgument),
        }
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(console_device(self.rdev, self.vt).input_key());
    }

    fn poll_read_generation(&self) -> u64 {
        tty::input_generation()
    }

    fn poll(&self) -> u32 {
        tty::poll_serial();
        let mut events = 0x04; // POLLOUT
        if tty::readable(console_device(self.rdev, self.vt)) {
            events |= 0x01; // POLLIN
        }
        events
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.nonblock.store(nonblock, Ordering::Release);
        Ok(())
    }
}

/// Kernel open file description (`struct file` in Linux).
pub struct OpenFile {
    pub(crate) socket_net: Option<Arc<crate::sched::ns::NetNamespace>>,
    pub inode: Arc<dyn Inode>,
    pub abs_path: String,
    pub(crate) mount: Option<Arc<super::MountEntry>>,
    pub(crate) notification_fd: bool,
    pub(crate) event_identity: Option<(u64, bool)>,
    flags: AtomicU32,
    /// Kind of `inode`, which never changes, once it was needed: index into
    /// `KINDS` plus one.
    kind: AtomicU8,
    /// Held across file I/O, which may sleep, to serialize the file position.
    offset: Mutex<u64>,
    /// `flock` key held by this description, released when it is destroyed.
    flock_key: SpinLock<Option<(u64, u64)>>,
    /// Whether an inotify watch could see this file's events, cached as
    /// `generation << 1 | watched` against the inotify watch-set generation.
    watched: AtomicU64,
    /// Whether the file is on a read-only mount, cached in the same way
    /// against the generation of the mount tables.
    read_only: AtomicU64,
    /// Epoll instances with an interest in this file.
    epolls: SpinLock<Vec<Weak<EpollInstance>>>,
    /// Of a regular file that is open for writing.
    _writer: Option<super::WriteAccess>,
    /// For `permission::remove_privileges`.
    unprivileged: AtomicU64,
    charge: Option<FileCharge>,
}

const KINDS: [InodeKind; 7] = [
    InodeKind::Regular,
    InodeKind::Directory,
    InodeKind::CharDevice,
    InodeKind::BlockDevice,
    InodeKind::Symlink,
    InodeKind::Fifo,
    InodeKind::Socket,
];

impl Drop for OpenFile {
    fn drop(&mut self) {
        // Linux eventpoll_release().
        for epoll in core::mem::take(&mut *self.epolls.lock()) {
            if let Some(epoll) = epoll.upgrade() {
                epoll.release(self);
            }
        }
        if let Some(key) = *self.flock_key.lock() {
            crate::syscall::flock_release(key, self as *const Self as u64);
        }
        // fsnotify_close(): FMODE_WRITE decides CLOSE_WRITE over CLOSE_NOWRITE.
        use crate::ipc::inotify::{IN_CLOSE_NOWRITE, IN_CLOSE_WRITE};
        let mask = if self.can_write() {
            IN_CLOSE_WRITE
        } else {
            IN_CLOSE_NOWRITE
        };
        self.fsnotify_inode(mask);
    }
}

impl OpenFile {
    pub(crate) fn pipe(&self) -> Option<&PipeEndInode> {
        (&*self.inode as &dyn core::any::Any).downcast_ref()
    }
    pub fn track_flock(&self, key: (u64, u64)) {
        *self.flock_key.lock() = Some(key);
    }

    pub fn new(inode: Arc<dyn Inode>, abs_path: String, flags: u32) -> Self {
        // Anonymous-file producers have an infallible constructor. Defer the
        // ENFILE result (not the reservation) to descriptor installation.
        Self::with_charge(inode, abs_path, flags, FileCharge::reserve().ok())
    }

    pub(super) fn with_charge(
        inode: Arc<dyn Inode>,
        abs_path: String,
        flags: u32,
        charge: Option<FileCharge>,
    ) -> Self {
        Self {
            charge,
            socket_net: None,
            inode,
            abs_path,
            mount: None,
            notification_fd: false,
            event_identity: None,
            flags: AtomicU32::new(flags),
            kind: AtomicU8::new(0),
            offset: Mutex::new(0),
            flock_key: SpinLock::new(None),
            watched: AtomicU64::new(0),
            // No generation has this value.
            read_only: AtomicU64::new(u64::MAX),
            epolls: SpinLock::new(Vec::new()),
            _writer: None,
            unprivileged: AtomicU64::new(0),
        }
    }

    pub(crate) fn in_socket_namespace(mut self) -> Self {
        self.socket_net = Some(crate::sched::ns::current_ns_proxy().net.clone());
        self
    }

    /// Keep the file from being executed while it is open.
    pub(super) fn writing(mut self, writer: super::WriteAccess) -> Self {
        self._writer = Some(writer);
        self
    }

    /// Set the size of a file that is open for writing (Linux `do_ftruncate`).
    pub fn truncate(&self, length: u64) -> Result<(), VfsError> {
        if !self.can_write() || self.kind()? != InodeKind::Regular {
            return Err(VfsError::InvalidArgument);
        }
        self.check_write()?;
        self.inode.truncate(length)
    }

    /// An epoll instance got its first or another interest in this file.
    pub(crate) fn watched_by(&self, epoll: Weak<EpollInstance>) {
        let mut epolls = self.epolls.lock();
        epolls.retain(|other| other.strong_count() != 0 && !other.ptr_eq(&epoll));
        epolls.push(epoll);
    }

    /// An epoll instance has no more interest in this file.
    pub(crate) fn unwatched_by(&self, epoll: &Arc<EpollInstance>) {
        self.epolls
            .lock()
            .retain(|other| !core::ptr::eq(other.as_ptr(), Arc::as_ptr(epoll)));
    }

    pub fn kind(&self) -> Result<InodeKind, VfsError> {
        let known = self.kind.load(Ordering::Relaxed) as usize;
        if known != 0 {
            return Ok(KINDS[known - 1]);
        }
        let kind = self.inode.metadata()?.kind;
        let index = KINDS.iter().position(|other| *other == kind);
        self.kind
            .store(index.map_or(0, |index| index as u8 + 1), Ordering::Relaxed);
        Ok(kind)
    }

    /// Fill the caches of a file that was just opened.
    pub(super) fn prime(&self, kind: InodeKind) {
        if kind == InodeKind::Regular && self.can_write() {
            self.on_read_only_mount();
        }
    }

    /// Whether a file event on this description reaches any inotify watch.
    /// `fsnotify_file()` never reports for `O_PATH` descriptors.
    fn fsnotify_wanted(&self) -> bool {
        use crate::ipc::inotify;
        if !self.abs_path.starts_with('/') || self.flags() & abi::O_PATH != 0 {
            return false;
        }
        let generation = inotify::generation();
        let cached = self.watched.load(Ordering::Acquire);
        if cached >> 1 == generation {
            return cached & 1 != 0;
        }
        let watched = inotify::watched(&self.abs_path);
        self.watched
            .store(generation << 1 | u64::from(watched), Ordering::Release);
        watched
    }

    /// Report a file event on this description (`fsnotify_file()`).
    pub fn fsnotify(&self, mask: u32) {
        crate::ipc::fanotify::notify(self, mask);
        if self.fsnotify_wanted() {
            crate::ipc::inotify::notify(&self.abs_path, mask);
        }
    }

    /// [`Self::fsnotify`], adding `IN_ISDIR` for a directory.
    pub fn fsnotify_inode(&self, mask: u32) {
        crate::ipc::fanotify::notify(self, mask);
        if self.fsnotify_wanted() {
            crate::ipc::inotify::notify_inode(&self.abs_path, mask, &*self.inode);
        }
    }

    pub fn flags(&self) -> u32 {
        self.flags.load(Ordering::Acquire)
    }

    pub fn set_flags(&self, new_flags: u32) -> Result<(), VfsError> {
        let update = |old: u32| (old & abi::O_ACCMODE) | (new_flags & !abi::O_ACCMODE);
        let updated = match self
            .flags
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| Some(update(old)))
        {
            Ok(old) | Err(old) => update(old),
        };
        if let Some(pipe) = self.pipe() {
            pipe.set_direct(updated & abi::O_DIRECT != 0);
        }
        self.inode.set_nonblock(updated & abi::O_NONBLOCK != 0)
    }

    pub fn offset(&self) -> u64 {
        *self.offset.lock()
    }

    pub fn can_read(&self) -> bool {
        let flags = self.flags();
        if flags & abi::O_PATH != 0 {
            return false;
        }
        let mode = flags & abi::O_ACCMODE;
        mode == abi::O_RDONLY || mode == abi::O_RDWR
    }

    pub fn can_write(&self) -> bool {
        let flags = self.flags();
        if flags & abi::O_PATH != 0 {
            return false;
        }
        let mode = flags & abi::O_ACCMODE;
        mode == abi::O_WRONLY || mode == abi::O_RDWR
    }

    fn on_read_only_mount(&self) -> bool {
        if !self.abs_path.starts_with('/') {
            return false;
        }
        let generation = super::mount_generation();
        let cached = self.read_only.load(Ordering::Acquire);
        if cached >> 1 == generation {
            return cached & 1 != 0;
        }
        let read_only = super::path_read_only(&self.abs_path);
        self.read_only
            .store(generation << 1 | u64::from(read_only), Ordering::Release);
        read_only
    }

    /// Kind of the file if it may be read.
    fn check_read(&self) -> Result<InodeKind, VfsError> {
        if !self.can_read() {
            return Err(VfsError::BadFileDescriptor);
        }
        match self.kind()? {
            InodeKind::Directory => Err(VfsError::IsADirectory),
            kind => Ok(kind),
        }
    }

    /// Kind of the file if it may be written.
    fn check_write(&self) -> Result<InodeKind, VfsError> {
        if !self.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        match self.kind()? {
            InodeKind::Directory => Err(VfsError::IsADirectory),
            InodeKind::Regular if self.on_read_only_mount() => Err(VfsError::ReadOnlyFs),
            InodeKind::Regular => {
                super::permission::remove_privileges(&*self.inode, &self.unprivileged)?;
                Ok(InodeKind::Regular)
            }
            kind => Ok(kind),
        }
    }

    /// Read at the file position with `read`, which gets the offset and may
    /// decline with `None`.
    fn read_with(
        &self,
        read: impl FnOnce(u64) -> Option<Result<usize, VfsError>>,
    ) -> Option<Result<usize, VfsError>> {
        let kind = match self.check_read() {
            Ok(kind) => kind,
            Err(error) => return Some(Err(error)),
        };
        let result = if matches!(kind, InodeKind::Regular | InodeKind::BlockDevice) {
            let mut offset = self.offset.lock();
            let result = read(*offset)?;
            if let Ok(count) = result {
                *offset = offset.saturating_add(count as u64);
            }
            result
        } else {
            // Sockets, pipes and character devices may block; their inode offset
            // is unused, so never hold the open-file offset lock across the call.
            read(0)?
        };
        // vfs_read(): fsnotify_access() once something was read.
        if result.is_ok_and(|count| count > 0) {
            self.fsnotify(crate::ipc::inotify::IN_ACCESS);
        }
        Some(result)
    }

    pub fn read(&self, buf: &mut [u8]) -> Result<usize, VfsError> {
        self.read_with(|offset| Some(self.inode.read_at(offset, buf)))
            .expect("never declines")
    }

    /// Read straight into `to` if the file can do that, else `None`.
    pub fn read_iter(&self, to: &IoBuffer<'_>, length: usize) -> Option<Result<usize, VfsError>> {
        self.read_with(|offset| self.inode.read_iter(offset, to, length))
    }

    /// Write at the file position with `write`, like `read_with`.
    fn write_with(
        &self,
        write: impl FnOnce(u64) -> Option<Result<usize, VfsError>>,
    ) -> Option<Result<usize, VfsError>> {
        let kind = match self.check_write() {
            Ok(kind) => kind,
            Err(error) => return Some(Err(error)),
        };
        let result = if matches!(kind, InodeKind::Regular | InodeKind::BlockDevice) {
            let mut offset = self.offset.lock();
            if self.flags() & abi::O_APPEND != 0 {
                match self.inode.metadata() {
                    Ok(meta) => *offset = meta.size,
                    Err(error) => return Some(Err(error)),
                }
            }
            let result = write(*offset)?;
            if let Ok(count) = result {
                *offset = offset.saturating_add(count as u64);
            }
            result
        } else {
            // Blocking socket/pipe writes must not hold up other users of the position.
            write(0)?
        };
        // vfs_write(): fsnotify_modify() once something was written.
        if result.is_ok_and(|count| count > 0) {
            self.fsnotify(crate::ipc::inotify::IN_MODIFY);
        }
        Some(result)
    }

    pub fn write(&self, buf: &[u8]) -> Result<usize, VfsError> {
        self.write_with(|offset| Some(self.inode.write_at(offset, buf)))
            .expect("never declines")
    }

    /// Write straight from `from` if the file can do that, else `None`.
    pub fn write_iter(
        &self,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        self.write_with(|offset| self.inode.write_iter(offset, from, length))
    }

    fn check_seekable(kind: InodeKind) -> Result<(), VfsError> {
        if matches!(
            kind,
            InodeKind::Fifo | InodeKind::Socket | InodeKind::CharDevice
        ) {
            return Err(VfsError::IllegalSeek);
        }
        Ok(())
    }

    pub fn pread(&self, pos: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        Self::check_seekable(self.check_read()?)?;
        let n = self.inode.read_at(pos, buf)?;
        if n > 0 {
            self.fsnotify(crate::ipc::inotify::IN_ACCESS);
        }
        Ok(n)
    }

    /// `pread` straight into `to` if the file can do that, else `None`.
    pub fn pread_iter(
        &self,
        pos: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        if let Err(error) = self.check_read().and_then(Self::check_seekable) {
            return Some(Err(error));
        }
        let result = self.inode.read_iter(pos, to, length)?;
        if result.is_ok_and(|count| count > 0) {
            self.fsnotify(crate::ipc::inotify::IN_ACCESS);
        }
        Some(result)
    }

    pub fn pwrite(&self, pos: u64, buf: &[u8]) -> Result<usize, VfsError> {
        Self::check_seekable(self.check_write()?)?;
        let n = self.inode.write_at(pos, buf)?;
        if n > 0 {
            self.fsnotify(crate::ipc::inotify::IN_MODIFY);
        }
        Ok(n)
    }

    /// `pwrite` straight from `from` if the file can do that, else `None`.
    pub fn pwrite_iter(
        &self,
        pos: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        if let Err(error) = self.check_write().and_then(Self::check_seekable) {
            return Some(Err(error));
        }
        let result = self.inode.write_iter(pos, from, length)?;
        if result.is_ok_and(|count| count > 0) {
            self.fsnotify(crate::ipc::inotify::IN_MODIFY);
        }
        Some(result)
    }

    pub fn seek(&self, offset: i64, whence: u32) -> Result<u64, VfsError> {
        let meta = self.inode.metadata()?;
        if matches!(meta.kind, InodeKind::Fifo | InodeKind::Socket) {
            return Err(VfsError::IllegalSeek);
        }
        if meta.kind == InodeKind::CharDevice {
            return self.inode.seek(offset, whence);
        }
        let mut cur = self.offset.lock();
        let base: i64 = match whence {
            abi::SEEK_SET => 0,
            abi::SEEK_CUR => *cur as i64,
            abi::SEEK_END => meta.size as i64,
            _ => return Err(VfsError::InvalidArgument),
        };
        let target = base.checked_add(offset).ok_or(VfsError::InvalidArgument)?;
        if target < 0 {
            return Err(VfsError::InvalidArgument);
        }
        *cur = target as u64;
        Ok(*cur)
    }

    pub fn getdents(
        &self,
        out_buf: &mut [u8],
        legacy: bool,
        copy: impl FnOnce(&[u8]) -> Result<(), VfsError>,
    ) -> Result<usize, VfsError> {
        let entries: Vec<DirEntry> = super::readdir_with_mounts(&self.abs_path, &self.inode)?;
        // iterate_dir(): fsnotify_access() on every pass over a live directory.
        self.fsnotify(crate::ipc::inotify::IN_ACCESS | crate::ipc::inotify::IN_ISDIR);
        // Directory cookies are shared by getdents, getdents64 and lseek.
        let mut cursor = self.offset.lock();
        let index = *cursor as usize;
        if index >= entries.len() {
            return Ok(0);
        }
        let (written, consumed) = abi::encode_dirents(&entries, index, out_buf, legacy);
        if written == 0 {
            return Err(VfsError::InvalidArgument);
        }
        copy(&out_buf[..written])?;
        *cursor += consumed as u64;
        Ok(written)
    }
}

#[derive(Clone)]
pub struct FdEntry {
    pub file: Arc<OpenFile>,
    pub cloexec: bool,
}

/// Per-process file descriptor table (`struct files_struct`).  The working
/// directory lives in the task's separate `FsContext` (`struct fs_struct`).
///
/// Entries are never dropped in here, because the table is used with a
/// spinlock held and closing a file may sleep: every method that removes one
/// returns it.
#[derive(Clone)]
pub struct FileDescriptorTable {
    entries: Vec<Option<FdEntry>>,
    /// One bit per entry, set while it is in use.
    used: Vec<u64>,
    /// No descriptor below this one is free (Linux `next_fd`).
    next_free: usize,
}

/// A table as tasks share it. Lookups, which vastly outnumber changes, run in
/// parallel.
pub type SharedFdTable = Arc<RwLock<FileDescriptorTable>>;

impl Default for FileDescriptorTable {
    fn default() -> Self {
        Self::new_with_stdio()
    }
}

impl FileDescriptorTable {
    pub(super) fn open_files(&self) -> impl Iterator<Item = &Arc<OpenFile>> {
        self.entries.iter().flatten().map(|entry| &entry.file)
    }

    pub fn new_with_stdio() -> Self {
        let console: Arc<dyn Inode> = Arc::new(ConsoleInode::new());
        let stdin = Arc::new(OpenFile::with_charge(
            console.clone(),
            String::from("/dev/console"),
            abi::O_RDONLY,
            Some(FileCharge::console()),
        ));
        let stdout = Arc::new(OpenFile::with_charge(
            console.clone(),
            String::from("/dev/console"),
            abi::O_WRONLY,
            Some(FileCharge::console()),
        ));
        let stderr = Arc::new(OpenFile::with_charge(
            console,
            String::from("/dev/console"),
            abi::O_WRONLY,
            Some(FileCharge::console()),
        ));

        let mut table = Self::empty();
        table.entries.reserve(16);
        for (fd, file) in [stdin, stdout, stderr].into_iter().enumerate() {
            table
                .store(
                    fd,
                    FdEntry {
                        file,
                        cloexec: false,
                    },
                )
                .expect("room for the standard descriptors");
        }
        table
    }

    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            used: Vec::new(),
            next_free: 0,
        }
    }

    pub fn snapshot(&self) -> Vec<(usize, FdEntry)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.clone().map(|e| (i, e)))
            .collect()
    }

    /// Put `entry` at `fd` and return what was there.
    fn store(&mut self, fd: usize, entry: FdEntry) -> Result<Option<FdEntry>, VfsError> {
        if entry.file.charge.is_none() {
            return Err(VfsError::FileTableFull);
        }
        if fd >= self.entries.len() {
            let words = fd / 64 + 1;
            self.used
                .try_reserve(words.saturating_sub(self.used.len()))
                .map_err(|_| VfsError::NoMemory)?;
            self.entries
                .try_reserve(fd + 1 - self.entries.len())
                .map_err(|_| VfsError::NoMemory)?;
            if words > self.used.len() {
                self.used.resize(words, 0);
            }
            self.entries.resize_with(fd + 1, || None);
        }
        self.used[fd / 64] |= 1 << (fd % 64);
        if fd == self.next_free {
            self.next_free += 1;
        }
        Ok(self.entries[fd].replace(entry))
    }

    fn remove(&mut self, fd: usize) -> Option<FdEntry> {
        let entry = self.entries.get_mut(fd)?.take()?;
        self.used[fd / 64] &= !(1 << (fd % 64));
        self.next_free = self.next_free.min(fd);
        Some(entry)
    }

    /// Lowest descriptor at or above `start` that is not in use.
    fn find_free(&self, start: usize) -> usize {
        let start = start.max(self.next_free);
        let mut word = start / 64;
        let mut skip = !0 << (start % 64);
        while let Some(used) = self.used.get(word) {
            let free = !used & skip;
            if free != 0 {
                return word * 64 + free.trailing_zeros() as usize;
            }
            word += 1;
            skip = !0;
        }
        start.max(word * 64)
    }

    /// Remove and return the entries marked close-on-exec.
    #[must_use]
    pub fn close_on_exec(&mut self) -> Vec<FdEntry> {
        let marked: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.as_ref().is_some_and(|entry| entry.cloexec))
            .map(|(fd, _)| fd)
            .collect();
        marked
            .into_iter()
            .filter_map(|fd| self.remove(fd))
            .collect()
    }

    pub fn take_all(&mut self) -> Vec<Option<FdEntry>> {
        self.used.clear();
        self.next_free = 0;
        core::mem::take(&mut self.entries)
    }

    /// One past the highest descriptor slot the table has ever grown to.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, fd: usize) -> Option<FdEntry> {
        self.entries.get(fd).and_then(|slot| slot.clone())
    }

    /// Lowest free descriptor at or above `min_fd` and below the caller's
    /// `RLIMIT_NOFILE` (Linux `alloc_fd`): `EMFILE` when none is left, and
    /// `EINVAL` for an `F_DUPFD` floor at or past the limit.
    pub fn alloc_fd(&mut self, min_fd: usize, entry: FdEntry) -> Result<usize, VfsError> {
        let end = fd_limit();
        if min_fd >= end {
            return Err(if min_fd == 0 {
                VfsError::TooManyOpenFiles
            } else {
                VfsError::InvalidArgument
            });
        }
        let fd = self.find_free(min_fd);
        if min_fd <= self.next_free {
            self.next_free = fd;
        }
        if fd >= end {
            return Err(VfsError::TooManyOpenFiles);
        }
        self.store(fd, entry)?;
        Ok(fd)
    }

    /// `dup2`/`dup3` target: `EBADF` at or past the caller's `RLIMIT_NOFILE`.
    /// Returns the entry that was replaced.
    pub fn insert_at(&mut self, fd: usize, entry: FdEntry) -> Result<Option<FdEntry>, VfsError> {
        if fd >= fd_limit() {
            return Err(VfsError::BadFileDescriptor);
        }
        self.store(fd, entry)
    }

    pub fn set_cloexec(&mut self, fd: usize, cloexec: bool) -> Result<(), VfsError> {
        let slot = self
            .entries
            .get_mut(fd)
            .and_then(|s| s.as_mut())
            .ok_or(VfsError::BadFileDescriptor)?;
        slot.cloexec = cloexec;
        Ok(())
    }

    /// Remove and return an entry, to be dropped without the table's lock.
    pub fn close(&mut self, fd: usize) -> Result<FdEntry, VfsError> {
        self.remove(fd).ok_or(VfsError::BadFileDescriptor)
    }
}

/// Give the current task a descriptor for a file: the lowest free one from
/// `min_fd` on.
pub fn install(min_fd: usize, entry: FdEntry) -> Result<usize, VfsError> {
    let table = super::current_fd_table();
    // If this fails, `entry` still owns the file when the lock is released.
    let result = table.write().alloc_fd(min_fd, entry.clone());
    drop(entry);
    result
}

/// Close a descriptor of the current task.
pub fn close(fd: usize) -> Result<(), VfsError> {
    let table = super::current_fd_table();
    let entry = table.write().close(fd)?;
    drop(entry);
    Ok(())
}

/*
 *
 *       src/vfs/mod.rs
 *       Linux ABI Virtual File System (VFS) core, mount table and path resolution
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Industrial-grade VFS subsystem providing mount management, symlink-aware path
//! resolution, per-task file descriptor tables, RamFS (`/`), DevFS (`/dev`),
//! ProcFS (`/proc`), and FAT32 (`/mnt`).

pub mod abi;
pub mod acl;
pub mod autofs;
pub mod cgroup;
pub mod dcache;
pub mod devfs;
pub mod devtmpfs;
pub mod ext4;
pub mod fat32;
pub mod fd;
pub mod fifo;
pub mod fuse;
use crate::syscall::landlock as ll;
pub mod inode;
pub mod overlay;
pub mod path;
pub mod permission;
pub mod pipe;
pub mod procfs;
#[cfg(feature = "boot-self-test")]
pub mod pseudo_test;
pub mod pseudofs;
pub mod quota;
pub mod ramfs;
pub mod rootfs;
pub mod special;
pub mod sysfs;
pub mod tree;

mod boot;
mod lookup;
mod mount;
#[cfg(feature = "boot-self-test")]
mod self_test;

use boot::ext4_superblock;
pub use boot::{init, start_services};
pub use lookup::*;
pub use mount::*;
#[cfg(feature = "boot-self-test")]
pub use self_test::run_self_test;

pub use fd::{FdEntry, FileDescriptorTable, OpenFile, SharedFdTable};
pub use fifo::FifoInode;
pub use inode::{CacheMode, DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError};
pub use path::{normalize_path, split_parent_name};
pub use permission::{DenyWrite, WriteAccess};
pub use pipe::{create_pipe_pair, create_pipe_pair_with_flags};

use permission::{Birth, MAY_EXEC, MAY_READ, MAY_WRITE, Subject};

use crate::{
    block, kinfo, kwarn, sched,
    sync::{RwLock, SpinLock},
};
use alloc::{
    borrow::Cow,
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

const MAX_SYMLINK_DEPTH: usize = 40;

/// `struct fs_struct`: per-process working directory, root and umask.  Threads
/// created without CLONE_FS get a copy, with it share this object.
pub struct FsContext {
    pub cwd: String,
    pub root: String,
    pub umask: u32,
}

impl FsContext {
    pub fn new() -> Self {
        Self {
            cwd: String::from("/"),
            root: String::from("/"),
            umask: 0o022,
        }
    }
}

impl Default for FsContext {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for FsContext {
    fn clone(&self) -> Self {
        Self {
            cwd: self.cwd.clone(),
            root: self.root.clone(),
            umask: self.umask,
        }
    }
}

static KERNEL_FS: SpinLock<Option<Arc<SpinLock<FsContext>>>> = SpinLock::new(None);

/// Kernel fallback context for early boot and kernel threads.
pub fn kernel_fs() -> Arc<SpinLock<FsContext>> {
    let mut guard = KERNEL_FS.lock();
    if let Some(fs) = guard.as_ref() {
        return fs.clone();
    }
    let fs = Arc::new(SpinLock::new(FsContext::new()));
    *guard = Some(fs.clone());
    fs
}

pub fn current_fs() -> Arc<SpinLock<FsContext>> {
    sched::current_fs().unwrap_or_else(kernel_fs)
}

pub fn current_cwd() -> String {
    current_fs().lock().cwd.clone()
}

pub fn set_current_cwd(path: String) {
    current_fs().lock().cwd = path;
}

pub fn current_umask() -> u32 {
    current_fs().lock().umask
}

pub fn current_root() -> String {
    current_fs().lock().root.clone()
}

/// Normalize a path against a task's chroot root. Paths already inside the
/// root are accepted as real paths so callers may pass either user-visible or
/// resolved absolute paths.
pub fn normalize_rooted(path: &str, root: &str) -> String {
    rooted(path, root).into_owned()
}

/// `normalize_rooted` that leaves a path alone which already has that form, as
/// those handed from one step of a lookup to the next do.
fn rooted<'a>(path: &'a str, root: &str) -> Cow<'a, str> {
    let root = if path::is_normalized(root) {
        Cow::Borrowed(root)
    } else {
        Cow::Owned(normalize_path("/", root))
    };
    if root == "/" || path_is_under(path, &root) {
        return if path::is_normalized(path) {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(normalize_path("/", path))
        };
    }
    Cow::Owned(normalize_path(
        &root,
        path.strip_prefix('/').unwrap_or(path),
    ))
}

static KERNEL_FD_TABLE: SpinLock<Option<SharedFdTable>> = SpinLock::new(None);

/// Return the current task's file descriptor table, or the kernel fallback table.
pub fn current_fd_table() -> SharedFdTable {
    if let Some(tbl) = sched::current_fd_table() {
        return tbl;
    }
    let mut guard = KERNEL_FD_TABLE.lock();
    if let Some(tbl) = guard.as_ref() {
        return tbl.clone();
    }
    let tbl = Arc::new(RwLock::new(FileDescriptorTable::new_with_stdio()));
    *guard = Some(tbl.clone());
    tbl
}

/// Publish a newly created inode into the dentry and inode caches.
fn publish_created(mount: &MountEntry, parent_ino: u64, name: &str, inode: &Arc<dyn Inode>) {
    if mount.root_dir.is_none() {
        return;
    }
    let Ok(meta) = inode.metadata() else {
        return;
    };
    dcache::publish(
        &dcache::DentryKey::new(mount.sb.id, parent_ino, name),
        dcache::Entry {
            inode: inode.clone(),
            ino: meta.ino,
            kind: meta.kind,
        },
    );
}

/// Tell the caches about an entry that was created in a directory without one
/// of the functions here. `parent_path` is the resolved path of `parent`.
pub fn entry_created(
    parent_path: &str,
    parent: &Arc<dyn Inode>,
    name: &str,
    created: &Arc<dyn Inode>,
) -> Result<(), VfsError> {
    let (mount, _) = find_mount(parent_path)?;
    publish_created(&mount, parent.metadata()?.ino, name, created);
    Ok(())
}

/// Open a file by absolute path and `O_*` flags.
pub fn open_abs<'a>(
    abs_path: impl Into<PathRef<'a>>,
    flags: u32,
    mode: u32,
) -> Result<Arc<OpenFile>, VfsError> {
    open_abs_opts(
        abs_path,
        flags,
        mode,
        &LookupOptions {
            root: current_root(),
            ..LookupOptions::default()
        },
    )
}

/// Open an already-resolved inode. Callers must have applied the path
/// resolution policy before reaching this point.
pub fn open_inode(
    inode: Arc<dyn Inode>,
    final_path: String,
    flags: u32,
) -> Result<Arc<OpenFile>, VfsError> {
    open_inode_inner(
        inode,
        final_path,
        flags,
        Opening::Existing,
        None,
        fd::FileCharge::reserve()?,
    )
}

/// Keep the original mount for openat(dirfd, "."), even after detach.
pub fn reopen_file(file: &OpenFile, flags: u32) -> Result<Arc<OpenFile>, VfsError> {
    open_inode_inner(
        file.inode.clone(),
        file.abs_path.clone(),
        flags,
        Opening::Existing,
        file.mount.clone(),
        fd::FileCharge::reserve()?,
    )
}

/// Open a program to execute it (Linux `do_open_execat`): it need not be
/// readable for that.
pub fn open_exec(path: &str) -> Result<Arc<OpenFile>, VfsError> {
    let (inode, resolved) = lookup_abs(path, true)?;
    open_exec_inode(inode, resolved)
}

pub(crate) fn open_exec_inode(
    inode: Arc<dyn Inode>,
    resolved: String,
) -> Result<Arc<OpenFile>, VfsError> {
    if inode.metadata()?.kind == InodeKind::Symlink {
        return Err(VfsError::TooManySymlinks);
    }
    if inode.metadata()?.kind != InodeKind::Regular
        || find_mount(&resolved)?.0.flags & abi::MS_NOEXEC != 0
    {
        return Err(VfsError::PermissionDenied);
    }
    open_inode_inner(
        inode,
        resolved,
        abi::O_RDONLY,
        Opening::Program,
        None,
        fd::FileCharge::reserve()?,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Opening {
    Existing,
    Notification,
    /// Whoever creates a file may open it however they like.
    Created,
    Program,
}

/// `may_open`: what the open flags ask for.
fn may_open(inode: &dyn Inode, meta: &Stat, flags: u32, opening: Opening) -> Result<(), VfsError> {
    let mut want = match flags & abi::O_ACCMODE {
        _ if matches!(opening, Opening::Created | Opening::Program) => 0,
        abi::O_RDONLY => MAY_READ,
        abi::O_WRONLY => MAY_WRITE,
        _ => MAY_READ | MAY_WRITE,
    };
    if opening == Opening::Existing && flags & abi::O_TRUNC != 0 {
        want |= MAY_WRITE;
    }
    if opening == Opening::Program {
        want = MAY_EXEC;
    }
    if meta.kind == InodeKind::Directory && want & MAY_WRITE != 0 {
        return Err(VfsError::IsADirectory);
    }
    if want != 0
        && let Some(subject) = Subject::current()
    {
        subject.check(inode, meta, want)?;
    }
    if flags & abi::O_NOATIME != 0 && !permission::owner_or_capable(meta) {
        return Err(VfsError::NotPermitted);
    }
    Ok(())
}

/// Linux devcgroup_inode_permission / devcgroup_inode_mknod. Device
/// numbers are stored in the stat(2) encoding, not as a packed dev_t.
pub(crate) fn device_permission(kind: InodeKind, rdev: u64, access: u32) -> Result<(), VfsError> {
    use crate::bpf::cgroup as cg;
    let ty = match kind {
        InodeKind::CharDevice => cg::BPF_DEVCG_DEV_CHAR,
        InodeKind::BlockDevice => cg::BPF_DEVCG_DEV_BLOCK,
        _ => return Ok(()),
    };
    cg::check_device(ty, abi::major(rdev) as u32, abi::minor(rdev) as u32, access)
        .map_err(|_| VfsError::NotPermitted)
}

pub(crate) fn open_notification(
    inode: Arc<dyn Inode>,
    path: String,
    mount: Arc<MountEntry>,
    flags: u32,
) -> Result<Arc<OpenFile>, VfsError> {
    open_inode_inner(
        inode,
        path,
        flags,
        Opening::Notification,
        Some(mount),
        fd::FileCharge::reserve()?,
    )
}

fn open_inode_inner(
    inode: Arc<dyn Inode>,
    final_path: String,
    flags: u32,
    opening: Opening,
    mount: Option<Arc<MountEntry>>,
    charge: fd::FileCharge,
) -> Result<Arc<OpenFile>, VfsError> {
    let mount = mount.or_else(|| find_mount(&final_path).ok().map(|(m, _)| m));
    let path_op = (flags & abi::O_PATH) != 0;
    let create = (flags & abi::O_CREAT) != 0;
    let excl = (flags & abi::O_EXCL) != 0;
    let trunc = (flags & abi::O_TRUNC) != 0;
    let must_dir = (flags & abi::O_DIRECTORY) != 0;
    let nofollow = (flags & abi::O_NOFOLLOW) != 0;
    if (flags & abi::O_TMPFILE) == abi::O_TMPFILE {
        return Err(VfsError::NotSupported);
    }
    if path_op && create {
        return Err(VfsError::InvalidArgument);
    }
    let meta = inode.metadata()?;
    if meta.kind == InodeKind::Symlink {
        if path_op && nofollow {
            let mut file = OpenFile::with_charge(inode, final_path, flags, Some(charge));
            file.mount = mount;
            return Ok(Arc::new(file));
        }
        if nofollow || excl {
            return Err(VfsError::TooManySymlinks);
        }
    }
    // Linux do_o_path pins a socket inode without invoking its open operation.
    if !path_op && meta.kind == InodeKind::Socket {
        return Err(VfsError::NoSuchDeviceOrAddress);
    }
    let acc = flags & abi::O_ACCMODE;
    if !path_op {
        let mut rights = if opening == Opening::Program {
            ll::EXEC
        } else if meta.kind == InodeKind::Directory {
            ll::READ_DIR
        } else if acc == abi::O_WRONLY {
            ll::WRITE
        } else if acc == abi::O_RDWR {
            ll::READ | ll::WRITE
        } else {
            ll::READ
        };
        if trunc {
            rights |= ll::WRITE;
        }
        ll::check(&final_path, meta.ino, rights)?;
    }
    if !path_op && meta.rdev != 0 {
        use crate::bpf::cgroup::{BPF_DEVCG_ACC_READ as READ, BPF_DEVCG_ACC_WRITE as WRITE};
        let mut access = match acc {
            abi::O_RDONLY => READ,
            abi::O_WRONLY => WRITE,
            _ => READ | WRITE,
        };
        if trunc {
            access |= WRITE;
        }
        device_permission(meta.kind, meta.rdev, access)?;
    }
    if !path_op && crate::bpf::lsm::hooks_enabled() {
        let magic = mount
            .as_ref()
            .and_then(|m| m.fs.statfs().ok())
            .map(|s| s.magic)
            .unwrap_or(0);
        crate::bpf::lsm::file_open(magic)?;
    }
    if !path_op {
        autofs::touch_path(&final_path);
    }
    if must_dir && meta.kind != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    if !path_op {
        may_open(&*inode, &meta, flags, opening)?;
    }
    // A filesystem-stored special file opens the driver owning its rdev
    // (Linux chrdev_open/blkdev_open); MS_NODEV mounts refuse device access.
    let inode = if !path_op && inode.device_special() {
        if mount
            .as_ref()
            .is_some_and(|mount| mount.flags & abi::MS_NODEV != 0)
        {
            return Err(VfsError::PermissionDenied);
        }
        match crate::device::alias(meta.rdev, meta.kind, meta.mode) {
            Ok(node) => node,
            Err(VfsError::NoDevice) => return Err(VfsError::NoSuchDeviceOrAddress),
            Err(error) => return Err(error),
        }
    } else {
        inode
    };
    let regular = !path_op && meta.kind == InodeKind::Regular;
    let truncate = regular && trunc && opening == Opening::Existing;
    let writes = matches!(acc, abi::O_WRONLY | abi::O_RDWR);
    // Neither is possible while the file is being executed.
    let writer = if regular && (writes || truncate) {
        Some(WriteAccess::new(&inode)?)
    } else {
        None
    };
    if truncate {
        permission::remove_privileges(&*inode, &AtomicU64::new(0))?;
        inode.truncate(0)?;
    }
    let inode = if path_op {
        inode
    } else {
        inode.open(flags)?.unwrap_or(inode)
    };
    let mut file = OpenFile::with_charge(inode, final_path, flags, Some(charge));
    file.mount = mount;
    file.notification_fd = opening == Opening::Notification;
    file.event_identity = Some((meta.ino, meta.kind == InodeKind::Directory));
    let file = Arc::new(match writer.filter(|_| writes) {
        Some(writer) => file.writing(writer),
        None => file,
    });
    // Settle in the opener's namespace whether the mount is writable.
    file.prime(meta.kind);
    // do_open(): vfs_open() reports fsnotify_open(), then handle_truncate()'s
    // notify_change(ATTR_SIZE) reports FS_MODIFY. O_PATH reports neither.
    if !path_op {
        use crate::ipc::inotify::{IN_ISDIR, IN_MODIFY, IN_OPEN};
        let isdir = if meta.kind == InodeKind::Directory {
            IN_ISDIR
        } else {
            0
        };
        file.fsnotify(IN_OPEN | isdir);
        if opening == Opening::Program {
            crate::ipc::fanotify::notify(&file, 0x1000);
        }
        if truncate {
            file.fsnotify(IN_MODIFY);
        }
    }
    Ok(file)
}

fn check_writable(path: &str) -> Result<(), VfsError> {
    if path_read_only(path) {
        Err(VfsError::ReadOnlyFs)
    } else {
        Ok(())
    }
}

pub fn open_abs_opts<'a>(
    abs_path: impl Into<PathRef<'a>>,
    flags: u32,
    mode: u32,
    opts: &LookupOptions,
) -> Result<Arc<OpenFile>, VfsError> {
    // Reserve before lookup, creation, truncation or driver open side effects.
    let charge = fd::FileCharge::reserve()?;
    let mut opts_owned;
    let opts = if opts.root.is_empty() {
        opts_owned = opts.clone();
        opts_owned.root = current_root();
        &opts_owned
    } else {
        opts
    };
    let at = abs_path.into();
    let norm = rooted(
        at.path,
        at.detached
            .map_or_else(|| walk_root(opts, at.origin, at.path), |m| &m.mount_point),
    )
    .into_owned();
    let create = (flags & abi::O_CREAT) != 0;
    let excl = (flags & abi::O_EXCL) != 0;
    let nofollow = (flags & abi::O_NOFOLLOW) != 0;
    let trunc = (flags & abi::O_TRUNC) != 0;
    let acc = flags & abi::O_ACCMODE;
    if flags & abi::O_PATH == 0 && (create || trunc || acc == abi::O_WRONLY || acc == abi::O_RDWR) {
        check_writable(&norm)?;
    }
    let follow = !excl && !nofollow;
    let mut lookup = opts.clone();
    lookup.follow_final = follow;

    let (inode, final_path, newly_created, mount) = match lookup_with_mount(at.with(&norm), &lookup)
    {
        Ok((ino, p, mount)) => {
            if create && excl {
                return Err(VfsError::AlreadyExists);
            }
            (ino, p, false, mount)
        }
        Err(VfsError::NotFound) if create => {
            let (parent_path, filename) =
                split_parent_name(&norm).ok_or(VfsError::InvalidArgument)?;
            let parent_lookup = LookupOptions {
                follow_final: true,
                ..lookup.clone()
            };
            let (parent_inode, resolved_parent, mount) =
                lookup_with_mount(at.with(&parent_path), &parent_lookup)?;
            if mount.flags & abi::MS_RDONLY != 0 {
                return Err(VfsError::ReadOnlyFs);
            }
            permission::may_create(&*parent_inode)?;
            let parent_meta = parent_inode.metadata()?;
            let birth = Birth::new(&*parent_inode, InodeKind::Regular, mode)?;
            ll::check(
                &resolved_parent,
                parent_meta.ino,
                ll::make(InodeKind::Regular),
            )?;
            let created = parent_inode.create(&filename, InodeKind::Regular, birth.mode)?;
            birth.settle(&*created)?;
            publish_created(&mount, parent_meta.ino, &filename, &created);
            crate::ipc::inotify::created(&norm, false);
            (created, norm, true, mount)
        }
        Err(e) => return Err(e),
    };
    if create
        && !newly_created
        && let Some(task) = sched::current()
    {
        let file = inode.metadata()?;
        let level = match file.kind {
            InodeKind::Regular => procfs::REGULAR.get(),
            InodeKind::Fifo => procfs::FIFOS.get(),
            _ => 0,
        };
        if level != 0
            && file.uid != task.credentials().fsuid
            && let Some((path, _)) = split_parent_name(&final_path)
        {
            let dir = lookup_abs(&path, true)?.0.metadata()?;
            if dir.mode & 0o1000 != 0
                && dir.uid != file.uid
                && (dir.mode & 2 != 0 || (level == 2 && dir.mode & 0o020 != 0))
            {
                return Err(VfsError::PermissionDenied);
            }
        }
    }
    let opening = if newly_created {
        Opening::Created
    } else {
        Opening::Existing
    };
    if flags & abi::O_PATH == 0
        && (create || trunc || acc == abi::O_WRONLY || acc == abi::O_RDWR)
        && mount.flags & abi::MS_RDONLY != 0
    {
        return Err(VfsError::ReadOnlyFs);
    }
    open_inode_inner(inode, final_path, flags, opening, Some(mount), charge)
}

/// Create a persistent filesystem entry for a pathname socket.
pub fn create_socket_abs<'a>(abs_path: impl Into<PathRef<'a>>) -> Result<(), VfsError> {
    let at = abs_path.into();
    let norm = normalize_path("/", at.path);
    check_writable(&norm)?;
    let (parent_path, name) = split_parent_name(&norm).ok_or(VfsError::InvalidArgument)?;
    let (parent, parent_path) = lookup_abs(at.with(&parent_path), true)?;
    permission::may_create(&*parent)?;
    let parent_meta = parent.metadata()?;
    let mount = find_mount(&parent_path)?.0;
    let birth = Birth::new(&*parent, InodeKind::Socket, 0o777)?;
    ll::check(&parent_path, parent_meta.ino, ll::make(InodeKind::Socket))?;
    let created = parent.create(&name, InodeKind::Socket, birth.mode)?;
    birth.settle(&*created)?;
    publish_created(&mount, parent_meta.ino, &name, &created);
    crate::ipc::inotify::created(&norm, false);
    Ok(())
}

/// Create a directory at normalized absolute path `abs_path`.
pub fn mkdir_abs<'a>(
    abs_path: impl Into<PathRef<'a>>,
    mode: u32,
) -> Result<Arc<dyn Inode>, VfsError> {
    let at = abs_path.into();
    let norm = normalize_path("/", at.path);
    check_writable(&norm)?;
    if lookup_abs(at.with(&norm), false).is_ok() {
        return Err(VfsError::AlreadyExists);
    }
    let (parent_path, name) = split_parent_name(&norm).ok_or(VfsError::AlreadyExists)?;
    let (parent_inode, parent_path) = lookup_abs(at.with(&parent_path), true)?;
    permission::may_create(&*parent_inode)?;
    let parent_meta = parent_inode.metadata()?;
    let mount = find_mount(&parent_path)?.0;
    let birth = Birth::new(&*parent_inode, InodeKind::Directory, mode & 0o1777)?;
    ll::check(
        &parent_path,
        parent_meta.ino,
        ll::make(InodeKind::Directory),
    )?;
    let created = parent_inode.mkdir(&name, birth.mode)?;
    birth.settle(&*created)?;
    publish_created(&mount, parent_meta.ino, &name, &created);
    crate::ipc::inotify::created(&norm, true);
    Ok(created)
}

/// Link a kernel object inode at `abs_path` inside a bpf filesystem
/// (`bpf_obj_do_pin`): the parent must be a bpffs directory (`EPERM`
/// otherwise, as Linux checks `bpf_dir_iops`), the name must be free.
pub fn bpf_mkobj_abs(abs_path: &str, inode: Arc<dyn Inode>) -> Result<(), VfsError> {
    let norm = normalize_path("/", abs_path);
    let (parent_path, name) = split_parent_name(&norm).ok_or(VfsError::AlreadyExists)?;
    let (parent_inode, parent_resolved) = lookup_abs(&parent_path, true)?;
    let parent_meta = parent_inode.metadata()?;
    if parent_meta.kind != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    if parent_inode.lookup(&name).is_ok() {
        return Err(VfsError::AlreadyExists);
    }
    let (mount, _) = find_mount(&parent_resolved)?;
    if mount.fs_type != "bpf" {
        return Err(VfsError::NotPermitted);
    }
    permission::may_create(&*parent_inode)?;
    check_writable(&norm)?;
    parent_inode.insert_node(&name, inode.clone())?;
    publish_created(&mount, parent_meta.ino, &name, &inode);
    let is_dir = inode
        .metadata()
        .is_ok_and(|meta| meta.kind == InodeKind::Directory);
    crate::ipc::inotify::created(&norm, is_dir);
    Ok(())
}

/// Remove a file or directory at normalized absolute path `abs_path`.
pub fn unlink_abs<'a>(abs_path: impl Into<PathRef<'a>>, remove_dir: bool) -> Result<(), VfsError> {
    let at = abs_path.into();
    let norm = normalize_path("/", at.path);
    check_writable(&norm)?;
    if norm == "/" {
        return Err(VfsError::Busy);
    }
    let (parent_path, name) = split_parent_name(&norm).ok_or(VfsError::InvalidArgument)?;
    let (parent_inode, parent_path) = lookup_abs(at.with(&parent_path), true)?;
    let parent_meta = parent_inode.metadata()?;
    let mount = find_mount(&parent_path)?.0;
    let target_meta = lookup_abs(at.with(&norm), false)
        .ok()
        .and_then(|(inode, _)| inode.metadata().ok());
    match &target_meta {
        Some(victim) => permission::may_delete(&*parent_inode, victim)?,
        // There may be nothing to delete, which is for the filesystem to say.
        None => permission::permission(&*parent_inode, MAY_EXEC)?,
    }
    ll::check(
        &parent_path,
        parent_meta.ino,
        if remove_dir {
            ll::REMOVE_DIR
        } else {
            ll::REMOVE_FILE
        },
    )?;
    let target_ino = target_meta.as_ref().map(|meta| meta.ino);
    if remove_dir {
        parent_inode.rmdir(&name)?;
    } else {
        parent_inode.unlink(&name)?;
        crate::ipc::unix::unbind_path(&norm);
    }
    dcache::invalidate(&dcache::DentryKey::new(mount.sb.id, parent_meta.ino, &name));
    if remove_dir {
        if let Some(ino) = target_ino {
            dcache::invalidate_children(mount.sb.id, ino);
        }
    }
    if let Some(ino) = target_ino {
        dcache::icache_remove(mount.sb.id, ino);
    }
    // Not every filesystem refreshes nlink on unlink: count from before.
    let links = target_meta.map_or(0, |meta| meta.nlink.saturating_sub(1));
    crate::ipc::inotify::unlinked(&norm, remove_dir, links);
    Ok(())
}

/// Create the hard link `new_abs` to the existing file `old_abs`.
pub fn link_abs<'a, 'b>(
    old_abs: impl Into<PathRef<'a>>,
    new_abs: impl Into<PathRef<'b>>,
    follow: bool,
) -> Result<(), VfsError> {
    let (target, target_path) = lookup_abs(old_abs, follow)?;
    let at = new_abs.into();
    let norm = normalize_path("/", at.path);
    check_writable(&norm)?;
    if lookup_abs(at.with(&norm), false).is_ok() {
        return Err(VfsError::AlreadyExists);
    }
    let (parent_path, name) = split_parent_name(&norm).ok_or(VfsError::InvalidArgument)?;
    let (parent_inode, parent_path) = lookup_abs(at.with(&parent_path), true)?;
    // The target may be a mount point itself, so the parents are not enough.
    let mount = find_mount(&parent_path)?.0;
    if mount.id != find_mount(&target_path)?.0.id {
        return Err(VfsError::CrossDevice);
    }
    let parent_meta = parent_inode.metadata()?;
    // `may_linkat`: with a link to a file of someone else, a name that only its
    // owner should have could stay around. `safe_hardlink_source` are plain
    // files that the caller could change anyway.
    if procfs::HARDLINKS.get() != 0 {
        let file = target.metadata()?;
        let safe = file.kind == InodeKind::Regular
            && file.mode & 0o4000 == 0
            && file.mode & 0o2010 != 0o2010
            && permission::permission(&*target, MAY_READ | MAY_WRITE).is_ok();
        if !safe && !permission::owner_or_capable(&file) {
            return Err(VfsError::NotPermitted);
        }
    }
    permission::may_create(&*parent_inode)?;
    if ll::restricted() {
        if split_parent_name(&target_path).is_none_or(|(p, _)| p != parent_path) {
            return Err(VfsError::CrossDevice);
        }
        ll::check(
            &parent_path,
            parent_meta.ino,
            ll::make(target.metadata()?.kind),
        )?;
    }
    parent_inode.link(&name, &target)?;
    dcache::invalidate(&dcache::DentryKey::new(mount.sb.id, parent_meta.ino, &name));
    crate::ipc::inotify::linked(&target_path, &norm);
    Ok(())
}

/// Atomically rename a path, replacing an existing compatible target.
pub fn rename_abs<'a, 'b>(
    old_abs: impl Into<PathRef<'a>>,
    new_abs: impl Into<PathRef<'b>>,
    no_replace: bool,
) -> Result<(), VfsError> {
    let (old_at, new_at) = (old_abs.into(), new_abs.into());
    let old = normalize_path("/", old_at.path);
    let new = normalize_path("/", new_at.path);
    check_writable(&old)?;
    check_writable(&new)?;
    if old == "/" || new == "/" {
        return Err(VfsError::Busy);
    }
    if old == new {
        return lookup_abs(old_at.with(&old), false).map(|_| ());
    }
    if new.starts_with(&format!("{}/", old)) {
        return Err(VfsError::InvalidArgument);
    }
    let (old_parent, old_name) = split_parent_name(&old).ok_or(VfsError::InvalidArgument)?;
    let (new_parent, new_name) = split_parent_name(&new).ok_or(VfsError::InvalidArgument)?;
    let (old_dir, old_parent) = lookup_abs(old_at.with(&old_parent), true)?;
    let (new_dir, new_parent) = lookup_abs(new_at.with(&new_parent), true)?;
    let mount = find_mount(&old_parent)?.0;
    if mount.id != find_mount(&new_parent)?.0.id
        || find_mount(&normalize_path(&old_parent, &old_name))?.0.id != mount.id
        || find_mount(&normalize_path(&new_parent, &new_name))?.0.id != mount.id
    {
        return Err(VfsError::CrossDevice);
    }
    let old_dir_ino = old_dir.metadata()?.ino;
    let new_dir_ino = new_dir.metadata()?.ino;
    let moved = lookup_abs(old_at.with(&old), false)?.0;
    let moved_meta = moved.metadata()?;
    let moved_ino = moved_meta.ino;
    let replaced_meta = lookup_abs(new_at.with(&new), false)
        .ok()
        .and_then(|(inode, _)| inode.metadata().ok());
    let replaced_ino = replaced_meta.as_ref().map(|meta| meta.ino);
    if replaced_ino != Some(moved_ino) {
        permission::may_delete(&*old_dir, &moved_meta)?;
        match &replaced_meta {
            Some(victim) => permission::may_delete(&*new_dir, victim)?,
            None => permission::may_create(&*new_dir)?,
        }
        // Another parent means another "..", which is written to the directory.
        if moved_meta.kind == InodeKind::Directory && old_dir_ino != new_dir_ino {
            permission::permission(&*moved, MAY_WRITE)?;
        }
    }
    if ll::restricted() {
        if old_parent != new_parent {
            return Err(VfsError::CrossDevice);
        }
        let remove = |kind| {
            if kind == InodeKind::Directory {
                ll::REMOVE_DIR
            } else {
                ll::REMOVE_FILE
            }
        };
        ll::check(
            &old_parent,
            old_dir_ino,
            remove(moved_meta.kind)
                | ll::make(moved_meta.kind)
                | replaced_meta.as_ref().map_or(0, |m| remove(m.kind)),
        )?;
    }
    old_dir.rename(&old_name, &new_dir, &new_name, no_replace)?;
    let sb = mount.sb.id;
    dcache::invalidate(&dcache::DentryKey::new(sb, old_dir_ino, &old_name));
    dcache::invalidate(&dcache::DentryKey::new(sb, new_dir_ino, &new_name));
    if let Some(ino) = replaced_ino
        && ino != moved_ino
    {
        dcache::invalidate_children(sb, ino);
        dcache::icache_remove(sb, ino);
    }
    // The replaced inode, if a different one, has lost the name `new`.
    let replaced = replaced_meta
        .filter(|meta| meta.ino != moved_ino)
        .map(|meta| {
            (
                meta.kind == InodeKind::Directory,
                meta.nlink.saturating_sub(1),
            )
        });
    crate::ipc::inotify::renamed(
        &old,
        &new,
        moved_meta.kind == InodeKind::Directory,
        replaced,
    );
    Ok(())
}

/// Create a symbolic link at `link_abs` pointing to `target`.
pub fn symlink_abs<'a>(
    target: &str,
    link_abs: impl Into<PathRef<'a>>,
) -> Result<Arc<dyn Inode>, VfsError> {
    let at = link_abs.into();
    let norm = normalize_path("/", at.path);
    check_writable(&norm)?;
    if lookup_abs(at.with(&norm), false).is_ok() {
        return Err(VfsError::AlreadyExists);
    }
    let (parent_path, name) = split_parent_name(&norm).ok_or(VfsError::InvalidArgument)?;
    let (parent_inode, parent_path) = lookup_abs(at.with(&parent_path), true)?;
    permission::may_create(&*parent_inode)?;
    let parent_meta = parent_inode.metadata()?;
    let mount = find_mount(&parent_path)?.0;
    let birth = Birth::new(&*parent_inode, InodeKind::Symlink, 0o777)?;
    ll::check(&parent_path, parent_meta.ino, ll::make(InodeKind::Symlink))?;
    let created = parent_inode.symlink(&name, target)?;
    birth.settle(&*created)?;
    publish_created(&mount, parent_meta.ino, &name, &created);
    crate::ipc::inotify::created(&norm, false);
    Ok(created)
}

/// Read symbolic link target at `abs_path`.
pub fn readlink_abs<'a>(abs_path: impl Into<PathRef<'a>>) -> Result<String, VfsError> {
    let (inode, _) = lookup_abs(abs_path, false)?;
    inode.readlink()
}

/// Sync all mounted filesystems to their backing block devices.
pub fn sync_all() {
    for m in list_mounts() {
        let _ = m.fs.sync();
    }
}

/// Convenience helper to write a string/byte slice to an absolute file path.
pub fn write_file(abs_path: &str, data: &[u8]) -> Result<(), VfsError> {
    let f = open_abs(abs_path, abi::O_CREAT | abi::O_WRONLY | abi::O_TRUNC, 0o644)?;
    f.write(data)?;
    f.inode.sync()
}

/// Convenience helper to read an entire file at `abs_path` into a `Vec<u8>`.
pub fn read_file(abs_path: &str) -> Result<Vec<u8>, VfsError> {
    let f = open_abs(abs_path, abi::O_RDONLY, 0)?;
    // Size the buffer up front and read straight into it, with a spare byte to
    // see the end of the file without growing.
    let size = f.inode.metadata().map_or(0, |meta| meta.size);
    let hint = size.min(256 * 1024 * 1024) as usize + 1;
    let mut out = Vec::new();
    let grow = |out: &mut Vec<u8>, length: usize| -> Result<(), VfsError> {
        out.try_reserve_exact(length - out.len())
            .map_err(|_| VfsError::NoMemory)?;
        out.resize(length, 0);
        Ok(())
    };
    grow(&mut out, hint)?;
    let mut filled = 0;
    loop {
        if filled == out.len() {
            // Unknown or understated size (procfs, growing files): keep going.
            let length = (out.len() * 2).max(64 * 1024);
            grow(&mut out, length)?;
        }
        // Keep each read at 64 KiB, the size the block/ext4 path has always
        // been driven with; a single multi-megabyte read failed with EIO.
        let end = (filled + 64 * 1024).min(out.len());
        let n = f.read(&mut out[filled..end])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    out.truncate(filled);
    Ok(out)
}

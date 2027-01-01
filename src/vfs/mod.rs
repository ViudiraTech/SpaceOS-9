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

#[derive(Clone)]
pub struct MountEntry {
    pub id: u64,
    pub device: String,
    pub mount_point: String,
    pub fs_type: &'static str,
    pub fs: Arc<dyn FileSystem>,
    /// Linux `MS_*` flags supplied to mount(2).
    pub flags: u64,
    /// Path of the mount root inside its filesystem (mountinfo field 4):
    /// `/` for a fresh mount, the source subpath for a bind mount.
    pub root: String,
    /// Superblock identity (`superblock`): every mount of one filesystem
    /// instance, bind mounts and copies in other namespaces included, shares
    /// it, like Linux mounts share one `super_block` and its dentry tree.
    pub sb: Arc<Superblock>,
    /// Root directory and its inode number if the filesystem's names are
    /// cached: every path walk starts there.
    root_dir: Option<(Arc<dyn Inode>, u64)>,
}

/// A filesystem instance as the dentry and inode caches know it. Its cache is
/// dropped with the last mount.
pub struct Superblock {
    pub id: u64,
    /// Device and SB_RDONLY belong to the superblock, not a particular bind.
    block_dev: Option<u64>,
    quota_lock: crate::sync::Mutex<()>,
    read_only: core::sync::atomic::AtomicBool,
}

impl Drop for Superblock {
    fn drop(&mut self) {
        dcache::invalidate_mount(self.id);
    }
}

/// Linux mount namespace: every task group sees its own mount tree. The
/// initial namespace is shared by kernel threads and the boot process until a
/// task asks for CLONE_NEWNS.
pub struct MountNamespace {
    pub id: u64,
    pub mounts: Vec<Arc<MountEntry>>,
    // A pivot onto the same directory stacks the old root over the new
    // tree until the covering mount is detached.
    covered_roots: Vec<Vec<Arc<MountEntry>>>,
    /// Who may change the mounts.
    pub user_ns: Arc<sched::ns::UserNamespace>,
    /// Bumped on every change to the mount tree (Linux `mnt_namespace.event`);
    /// `/proc/<pid>/mountinfo` reports POLLERR|POLLPRI when it moves.
    pub event: u64,
}

pub type SharedMountNamespace = Arc<RwLock<MountNamespace>>;

/// Number of changes to any mount table, so that answers which depend on one
/// can be cached.
static MOUNT_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn mount_generation() -> u64 {
    MOUNT_GENERATION.load(Ordering::Acquire)
}

/// Change the mount table of the current task. Mounts that `change` removes or
/// replaces must be returned by it, because dropping one may tear down a
/// filesystem, which cannot be done with the table locked.
fn change_mounts<R>(
    change: impl FnOnce(&mut MountNamespace) -> Result<R, VfsError>,
) -> Result<R, VfsError> {
    let namespace = current_mount_namespace();
    let result = {
        let mut ns = namespace.write();
        let result = change(&mut ns)?;
        ns.event = ns.event.wrapping_add(1);
        result
    };
    MOUNT_GENERATION.fetch_add(1, Ordering::AcqRel);
    crate::ipc::wake_object(Arc::as_ptr(&namespace));
    Ok(result)
}

/// A bind mount reuses the source inode as its mount root. The source mount's
/// filesystem supplies statfs/cache policy; no data is copied.
struct BindFs {
    source: Arc<dyn Inode>,
    source_fs: Arc<dyn FileSystem>,
}

impl FileSystem for BindFs {
    fn fs_type(&self) -> &'static str {
        self.source_fs.fs_type()
    }
    fn root_inode(&self) -> Arc<dyn Inode> {
        self.source.clone()
    }
    fn statfs(&self) -> Result<StatFs, VfsError> {
        self.source_fs.statfs()
    }
    fn quota_types(&self) -> u8 {
        self.source_fs.quota_types()
    }
    fn quota(&self, kind: usize, op: quota::Op) -> Result<quota::Reply, VfsError> {
        self.source_fs.quota(kind, op)
    }
    fn sync(&self) -> Result<(), VfsError> {
        self.source_fs.sync()
    }
    fn cache_mode(&self) -> CacheMode {
        self.source_fs.cache_mode()
    }
    fn super_options(&self) -> String {
        self.source_fs.super_options()
    }
    fn backing_fs(&self) -> Option<Arc<dyn FileSystem>> {
        Some(self.source_fs.clone())
    }
}

/// Mounted filesystem instances. The weak reference pins the allocation, so a
/// pointer in this table is never reused by another filesystem while its entry
/// exists.
static SUPERBLOCKS: SpinLock<Vec<(Weak<dyn FileSystem>, Weak<Superblock>)>> =
    SpinLock::new(Vec::new());
static NEXT_SUPERBLOCK_ID: AtomicU64 = AtomicU64::new(1);

/// Stable identity of the filesystem instance behind `fs`, looking through
/// bind mounts. The dentry and inode caches are keyed by it: Linux keeps one
/// dentry tree per `super_block`, so a change made through any mount of a
/// filesystem (e.g. udevd writing /run/udev/data inside its PrivateMounts
/// namespace) is visible through every other mount at once. Keying by mount
/// would leave the other mounts' negative dentries stale forever.
fn superblock(fs: &Arc<dyn FileSystem>, device: &str, flags: u64) -> Arc<Superblock> {
    let mut fs = fs.clone();
    while let Some(next) = fs.backing_fs() {
        fs = next;
    }
    let block_dev = match fs.fs_type() {
        "ext4" | "ext3" | "ext2" | "vfat" | "fat32" | "msdos" => {
            block::find_device(device.strip_prefix("/dev/").unwrap_or(device))
                .map(|(index, _)| abi::makedev(8, index as u64))
        }
        _ => None,
    };
    let mut table = SUPERBLOCKS.lock();
    table.retain(|(_, sb)| sb.strong_count() != 0);
    let pointer = Arc::as_ptr(&fs) as *const ();
    if let Some(sb) = table
        .iter()
        .find(|(weak, _)| core::ptr::eq(weak.as_ptr() as *const (), pointer))
        .and_then(|(_, sb)| sb.upgrade())
    {
        return sb;
    }
    let sb = Arc::new(Superblock {
        id: NEXT_SUPERBLOCK_ID.fetch_add(1, Ordering::Relaxed),
        block_dev,
        quota_lock: crate::sync::Mutex::new(()),
        read_only: core::sync::atomic::AtomicBool::new(flags & abi::MS_RDONLY != 0),
    });
    table.push((Arc::downgrade(&fs), Arc::downgrade(&sb)));
    sb
}

static INIT_MOUNT_NS: SpinLock<Option<SharedMountNamespace>> = SpinLock::new(None);
static NEXT_MOUNT_NS_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_MOUNT_ID: AtomicU64 = AtomicU64::new(1);

pub fn init_mount_namespace() -> SharedMountNamespace {
    let mut guard = INIT_MOUNT_NS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(RwLock::new(MountNamespace {
        id: NEXT_MOUNT_NS_ID.fetch_add(1, Ordering::Relaxed),
        mounts: Vec::new(),
        covered_roots: Vec::new(),
        user_ns: sched::ns::init_user_ns(),
        event: 0,
    }));
    *guard = Some(ns.clone());
    ns
}

pub fn current_mount_namespace() -> SharedMountNamespace {
    sched::current_mount_namespace().unwrap_or_else(init_mount_namespace)
}

pub fn copy_mount_namespace(
    source: &SharedMountNamespace,
    user_ns: Arc<sched::ns::UserNamespace>,
) -> SharedMountNamespace {
    let source = source.read();
    let mounts = source.mounts.clone();
    Arc::new(RwLock::new(MountNamespace {
        id: NEXT_MOUNT_NS_ID.fetch_add(1, Ordering::Relaxed),
        mounts,
        covered_roots: source.covered_roots.clone(),
        user_ns,
        event: 0,
    }))
}

/// Linux `may_mount`: whether the current task may change its mounts.
pub fn may_mount() -> Result<(), VfsError> {
    if ll::restricted() {
        return Err(VfsError::NotPermitted);
    }
    let user_ns = current_mount_namespace().read().user_ns.clone();
    if sched::cap::ns_capable(&user_ns, sched::cap::CAP_SYS_ADMIN) {
        Ok(())
    } else {
        Err(VfsError::NotPermitted)
    }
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

/// Return a snapshot of all active filesystem mounts.
pub fn list_mounts() -> Vec<Arc<MountEntry>> {
    current_mount_namespace().read().mounts.clone()
}

/// Mount a filesystem instance at `mount_point` with no special flags.
pub fn mount_fs(device: &str, mount_point: &str, fs: Arc<dyn FileSystem>) -> Result<(), VfsError> {
    mount_fs_flags(device, mount_point, fs, 0)
}

/// Mount a filesystem instance at `mount_point` with Linux `MS_*` flags.
pub fn mount_fs_flags(
    device: &str,
    mount_point: &str,
    fs: Arc<dyn FileSystem>,
    flags: u64,
) -> Result<(), VfsError> {
    mount_fs_rooted(device, mount_point, fs, flags, "/")
}

fn mount_fs_rooted(
    device: &str,
    mount_point: &str,
    fs: Arc<dyn FileSystem>,
    flags: u64,
    root: &str,
) -> Result<(), VfsError> {
    let mp = normalize_path("/", mount_point);
    let sb = superblock(&fs, device, flags);
    let root_dir = if fs.cache_mode() == CacheMode::Stable {
        let inode = fs.root_inode();
        let ino = inode.metadata()?.ino;
        Some((inode, ino))
    } else {
        None
    };
    let mut entry = MountEntry {
        id: 0,
        device: String::from(device),
        mount_point: mp,
        fs_type: fs.fs_type(),
        fs,
        flags,
        root: String::from(root),
        sb,
        root_dir,
    };
    let replaced = change_mounts(|ns| {
        // An automount remains underneath its covering filesystem. The daemon
        // can reopen it by device id, and unmounting the cover reveals it again.
        if let Some(existing) = ns
            .mounts
            .iter_mut()
            .find(|m| m.mount_point == entry.mount_point)
            && !matches!(existing.fs_type, "autofs" | "autofs4")
        {
            entry.id = existing.id;
            return Ok(Some(core::mem::replace(existing, Arc::new(entry))));
        }
        entry.id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
        ns.mounts.insert(0, Arc::new(entry));
        ns.mounts
            .sort_by(|a, b| b.mount_point.len().cmp(&a.mount_point.len()));
        Ok(None)
    })?;
    drop(replaced);
    Ok(())
}

/// Mount by filesystem type name (`ramfs`, `devfs`, `proc`, `vfat` / `fat32`).
pub fn mount_by_type(source: &str, target: &str, fstype: &str) -> Result<(), VfsError> {
    mount_by_type_flags(source, target, fstype, 0, "")
}

pub fn mount_by_type_flags(
    source: &str,
    target: &str,
    fstype: &str,
    flags: u64,
    data: &str,
) -> Result<(), VfsError> {
    let mp = normalize_path("/", target);
    if mp != "/" {
        let _ = mkdir_abs(&mp, 0o755);
    }
    let fs = create_fs(source, fstype, data)?;
    mount_fs_flags(source, &mp, fs, flags)
}

/// Every filesystem type `create_fs` can instantiate (`fsopen(2)` checks).
pub const FS_TYPES: &[&str] = &[
    "ramfs",
    "tmpfs",
    "devfs",
    "devtmpfs",
    "sysfs",
    "cgroup2",
    "cgroup",
    "securityfs",
    "pstore",
    "bpf",
    "overlay",
    "fuse",
    "fuseblk",
    "autofs",
    "autofs4",
    "devpts",
    "proc",
    "procfs",
    "ext4",
    "ext3",
    "ext2",
    "vfat",
    "fat32",
    "msdos",
];

/// Instantiate (or, for single-superblock types, look up) the superblock of
/// `fstype` from a source and a comma-separated option string.
pub fn create_fs(source: &str, fstype: &str, data: &str) -> Result<Arc<dyn FileSystem>, VfsError> {
    // Linux `FS_USERNS_MOUNT`: other types, which read a device or change
    // something global, take privileges over the whole system.
    let harmless = matches!(
        fstype,
        "ramfs"
            | "tmpfs"
            | "devpts"
            | "proc"
            | "procfs"
            | "sysfs"
            | "cgroup"
            | "cgroup2"
            | "overlay"
            | "fuse"
            | "bpf"
    );
    if !harmless && !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN) {
        return Err(VfsError::NotPermitted);
    }
    let fs: Arc<dyn FileSystem> = match fstype {
        "ramfs" => Arc::new(ramfs::RamFs::new()),
        "tmpfs" => Arc::new(ramfs::RamFs::mount_tmpfs(data)?),
        "devfs" | "devtmpfs" => Arc::new(devtmpfs::DevTmpFs),
        "sysfs" => Arc::new(sysfs::SysFs),
        "cgroup2" => {
            cgroup::apply_root_flags(cgroup::parse_options(data)?);
            cgroup::new_fs()
        }
        "cgroup" => cgroup::new_fs(),
        "securityfs" => pseudofs::PseudoFs::securityfs(),
        "pstore" => pseudofs::PseudoFs::pstore(),
        "bpf" => pseudofs::PseudoFs::bpf(data)?,
        "overlay" => overlay::OverlayFs::parse_options_and_mount(data)?,
        "fuse" | "fuseblk" => fuse::mount_from_options(data)?,
        kind if kind.starts_with("fuse.") || kind.starts_with("fuseblk.") => {
            fuse::mount_from_options(data)?
        }
        "autofs" | "autofs4" => autofs::mount_from_options(data)?,
        "devpts" => Arc::new(crate::tty::pty::DevPts),
        "proc" | "procfs" => {
            let hidepid = data
                .split(',')
                .find_map(|option| option.strip_prefix("hidepid="))
                .and_then(|value| value.parse::<u8>().ok())
                .unwrap_or(0)
                .min(2);
            Arc::new(procfs::ProcFs::with_hidepid(hidepid))
        }
        "ext4" | "ext3" | "ext2" => {
            let dev_name = source.strip_prefix("/dev/").unwrap_or(source);
            let (index, dev) = block::find_device(dev_name).ok_or(VfsError::NotFound)?;
            ext4_superblock(index, dev)?
        }
        "vfat" | "fat32" | "msdos" => {
            let dev_name = source.strip_prefix("/dev/").unwrap_or(source);
            let (dev_id, dev) = block::find_device(dev_name).ok_or(VfsError::NotFound)?;
            fat32::Fat32Fs::mount(dev_id, dev)?
        }
        _ => return Err(VfsError::NoDevice),
    };
    Ok(fs)
}

/// Snapshot the source tree before attaching it. This also permits
/// recursive binds of / onto a directory below / without recursing forever.
pub fn bind_mount(source: &str, target: &str, flags: u64) -> Result<(), VfsError> {
    let tree = clone_tree(source, flags & abi::MS_REC != 0)?;
    attach_tree(&tree, target)
}

/// Return a distinct synthetic device number for `mount` so `stat()`/`statx()`
/// and `/proc/self/mountinfo` distinguish every mount point.
pub fn mount_dev_id(mount: &MountEntry) -> u64 {
    if let Some(name) = mount.device.strip_prefix("/dev/")
        && let Some((index, _)) = block::find_device(name)
    {
        return abi::makedev(8, index as u64);
    }
    let minor = (mount.id & 0xff).max(1);
    let major = match mount.fs_type {
        "ext4" | "ext3" | "ext2" | "vfat" | "fat32" | "msdos" => 8u64,
        _ => 0u64,
    };
    (major << 8) | minor
}

/// Remount flags on an existing mount (`MS_REMOUNT` without `MS_BIND`).
pub fn remount(target: &str, flags: u64) -> Result<(), VfsError> {
    let root = current_root();
    let target = normalize_rooted(target, &root);
    change_mounts(|ns| {
        let mount = ns
            .mounts
            .iter_mut()
            .find(|mount| mount.mount_point == target)
            .ok_or(VfsError::InvalidArgument)?;
        let mask = abi::MS_RDONLY | abi::MS_NOSUID | abi::MS_NODEV | abi::MS_NOEXEC;
        let mount = Arc::make_mut(mount);
        mount.flags = (mount.flags & !mask) | (flags & mask);
        mount
            .sb
            .read_only
            .store(flags & abi::MS_RDONLY != 0, Ordering::Release);
        Ok(())
    })
}

/// Remount flags on an existing bind mount (`MS_REMOUNT | MS_BIND`).
pub fn remount_bind(target: &str, flags: u64) -> Result<(), VfsError> {
    let root = current_root();
    let target = normalize_rooted(target, &root);
    change_mounts(|ns| {
        let mount = ns
            .mounts
            .iter_mut()
            .find(|mount| mount.mount_point == target)
            .ok_or(VfsError::InvalidArgument)?;
        Arc::make_mut(mount).flags = flags & !abi::MS_BIND;
        Ok(())
    })
}

/// Move an attached mount (and every mount below it) to `target`
/// (`mount(2)` with `MS_MOVE`, `move_mount(2)`).
pub fn move_mount_path(source: &str, target: &str) -> Result<(), VfsError> {
    let root = current_root();
    let source = normalize_rooted(source, &root);
    let target = normalize_rooted(target, &root);
    if source == "/" {
        return Err(VfsError::InvalidArgument);
    }
    if path_is_under(&target, &source) {
        return Err(VfsError::InvalidArgument);
    }
    let (target_inode, _) = lookup_abs(&target, true)?;
    let src = list_mounts()
        .into_iter()
        .find(|m| m.mount_point == source)
        .ok_or(VfsError::InvalidArgument)?;
    let src_dir = src.fs.root_inode().metadata()?.kind == InodeKind::Directory;
    let dst_dir = target_inode.metadata()?.kind == InodeKind::Directory;
    if src_dir != dst_dir {
        return Err(if src_dir {
            VfsError::NotADirectory
        } else {
            VfsError::IsADirectory
        });
    }
    let prefix = format!("{source}/");
    let covered = change_mounts(|ns| {
        if !ns.mounts.iter().any(|m| m.mount_point == source) {
            return Err(VfsError::InvalidArgument);
        }
        // Once covered by the moved tree, the destination mounts must no
        // longer win the longest-prefix lookup (including a move onto /).
        let mut moved = Vec::new();
        let mut covered = Vec::new();
        for mut mount in core::mem::take(&mut ns.mounts) {
            let point = if mount.mount_point == source {
                Some(target.clone())
            } else {
                mount
                    .mount_point
                    .strip_prefix(prefix.as_str())
                    .map(|rest| normalize_path(&target, rest))
            };
            if let Some(point) = point {
                Arc::make_mut(&mut mount).mount_point = point;
                moved.push(mount);
            } else if path_is_under(&mount.mount_point, &target) {
                covered.push(mount);
            } else {
                ns.mounts.push(mount);
            }
        }
        ns.mounts.extend(moved);
        ns.mounts
            .sort_by(|a, b| b.mount_point.len().cmp(&a.mount_point.len()));
        Ok(covered)
    })?;
    drop(covered);
    let cwd = current_cwd();
    if cwd == source {
        set_current_cwd(target);
    } else if let Some(rel) = cwd.strip_prefix(&prefix) {
        set_current_cwd(normalize_path(&target, rel));
    }
    Ok(())
}

/// One mount of a tree that is not attached to any namespace, as produced by
/// `fsmount(2)` or `open_tree(OPEN_TREE_CLONE)`. `rel` is the path of the
/// mount below the tree root (`""` for the root mount).
#[derive(Clone)]
pub struct DetachedMount {
    pub rel: String,
    pub device: String,
    pub fs: Arc<dyn FileSystem>,
    pub flags: u64,
    pub root: String,
}

/// Mount-propagation bits are not per-mount attributes of a detached tree.
const PROPAGATION_MASK: u64 =
    abi::MS_PRIVATE | abi::MS_SLAVE | abi::MS_SHARED | abi::MS_UNBINDABLE | abi::MS_REC;

/// Clone the mount at `source` (and with `recursive`, every mount below it)
/// into a detached tree whose root is a bind of `source`.
pub fn clone_tree(source: &str, recursive: bool) -> Result<Vec<DetachedMount>, VfsError> {
    let root = current_root();
    let source = normalize_rooted(source, &root);
    let (inode, _) = lookup_abs(&source, true)?;
    let (mount, rel) = find_mount(&source)?;
    let mut tree = alloc::vec![DetachedMount {
        rel: String::new(),
        device: mount.device.clone(),
        fs: Arc::new(BindFs {
            source: inode,
            source_fs: mount.fs.clone(),
        }),
        flags: mount.flags & !PROPAGATION_MASK,
        root: normalize_path(&mount.root, rel),
    }];
    if recursive {
        let prefix = if source == "/" {
            String::from("/")
        } else {
            format!("{source}/")
        };
        let mut below: Vec<Arc<MountEntry>> = list_mounts()
            .into_iter()
            .filter(|m| m.mount_point != source && m.mount_point.starts_with(prefix.as_str()))
            .collect();
        below.sort_by_key(|m| (m.mount_point.len(), m.id));
        for m in below {
            tree.push(DetachedMount {
                rel: String::from(&m.mount_point[prefix.len()..]),
                device: m.device.clone(),
                fs: m.fs.clone(),
                flags: m.flags & !PROPAGATION_MASK,
                root: m.root.clone(),
            });
        }
    }
    Ok(tree)
}

/// Attach a detached tree with its root at `target` (`move_mount(2)`).
pub fn attach_tree(tree: &[DetachedMount], target: &str) -> Result<(), VfsError> {
    let root = current_root();
    let target = normalize_rooted(target, &root);
    let (target_inode, _) = lookup_abs(&target, true)?;
    let top = tree.first().ok_or(VfsError::InvalidArgument)?;
    let src_dir = top.fs.root_inode().metadata()?.kind == InodeKind::Directory;
    let dst_dir = target_inode.metadata()?.kind == InodeKind::Directory;
    if src_dir != dst_dir {
        return Err(if src_dir {
            VfsError::NotADirectory
        } else {
            VfsError::IsADirectory
        });
    }
    for m in tree {
        let point = if m.rel.is_empty() {
            target.clone()
        } else {
            normalize_path(&target, &m.rel)
        };
        mount_fs_rooted(&m.device, &point, m.fs.clone(), m.flags, &m.root)?;
    }
    Ok(())
}

/// `mount_setattr(2)` on an attached mount: `path` must be a mount root.
pub fn mount_setattr_path(
    path: &str,
    set: u64,
    clear: u64,
    recursive: bool,
) -> Result<(), VfsError> {
    let root = current_root();
    let path = normalize_rooted(path, &root);
    let prefix = if path == "/" {
        String::from("/")
    } else {
        format!("{path}/")
    };
    change_mounts(|ns| {
        if !ns.mounts.iter().any(|m| m.mount_point == path) {
            return Err(VfsError::InvalidArgument);
        }
        for m in &mut ns.mounts {
            if m.mount_point == path || (recursive && m.mount_point.starts_with(prefix.as_str())) {
                let m = Arc::make_mut(m);
                m.flags = (m.flags & !clear) | set;
            }
        }
        Ok(())
    })
}

/// The mounts whose root is `fs` (for `fspick(2)` reconfiguration).
pub fn set_superblock_readonly(fs: &Arc<dyn FileSystem>, readonly: bool) {
    let _ = change_mounts(|ns| {
        for m in &mut ns.mounts {
            if Arc::ptr_eq(&m.fs, fs) {
                let m = Arc::make_mut(m);
                m.sb.read_only.store(readonly, Ordering::Release);
                if readonly {
                    m.flags |= abi::MS_RDONLY;
                } else {
                    m.flags &= !abi::MS_RDONLY;
                }
            }
        }
        Ok(())
    });
}

/// Propagation flags are stored for ABI compatibility. P3 mount namespaces
/// are private trees, so there are no peer groups to propagate to.
pub fn set_mount_propagation(target: &str, flags: u64, recursive: bool) -> Result<(), VfsError> {
    if !recursive && !target.starts_with('/') {
        return Err(VfsError::InvalidArgument);
    }
    let _ = flags;
    Ok(())
}

pub fn path_read_only(path: &str) -> bool {
    let root = current_root();
    let path = normalize_rooted(path, &root);
    find_mount(&path)
        .map(|(mount, _)| mount.flags & abi::MS_RDONLY != 0)
        .unwrap_or(false)
}

/// Rebase a path within a moved mount tree, respecting component boundaries.
fn rebase(path: &str, from: &str, to: &str) -> String {
    let suffix = path
        .strip_prefix(from)
        .unwrap_or(path)
        .trim_start_matches('/');
    if suffix.is_empty() {
        String::from(to)
    } else {
        normalize_path(to, suffix)
    }
}

/// Move the new mount to the namespace root and attach the old tree at
/// put_old. Keep the two trees separate for pivot_root(".", ".").
pub fn pivot_root(new_root: &str, put_old: &str) -> Result<(), VfsError> {
    let (new_inode, new) = lookup_abs(new_root, true)?;
    if new_inode.metadata()?.kind != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    let (old_inode, put) = lookup_abs(put_old, true)?;
    if old_inode.metadata()?.kind != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    may_mount()?;
    let root = current_root();
    let new = normalize_path("/", &new);
    let put = normalize_path("/", &put);
    let destination = rebase(&put, &new, &root);
    change_mounts(|ns| {
        let containing = |path: &str| {
            ns.mounts
                .iter()
                .find(|m| path_is_under(path, &m.mount_point))
                .ok_or(VfsError::InvalidArgument)
        };
        let current = containing(&root)?;
        let next = containing(&new)?;
        let below = containing(&put)?;
        let parent = ns
            .mounts
            .iter()
            .find(|m| m.mount_point != new && path_is_under(&new, &m.mount_point))
            .ok_or(VfsError::InvalidArgument)?;
        if (below.flags | parent.flags) & abi::MS_SHARED != 0 {
            return Err(VfsError::InvalidArgument);
        }
        if current.id == next.id || current.id == below.id {
            return Err(VfsError::Busy);
        }
        if current.mount_point != root
            || next.mount_point != new
            || !path_is_under(&put, &new)
            || !path_is_under(&new, &root)
        {
            return Err(VfsError::InvalidArgument);
        }
        let mut fresh = Vec::new();
        let mut old = Vec::new();
        for mut m in core::mem::take(&mut ns.mounts) {
            if path_is_under(&m.mount_point, &new) {
                Arc::make_mut(&mut m).mount_point = rebase(&m.mount_point, &new, &root);
                fresh.push(m);
            } else {
                if path_is_under(&m.mount_point, &root) {
                    Arc::make_mut(&mut m).mount_point = rebase(&m.mount_point, &root, &destination);
                }
                old.push(m);
            }
        }
        if new == put {
            ns.covered_roots.push(fresh)
        } else {
            old.extend(fresh)
        }
        old.sort_by_key(|m| core::cmp::Reverse(m.mount_point.len()));
        ns.mounts = old;
        Ok(())
    })?;
    let namespace = current_mount_namespace();
    let mut contexts = alloc::vec![current_fs()];
    for task in sched::tasks() {
        if Arc::ptr_eq(&namespace, &task.mount_namespace()) {
            let context = task.fs();
            if !contexts.iter().any(|other| Arc::ptr_eq(other, &context)) {
                contexts.push(context)
            }
        }
    }
    for context in contexts {
        let mut fs = context.lock();
        let moved = |path: &str| {
            if path == root {
                root.clone()
            } else if path_is_under(path, &new) {
                rebase(path, &new, &root)
            } else if path_is_under(path, &root) {
                rebase(path, &root, &destination)
            } else {
                String::from(path)
            }
        };
        fs.root = moved(&fs.root);
        fs.cwd = moved(&fs.cwd);
    }
    Ok(())
}

/// Unmount a filesystem mounted at `target`. With `detach`, remove the
/// entire mount subtree (Linux MNT_DETACH), which is required after pivot_root
/// so old-root device/proc mounts cannot remain visible at put_old.
pub fn umount(target: &str) -> Result<(), VfsError> {
    umount_with_flags(target, false)
}

pub fn umount_with_flags(target: &str, detach: bool) -> Result<(), VfsError> {
    let mp = normalize_path("/", target);
    if mp == "/" {
        let removed = change_mounts(|ns| {
            if !detach && ns.mounts.len() > 1 {
                return Err(VfsError::Busy);
            }
            let tree = ns.covered_roots.pop().ok_or(VfsError::Busy)?;
            Ok(core::mem::replace(&mut ns.mounts, tree))
        })?;
        drop(removed);
        return Ok(());
    }
    let prefix = format!("{mp}/");
    let removed = change_mounts(|ns| {
        if !ns.mounts.iter().any(|m| m.mount_point == mp) {
            return Err(VfsError::InvalidArgument);
        }
        let mut removed = Vec::new();
        let mut removed_top = false;
        let mut index = 0;
        while index < ns.mounts.len() {
            let entry = &ns.mounts[index];
            let top = entry.mount_point == mp;
            if (top && !removed_top) || (detach && entry.mount_point.starts_with(&prefix)) {
                removed_top |= top;
                removed.push(ns.mounts.remove(index));
            } else {
                index += 1;
            }
        }
        Ok(removed)
    })?;
    for entry in &removed {
        let _ = entry.fs.sync();
    }
    Ok(())
}

/// Find the best-matching mount entry for `abs_path` and return it with the
/// rest of the path.
pub fn find_mount(abs_path: &str) -> Result<(Arc<MountEntry>, &str), VfsError> {
    let namespace = current_mount_namespace();
    let ns = namespace.read();
    for m in &ns.mounts {
        let rest = if m.mount_point == "/" {
            Some(abs_path.strip_prefix('/').unwrap_or(abs_path))
        } else {
            match abs_path.strip_prefix(m.mount_point.as_str()) {
                Some("") => Some(""),
                Some(rest) => rest.strip_prefix('/'),
                None => None,
            }
        };
        if let Some(rest) = rest {
            return Ok((m.clone(), rest));
        }
    }
    Err(VfsError::NotFound)
}

/// An absolute path, and the directory from which it is walked: that of the
/// working directory or `dirfd` for a relative pathname. What leads to that
/// directory was settled when it was opened, and need not be accessible any
/// more.
#[derive(Clone)]
pub struct AtPath {
    path: String,
    origin: Option<String>,
    detached: Option<Arc<MountEntry>>,
}

impl From<&str> for AtPath {
    fn from(path: &str) -> Self {
        Self {
            path: String::from(path),
            origin: None,
            detached: None,
        }
    }
}

impl AtPath {
    /// Another path that is walked from the same place.
    pub fn with<'a>(&'a self, path: &'a str) -> PathRef<'a> {
        PathRef::from(self).with(path)
    }
}

impl core::ops::Deref for AtPath {
    type Target = str;

    fn deref(&self) -> &str {
        &self.path
    }
}

/// Borrowed form of [`AtPath`]. A plain string is walked from the root.
#[derive(Clone, Copy)]
pub struct PathRef<'a> {
    path: &'a str,
    origin: Option<&'a str>,
    detached: Option<&'a Arc<MountEntry>>,
}

impl<'a> From<&'a AtPath> for PathRef<'a> {
    fn from(at: &'a AtPath) -> Self {
        Self {
            path: &at.path,
            origin: at.origin.as_deref(),
            detached: at.detached.as_ref(),
        }
    }
}

impl<'a> From<&'a str> for PathRef<'a> {
    fn from(path: &'a str) -> Self {
        Self {
            path,
            origin: None,
            detached: None,
        }
    }
}

impl<'a> From<&'a String> for PathRef<'a> {
    fn from(path: &'a String) -> Self {
        Self::from(path.as_str())
    }
}

impl<'a> PathRef<'a> {
    /// Another path that is walked from the same place.
    fn with<'b>(&self, path: &'b str) -> PathRef<'b>
    where
        'a: 'b,
    {
        PathRef {
            path,
            origin: self.origin,
            detached: self.detached,
        }
    }
}

/// Resolve `dirfd` and user `path` into a normalized absolute path.
pub fn resolve_at_path(dirfd: i32, user_path: &str) -> Result<AtPath, VfsError> {
    let (mut resolved, origin, detached) = resolve_at_path_lexical(dirfd, user_path)?;
    // POSIX/Linux: a pathname that ends in '/' (or "/.") names a directory
    // and its last component is followed even by lstat(2), readlink(2) or
    // O_NOFOLLOW. Keep the slash so `lookup_abs_opts` can apply that rule.
    if trailing_slash(user_path) && !resolved.ends_with('/') {
        resolved.push('/');
    }
    Ok(AtPath {
        path: resolved,
        origin,
        detached,
    })
}

/// Whether a user pathname requires a directory: it ends in '/', "/." or is
/// ".", which Linux resolves with LOOKUP_FOLLOW | LOOKUP_DIRECTORY.
pub fn trailing_slash(user_path: &str) -> bool {
    user_path.ends_with('/') || user_path.ends_with("/.") || user_path == "."
}

fn resolve_at_path_lexical(
    dirfd: i32,
    user_path: &str,
) -> Result<(String, Option<String>, Option<Arc<MountEntry>>), VfsError> {
    if user_path.is_empty() {
        return Err(VfsError::NotFound);
    }
    let root = current_root();
    if user_path.starts_with('/') {
        return Ok((normalize_rooted(user_path, &root), None, None));
    }
    if dirfd == abi::AT_FDCWD {
        let scoped = LookupOptions {
            root: root.clone(),
            ..LookupOptions::default()
        };
        let cwd = current_cwd();
        let resolved = normalize_scoped(&cwd, user_path, &scoped)?;
        return Ok((resolved, Some(cwd), None));
    }
    if dirfd < 0 {
        return Err(VfsError::BadFileDescriptor);
    }
    let file = current_fd_table()
        .read()
        .get(dirfd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file;
    if file.kind()? != InodeKind::Directory {
        return Err(VfsError::NotADirectory);
    }
    let mut origin = file.abs_path.clone();
    let mut detached = None;
    if let Some(saved) = &file.mount {
        let ns = current_mount_namespace();
        let ns = ns.read();
        if let Some(mount) = ns.mounts.iter().find(|mount| mount.id == saved.id) {
            origin = rebase(&origin, &saved.mount_point, &mount.mount_point);
        } else {
            detached = Some(saved.clone());
        }
    }
    let floor = detached.as_ref().map_or(&root, |m| &m.mount_point).clone();
    let scoped = LookupOptions {
        anchor: detached.as_ref().map(|_| floor.clone()),
        in_root: detached.is_some(),
        root: floor,
        ..LookupOptions::default()
    };
    let resolved = normalize_scoped(&origin, user_path, &scoped)?;
    Ok((resolved, Some(origin), detached))
}

/// Path-resolution policy used by `openat(2)`, `openat2(2)` and the security
/// helpers. `anchor` is the directory used as `/` for `RESOLVE_IN_ROOT` and as
/// the containment root for `RESOLVE_BENEATH`.
#[derive(Clone, Debug)]
pub struct LookupOptions {
    pub root: String,
    pub follow_final: bool,
    pub no_symlinks: bool,
    pub no_xdev: bool,
    pub no_magiclinks: bool,
    pub anchor: Option<String>,
    pub in_root: bool,
    pub beneath: bool,
    pub xdev_start: Option<u64>,
    pub allow_final_symlink: bool,
    /// Check permissions with the real instead of the filesystem IDs.
    pub real_ids: bool,
}

impl Default for LookupOptions {
    fn default() -> Self {
        Self {
            root: String::from("/"),
            follow_final: true,
            no_symlinks: false,
            no_xdev: false,
            no_magiclinks: false,
            anchor: None,
            in_root: false,
            beneath: false,
            xdev_start: None,
            allow_final_symlink: false,
            real_ids: false,
        }
    }
}

fn path_is_under(path: &str, root: &str) -> bool {
    if root == "/" {
        return path.starts_with('/');
    }
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Normalize `path` relative to the containing directory `parent`. When
/// `opts.in_root` is set, `opts.anchor` acts as `/` and `..` is clamped there;
/// when `opts.beneath` is set, escaping the anchor is EXDEV (Linux
/// RESOLVE_BENEATH). Normal relative paths may still climb to the real `/`.
pub fn normalize_scoped(
    parent: &str,
    path: &str,
    opts: &LookupOptions,
) -> Result<String, VfsError> {
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    if path.starts_with('/') && opts.beneath {
        return Err(VfsError::CrossDevice);
    }
    if path.starts_with('/') && !opts.in_root {
        return Ok(normalize_rooted(path, &opts.root));
    }

    let scoped = opts.in_root || opts.beneath;
    let anchor = opts.anchor.as_deref().unwrap_or("/");
    let chroot = normalize_path("/", &opts.root);
    let clamp = if scoped {
        anchor.split('/').filter(|part| !part.is_empty()).count()
    } else if path_is_under(parent, &chroot) && chroot != "/" {
        chroot.split('/').filter(|part| !part.is_empty()).count()
    } else {
        0
    };
    let base = if path.starts_with('/') && opts.in_root {
        anchor
    } else {
        parent
    };
    let mut stack: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    if stack.len() < clamp {
        return Err(VfsError::CrossDevice);
    }
    let mut pieces = path.split('/');
    if path.starts_with('/') {
        pieces.next();
    }
    for part in pieces {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if stack.len() > clamp {
                stack.pop();
            } else if opts.beneath {
                return Err(VfsError::CrossDevice);
            }
            continue;
        }
        stack.push(part);
    }
    let mut out = String::from("/");
    for (index, segment) in stack.iter().enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(segment);
    }
    if opts.beneath && !path_is_under(&out, anchor) {
        return Err(VfsError::CrossDevice);
    }
    Ok(out)
}

/// Resolve `path` (relative to `anchor`, or absolute for IN_ROOT) under an
/// explicit scope and look it up. Used by openat2(2).
pub fn lookup_at(
    anchor: &str,
    path: &str,
    opts: &LookupOptions,
) -> Result<(Arc<dyn Inode>, String), VfsError> {
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    let mut scoped = opts.clone();
    if scoped.root.is_empty() {
        scoped.root = current_root();
    }
    let anchor = normalize_path("/", anchor);
    scoped.anchor = Some(anchor.clone());
    if opts.no_xdev && scoped.xdev_start.is_none() {
        scoped.xdev_start = Some(find_mount(&anchor)?.0.id);
    }
    let mut real = normalize_scoped(&anchor, path, &scoped)?;
    if let Some(root) = scoped.anchor.as_deref()
        && (scoped.in_root || scoped.beneath)
        && !path_is_under(&real, root)
    {
        return Err(VfsError::CrossDevice);
    }
    if trailing_slash(path) && !real.ends_with('/') {
        real.push('/');
    }
    // An absolute path starts at the root, which is the anchor for IN_ROOT.
    let origin = (scoped.in_root || !path.starts_with('/')).then_some(&*anchor);
    lookup_abs_opts(
        PathRef {
            path: &real,
            origin,
            detached: None,
        },
        &scoped,
    )
}

/// Look up an inode by normalized absolute path, crossing mount points and resolving symlinks.
///
/// Every directory on the way has to be searchable for the current task.
pub fn lookup_abs<'a>(
    abs_path: impl Into<PathRef<'a>>,
    follow_final_symlink: bool,
) -> Result<(Arc<dyn Inode>, String), VfsError> {
    lookup_abs_opts(
        abs_path,
        &LookupOptions {
            root: current_root(),
            follow_final: follow_final_symlink,
            ..LookupOptions::default()
        },
    )
}

/// Look up an absolute path with explicit resolution policy.
pub fn lookup_abs_opts<'a>(
    abs_path: impl Into<PathRef<'a>>,
    opts: &LookupOptions,
) -> Result<(Arc<dyn Inode>, String), VfsError> {
    lookup_with_mount(abs_path.into(), opts).map(|(inode, path, _)| (inode, path))
}

type LocatedInode = (Arc<dyn Inode>, String, Arc<MountEntry>);

// Linux namei path_init starts relative lookups at the actual directory FD
// (or cwd), even if it was acquired before chroot. Absolute name lookups
// still use the process root, and explicit openat2 scopes retain their checks.
fn walk_root<'a>(opts: &'a LookupOptions, origin: Option<&str>, path: &str) -> &'a str {
    // Explicit openat2 scopes already resolved against `opts.anchor`, not `opts.root`.
    if opts.in_root || opts.beneath {
        return "/";
    }
    if path_is_under(path, &opts.root) || origin.is_none_or(|base| path_is_under(base, &opts.root))
    {
        &opts.root
    } else {
        "/"
    }
}

fn lookup_with_mount(at: PathRef<'_>, opts: &LookupOptions) -> Result<LocatedInode, VfsError> {
    let norm = rooted(
        at.path,
        at.detached
            .map_or_else(|| walk_root(opts, at.origin, at.path), |m| &m.mount_point),
    );
    let xdev_start = if opts.no_xdev {
        Some(opts.xdev_start.unwrap_or(find_mount(&norm)?.0.id))
    } else {
        None
    };
    let subject = if opts.real_ids {
        Subject::real()
    } else {
        Subject::current()
    };
    let subject = subject.filter(|subject| !subject.searches_all());
    let walk = Walk {
        opts,
        subject: subject.as_ref(),
        xdev_start,
        detached: at.detached,
    };
    let origin = at.origin.unwrap_or(&opts.root);
    // A trailing slash (kept by `resolve_at_path`) follows the final symlink
    // and requires a directory, as Linux LOOKUP_FOLLOW | LOOKUP_DIRECTORY.
    if at.path.len() > 1 && at.path.ends_with('/') && norm != "/" {
        let mut directory = opts.clone();
        directory.follow_final = true;
        let walk = Walk {
            opts: &directory,
            ..walk
        };
        let found = walk.run(&norm, origin, 0)?;
        if found.0.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        return Ok(found);
    }
    walk.run(&norm, origin, 0)
}

/// Length of the path of the deepest directory that contains, or is, both
/// paths; zero for the root.
fn common_directory(a: &str, b: &str) -> usize {
    let mut length = 0;
    for (a, b) in a.split('/').zip(b.split('/')).skip(1) {
        if a != b || a.is_empty() {
            break;
        }
        length += 1 + a.len();
    }
    length
}

#[derive(Clone, Copy)]
struct Walk<'a> {
    opts: &'a LookupOptions,
    /// Whose permission to search directories matters, if anyone's.
    subject: Option<&'a Subject>,
    xdev_start: Option<u64>,
    detached: Option<&'a Arc<MountEntry>>,
}

impl Walk<'_> {
    fn may_search(&self, directory: &Arc<dyn Inode>) -> Result<(), VfsError> {
        match self.subject {
            Some(subject) => {
                subject.check(&**directory, &directory.metadata()?, permission::MAY_EXEC)
            }
            None => Ok(()),
        }
    }

    /// Check the directories that lead from `origin` to a mount point. They
    /// belong to other mounts, and `run` does not come by them.
    fn may_reach(&self, mount: &MountEntry, origin: usize, depth: usize) -> Result<(), VfsError> {
        if self.subject.is_none() || mount.mount_point.len() <= origin || mount.mount_point == "/" {
            return Ok(());
        }
        let (parent, _) = split_parent_name(&mount.mount_point).ok_or(VfsError::NotFound)?;
        let plain = LookupOptions {
            root: self.opts.root.clone(),
            ..LookupOptions::default()
        };
        let walk = Walk {
            opts: &plain,
            subject: self.subject,
            xdev_start: None,
            detached: None,
        };
        let (directory, _, _) = walk.run(&parent, &mount.mount_point[..origin], depth + 1)?;
        self.may_search(&directory)
    }

    /// Look up `abs_path`, starting in `origin` as far as permissions go.
    fn run(&self, abs_path: &str, origin: &str, depth: usize) -> Result<LocatedInode, VfsError> {
        let Self {
            opts, xdev_start, ..
        } = *self;
        if depth > MAX_SYMLINK_DEPTH {
            return Err(VfsError::TooManySymlinks);
        }
        let norm = rooted(
            abs_path,
            self.detached.map_or_else(
                || walk_root(opts, Some(origin), abs_path),
                |m| &m.mount_point,
            ),
        );
        let (mount, rel) = if let Some(mount) = self.detached {
            let rel = norm[mount.mount_point.len()..].trim_start_matches('/');
            ((*mount).clone(), rel)
        } else {
            find_mount(&norm)?
        };
        if let Some(start) = xdev_start
            && mount.id != start
        {
            return Err(VfsError::CrossDevice);
        }
        let origin = common_directory(origin, &norm);
        if self.detached.is_none() {
            self.may_reach(&mount, origin, depth)?;
        }
        if (mount.fs_type == "autofs" || mount.fs_type == "autofs4")
            && (!rel.is_empty() || opts.follow_final)
            && autofs::maybe_trigger_direct(&mount)?
        {
            let (re_mount, _) = find_mount(&norm)?;
            if re_mount.id != mount.id {
                return self.run(&norm, &norm[..origin], depth + 1);
            }
        }
        if rel.is_empty() {
            let root = match &mount.root_dir {
                Some((root, _)) => root.clone(),
                None => mount.fs.root_inode(),
            };
            return Ok((root, norm.into_owned(), mount));
        }

        // Dentries belong to the superblock, not to this mount.
        let sb = mount.sb.id;
        let (mut current, mut current_ino) = match &mount.root_dir {
            Some((root, ino)) => (root.clone(), *ino),
            None => (mount.fs.root_inode(), 0),
        };
        // `norm` has no empty components, so its slashes delimit the names.
        let mut start = norm.len() - rel.len();
        loop {
            let end = norm[start..]
                .find('/')
                .map_or(norm.len(), |length| start + length);
            let name = &norm[start..end];
            let is_last = end == norm.len();
            // `current` is the directory in front of the slash.
            if start > origin {
                self.may_search(&current)?;
            }
            let next = if mount.root_dir.is_some() {
                walk_cached(sb, &current, current_ino, name)?
            } else {
                // Procfs/sysfs/devtmpfs generate entries from live kernel state;
                // never serve a stale namespace object from the cache.
                let inode = current.lookup(name)?;
                let meta = inode.metadata()?;
                dcache::Entry {
                    inode,
                    ino: meta.ino,
                    kind: meta.kind,
                }
            };
            if next.kind == InodeKind::Symlink {
                if opts.no_symlinks && !(is_last && !opts.follow_final && opts.allow_final_symlink)
                {
                    return Err(VfsError::TooManySymlinks);
                }
                if opts.no_magiclinks && mount.fs_type == "proc" {
                    return Err(VfsError::TooManySymlinks);
                }
                if is_last && !opts.follow_final {
                    return Ok((next.inode, norm.into_owned(), mount));
                }
                if procfs::SYMLINKS.get() != 0
                    && let Some(task) = sched::current()
                {
                    let owner = next.inode.metadata()?.uid;
                    if task.credentials().fsuid != owner {
                        let dir = current.metadata()?;
                        if dir.mode & 0o1002 == 0o1002 && dir.uid != owner {
                            return Err(VfsError::PermissionDenied);
                        }
                    }
                }
                let rest = if is_last { "" } else { &norm[end + 1..] };
                if let Some((magic_inode, magic_path)) = next.inode.magic_target()? {
                    if is_last {
                        let target_mount = find_mount(&magic_path).map_or(mount, |(m, _)| m);
                        return Ok((magic_inode, magic_path, target_mount));
                    }
                    let combined = format!("{}/{}", magic_path.trim_end_matches('/'), rest);
                    return Walk {
                        detached: None,
                        ..*self
                    }
                    .run(&combined, &magic_path, depth + 1);
                }
                let target = next.inode.readlink()?;
                // An absolute target starts over, others go on from here.
                let mut from = if start == 1 { "/" } else { &norm[..start - 1] };
                let mut resolved = if target.starts_with('/') {
                    if opts.beneath {
                        return Err(VfsError::CrossDevice);
                    }
                    if opts.in_root {
                        from = opts.anchor.as_deref().unwrap_or("/");
                        normalize_scoped(from, &target, opts)?
                    } else {
                        from = &opts.root;
                        normalize_rooted(&target, &opts.root)
                    }
                } else {
                    normalize_scoped(from, &target, opts)?
                };
                if let Some(root) = opts.anchor.as_deref()
                    && (opts.in_root || opts.beneath)
                    && !path_is_under(&resolved, root)
                {
                    return Err(VfsError::CrossDevice);
                }
                if !rest.is_empty() {
                    resolved = normalize_scoped(&resolved, rest, opts)?;
                }
                let detached = self.detached.filter(|mount| {
                    !target.starts_with('/') && path_is_under(&resolved, &mount.mount_point)
                });
                return Walk { detached, ..*self }.run(&resolved, from, depth + 1);
            }
            if is_last {
                return Ok((next.inode, norm.into_owned(), mount));
            }
            (current, current_ino) = (next.inode, next.ino);
            start = end + 1;
        }
    }
}

/// Look up `name` in a directory whose filesystem allows caching names.
fn walk_cached(
    sb: u64,
    directory: &Arc<dyn Inode>,
    directory_ino: u64,
    name: &str,
) -> Result<dcache::Entry, VfsError> {
    let key = dcache::DentryKey::new(sb, directory_ino, name);
    let snapshot = match dcache::lookup(&key) {
        dcache::Lookup::Positive(entry) => return Ok(entry),
        dcache::Lookup::Negative => return Err(VfsError::NotFound),
        dcache::Lookup::Miss(snapshot) => snapshot,
    };
    let fresh = match directory.lookup(name) {
        Ok(inode) => inode,
        Err(error) => {
            if error == VfsError::NotFound {
                dcache::insert_negative(&key, snapshot);
            }
            return Err(error);
        }
    };
    let meta = fresh.metadata()?;
    let entry = dcache::Entry {
        inode: dcache::icache_intern(sb, meta.ino, fresh),
        ino: meta.ino,
        kind: meta.kind,
    };
    dcache::insert_positive(&key, entry.clone(), snapshot);
    Ok(entry)
}

/// Read directory entries and merge any child mount points directly under `abs_path`.
pub fn readdir_with_mounts(
    abs_path: &str,
    inode: &Arc<dyn Inode>,
) -> Result<Vec<DirEntry>, VfsError> {
    let mut entries = inode.readdir()?;
    let norm = normalize_path("/", abs_path);
    let prefix = if norm == "/" {
        String::from("/")
    } else {
        format!("{}/", norm)
    };

    for m in list_mounts() {
        if m.mount_point == "/" || m.mount_point == norm {
            continue;
        }
        if let Some(rest) = m.mount_point.strip_prefix(prefix.as_str())
            && !rest.is_empty()
            && !rest.contains('/')
            && !entries.iter().any(|e| e.name == rest)
        {
            entries.push(DirEntry {
                ino: 9999,
                name: String::from(rest),
                kind: InodeKind::Directory,
            });
        }
    }

    Ok(entries)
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

/// Initialize the VFS subsystem, mount `/`, `/dev`, `/proc`, and `/mnt` (FAT32).
fn init_module_root() {
    let disk = rootfs::module_disk().expect("rootfs module disappeared");
    block::register_device(disk);
    let (dev_id, device) = block::find_device("rootfs").expect("rootfs device not registered");
    let filesystem = fat32::Fat32Fs::mount(dev_id, device).expect("FAT32 rootfs mount failed");
    rootfs::publish_data_modules();
    mount_fs("rootfs", "/", filesystem).expect("failed to mount FAT32 rootfs");

    crate::device::init();
    for directory in ["/dev", "/proc", "/sys", "/tmp", "/run"] {
        let _ = mkdir_abs(directory, 0o755);
    }
    let _ = mount_fs("devtmpfs", "/dev", Arc::new(devtmpfs::DevTmpFs));
    let _ = mount_fs("sysfs", "/sys", Arc::new(sysfs::SysFs));
    let _ = mount_fs("proc", "/proc", Arc::new(procfs::ProcFs::new()));
    let _ = mount_fs("tmpfs", "/tmp", Arc::new(ramfs::RamFs::new()));
    let _ = mount_fs("tmpfs", "/run", Arc::new(ramfs::RamFs::new()));
    kinfo!(
        "vfs: FAT32 rootfs module mounted on / ({} filesystems mounted)",
        list_mounts().len()
    );
}

/// Mount the ext4 volume named by `root=` on the kernel command line.
fn init_disk_root() -> bool {
    let Some(source) = crate::boot::cmdline()
        .split_ascii_whitespace()
        .find_map(|word| word.strip_prefix("root="))
    else {
        return false;
    };
    let found = if source == "limine-boot-disk" {
        block::limine_root_partition()
    } else {
        block::find_device(source.strip_prefix("/dev/").unwrap_or(source))
    };
    let Some((index, device)) = found else {
        kwarn!("vfs: root device {} not found", source);
        return false;
    };
    let selected;
    let source = if source == "limine-boot-disk" {
        selected = format!("/dev/{}", device.info().name);
        &selected
    } else {
        source
    };
    let filesystem = match ext4_superblock(index, device) {
        Ok(filesystem) => filesystem,
        Err(error) => {
            kwarn!("vfs: ext4 mount of {} failed: {:?}", source, error);
            return false;
        }
    };
    ROOT_EXT4.lock().replace(filesystem.clone());
    if mount_fs(source, "/", filesystem).is_err() {
        return false;
    }
    crate::device::init();
    for directory in ["/dev", "/proc", "/sys", "/tmp", "/run"] {
        let _ = mkdir_abs(directory, 0o755);
    }
    let _ = mount_fs("devtmpfs", "/dev", Arc::new(devtmpfs::DevTmpFs));
    let _ = mount_fs("sysfs", "/sys", Arc::new(sysfs::SysFs));
    let _ = mount_fs("proc", "/proc", Arc::new(procfs::ProcFs::new()));
    let _ = mount_fs("tmpfs", "/tmp", Arc::new(ramfs::RamFs::new_tmpfs()));
    if let Ok(run) = ramfs::RamFs::mount_tmpfs("mode=0755") {
        let _ = mount_fs("tmpfs", "/run", Arc::new(run));
    }
    let _ = mkdir_abs("/dev/pts", 0o755);
    let _ = mount_fs("devpts", "/dev/pts", Arc::new(crate::tty::pty::DevPts));
    let _ = mkdir_abs("/dev/shm", 0o1777);
    let _ = mount_fs("tmpfs", "/dev/shm", Arc::new(ramfs::RamFs::new_tmpfs()));
    kinfo!("vfs: ext4 root {} mounted on /", source);
    true
}

static ROOT_EXT4: SpinLock<Option<Arc<ext4::Ext4Fs>>> = SpinLock::new(None);

/// ext4 superblocks by block-device index. Mounting a device that is already
/// mounted reuses its superblock, as Linux `sget()` does, so two mounts never
/// drive one journal through independent in-memory states.
static EXT4_SUPERS: SpinLock<Vec<(usize, alloc::sync::Weak<ext4::Ext4Fs>)>> =
    SpinLock::new(Vec::new());

fn ext4_superblock(
    index: usize,
    device: Arc<dyn block::BlockDevice>,
) -> Result<Arc<ext4::Ext4Fs>, VfsError> {
    let mut supers = EXT4_SUPERS.lock();
    supers.retain(|(_, weak)| weak.strong_count() > 0);
    if let Some(fs) = supers
        .iter()
        .find(|(i, _)| *i == index)
        .and_then(|(_, weak)| weak.upgrade())
    {
        return Ok(fs);
    }
    let fs = ext4::Ext4Fs::mount(device)?;
    supers.push((index, Arc::downgrade(&fs)));
    Ok(fs)
}

/// Start background services that need the scheduler, such as journal commit.
pub fn start_services() {
    if let Some(filesystem) = ROOT_EXT4.lock().clone() {
        filesystem.start_flusher();
    }
}

pub fn init() {
    fd::init_file_max();
    if init_disk_root() {
        return;
    }
    // When a FAT32 root module is attached, it becomes `/`; the kernel's
    // RamFS remains only for /tmp and /run.
    if rootfs::module_disk().is_some() {
        init_module_root();
        return;
    }

    // 1. Mount RamFS on `/`
    let root_fs = Arc::new(ramfs::RamFs::new());
    mount_fs("ramfs", "/", root_fs).expect("vfs: failed to mount rootfs");

    for dir in [
        "/dev", "/proc", "/sys", "/tmp", "/mnt", "/etc", "/var", "/home",
    ] {
        let _ = mkdir_abs(dir, 0o755);
    }

    // Populate standard /etc configuration files
    let _ = write_file(
        "/etc/hostname",
        format!("{}\n", crate::spk::hostname()).as_bytes(),
    );
    let _ = write_file(
        "/etc/os-release",
        format!(
            "NAME=\"{}\"\nVERSION=\"{}\"\nID={}\nVERSION_ID=\"{}\"\nPRETTY_NAME=\"{}\"\nHOME_URL=\"{}\"\n",
            crate::spk::DISTRO_NAME,
            crate::spk::DISTRO_VERSION,
            crate::spk::DISTRO_ID,
            crate::spk::DISTRO_VERSION,
            crate::spk::DISTRO_PRETTY_NAME,
            crate::spk::DISTRO_HOME_URL
        )
        .as_bytes(),
    );
    let _ = write_file(
        "/etc/motd",
        b"Welcome to SpaceKernel (Linux ABI VFS + IDE/AHCI/NVMe Storage Subsystem)\n",
    );
    let _ = write_file(
        "/etc/fstab",
        b"ramfs   /      ramfs  defaults 0 0\ndevfs   /dev   devfs  defaults 0 0\nproc    /proc  proc   defaults 0 0\n",
    );

    // 2. Mount DevFS on `/dev` and ProcFS on `/proc`
    crate::device::init();
    let _ = mount_fs("devtmpfs", "/dev", Arc::new(devtmpfs::DevTmpFs));
    let _ = mount_fs("sysfs", "/sys", Arc::new(sysfs::SysFs));
    let _ = mount_fs("proc", "/proc", Arc::new(procfs::ProcFs::new()));

    // 3. Mount the preferred FAT32 partition on `/mnt`
    // Prefer hardware NVMe/AHCI/IDE partitions first if available, falling back to `ram0p1`.
    let candidates = ["nvme0n1p1", "sda1", "hda1", "ram0p1"];
    let mut mounted_fat = false;
    for cand in candidates {
        if let Some((dev_id, dev)) = block::find_device(cand)
            && let Ok(fat_fs) = fat32::Fat32Fs::mount(dev_id, dev)
        {
            let dev_path = format!("/dev/{}", cand);
            if mount_fs(&dev_path, "/mnt", fat_fs).is_ok() {
                kinfo!("vfs: mounted FAT32 ({}) on /mnt", dev_path);
                mounted_fat = true;
                break;
            }
        }
    }

    if mounted_fat {
        let _ = write_file(
            "/mnt/README.TXT",
            b"SpaceKernel FAT32 Volume\r\nBacked by unified block cache and storage driver.\r\n",
        );
        let _ = write_file(
            "/mnt/KERNEL.INI",
            b"[spacekernel]\r\nvfs=linux-abi\r\nstorage=ide,ahci,nvme,ramdisk\r\n",
        );
    }

    kinfo!(
        "vfs: initialized ({} filesystems mounted)",
        list_mounts().len()
    );
}

#[cfg(feature = "boot-self-test")]
pub fn run_self_test() {
    assert_eq!(rebase("/tmp/newroot/usr", "/tmp/newroot", "/"), "/usr");
    assert_eq!(rebase("/dev/pts", "/", "/oldroot"), "/oldroot/dev/pts");
    assert_eq!(rebase("/tmp/newroot", "/tmp/newroot", "/"), "/");
    let runtime = create_fs("tmpfs", "tmpfs", "mode=0700,uid=1000,gid=1001,size=1M").unwrap();
    let stat = runtime.root_inode().metadata().unwrap();
    assert_eq!(
        (stat.mode & 0o7777, stat.uid, stat.gid),
        (0o700, 1000, 1001)
    );
    for invalid in ["mode=0780", "uid=-1", "gid=4294967295"] {
        assert!(matches!(
            create_fs("tmpfs", "tmpfs", invalid),
            Err(VfsError::InvalidArgument)
        ));
    }

    // 1. Test RamFS create, write, read, symlink, readlink, unlink
    // systemd recursively chowns runtime directories via O_PATH, even
    // when they already contain socket activation endpoints.
    let socket = "/tmp/vfs_path_socket";
    create_socket_abs(socket).unwrap();
    assert!(matches!(
        open_abs(socket, abi::O_RDONLY, 0),
        Err(VfsError::NoSuchDeviceOrAddress)
    ));
    let pinned = open_abs(socket, abi::O_PATH | abi::O_NOFOLLOW | abi::O_CLOEXEC, 0).unwrap();
    unlink_abs(socket, false).unwrap();
    assert_eq!(pinned.inode.metadata().unwrap().kind, InodeKind::Socket);

    write_file("/tmp/vfs_test.txt", b"hello-vfs-ramfs").expect("VFS ramfs write failed");
    let data = read_file("/tmp/vfs_test.txt").expect("VFS ramfs read failed");
    assert_eq!(&data, b"hello-vfs-ramfs");

    symlink_abs("/tmp/vfs_test.txt", "/tmp/vfs_link.txt").expect("VFS symlink failed");
    assert_eq!(
        readlink_abs("/tmp/vfs_link.txt").expect("VFS readlink failed"),
        "/tmp/vfs_test.txt"
    );
    let link_data = read_file("/tmp/vfs_link.txt").expect("VFS symlink read failed");
    assert_eq!(&link_data, b"hello-vfs-ramfs");
    unlink_abs("/tmp/vfs_link.txt", false).expect("VFS unlink symlink failed");
    unlink_abs("/tmp/vfs_test.txt", false).expect("VFS unlink file failed");

    // 2. Test DevFS (/dev/zero, /dev/null, /dev/urandom, /dev/ram0)
    let f_zero = open_abs("/dev/zero", abi::O_RDONLY, 0).expect("open /dev/zero failed");
    let mut zbuf = [0xAAu8; 32];
    assert_eq!(f_zero.read(&mut zbuf).unwrap(), 32);
    assert!(zbuf.iter().all(|&b| b == 0));

    let f_null = open_abs("/dev/null", abi::O_RDWR, 0).expect("open /dev/null failed");
    assert_eq!(f_null.write(b"discarded").unwrap(), 9);
    assert_eq!(f_null.read(&mut zbuf).unwrap(), 0);

    let f_blk = open_abs("/dev/ram0", abi::O_RDONLY, 0).expect("open /dev/ram0 failed");
    let mut mbr_sig = [0u8; 2];
    assert_eq!(f_blk.pread(510, &mut mbr_sig).unwrap(), 2);
    assert_eq!(mbr_sig, [0x55, 0xAA]);

    // 3. Test ProcFS (/proc/version, /proc/mounts, /proc/partitions)
    let ver = read_file("/proc/version").expect("read /proc/version failed");
    assert!(ver.starts_with(b"SpaceKernel version "));
    let release = crate::spk::release();
    assert!(
        ver.windows(release.len())
            .any(|window| window == release.as_bytes()),
        "/proc/version lacks UTS release"
    );
    let mounts = read_file("/proc/mounts").expect("read /proc/mounts failed");
    assert!(!mounts.is_empty());

    // 4. Test FAT32 (/mnt) create, LFN support, write, read, mkdir, unlink, rmdir
    if let Err(error) = mkdir_abs("/mnt/testdir", 0o755) {
        panic!("FAT32 mkdir failed: {:?}", error);
    }
    write_file("/mnt/testdir/long_file_name_test.txt", b"FAT32-LFN-OK")
        .expect("FAT32 LFN write failed");
    let fat_read =
        read_file("/mnt/testdir/long_file_name_test.txt").expect("FAT32 LFN read failed");
    assert_eq!(&fat_read, b"FAT32-LFN-OK");
    unlink_abs("/mnt/testdir/long_file_name_test.txt", false).expect("FAT32 unlink failed");
    unlink_abs("/mnt/testdir", true).expect("FAT32 rmdir failed");
    sync_all();

    crate::verbose::log(format_args!(
        "VFS (RamFS/DevFS/ProcFS/FAT32) self-test passed"
    ));
}

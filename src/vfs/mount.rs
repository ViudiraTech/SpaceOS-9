//! Mount namespaces, superblocks, filesystem factories and mount operations.

use super::*;
mod propagation;
pub use propagation::Propagation;

#[derive(Clone)]
pub struct MountEntry {
    // The mount tree hidden by this overmount. Restore it on unmount.
    covered: Vec<Arc<MountEntry>>,
    pub propagation: Propagation,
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
    pub(super) root_dir: Option<(Arc<dyn Inode>, u64)>,
}

/// A filesystem instance as the dentry and inode caches know it. Its cache is
/// dropped with the last mount.
pub struct Superblock {
    pub id: u64,
    /// Device and SB_RDONLY belong to the superblock, not a particular bind.
    pub(super) block_dev: Option<u64>,
    pub(super) quota_lock: crate::sync::Mutex<()>,
    pub(super) read_only: core::sync::atomic::AtomicBool,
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
    fn fixed_readonly(&self) -> Option<bool> {
        self.source_fs.fixed_readonly()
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
pub(super) static SUPERBLOCKS: SpinLock<Vec<(Weak<dyn FileSystem>, Weak<Superblock>)>> =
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
        "ext4" | "ext3" | "ext2" | "vfat" | "fat32" | "msdos" | "spfs" => {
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
    propagation::register(&ns);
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
    let mut registry = propagation::NAMESPACES.lock();
    let source = source.read();
    let mut mounts = source.mounts.clone();
    for m in &mut mounts {
        let m = Arc::make_mut(m);
        m.id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
        if source.user_ns.id != user_ns.id && m.propagation.shared.is_some() {
            m.propagation.change(abi::MS_SLAVE);
        }
    }
    let ns = Arc::new(RwLock::new(MountNamespace {
        id: NEXT_MOUNT_NS_ID.fetch_add(1, Ordering::Relaxed),
        mounts,
        covered_roots: source.covered_roots.clone(),
        user_ns,
        event: 0,
    }));
    drop(source);
    registry.retain(|n| n.strong_count() != 0);
    registry.push(Arc::downgrade(&ns));
    ns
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
    mount_fs_rooted(device, mount_point, fs, flags, "/", Propagation::default())
}

fn mount_fs_rooted(
    device: &str,
    mount_point: &str,
    fs: Arc<dyn FileSystem>,
    flags: u64,
    root: &str,
    propagation: Propagation,
) -> Result<(), VfsError> {
    let mp = normalize_path("/", mount_point);
    let flags = flags
        | if fs.fixed_readonly() == Some(true) {
            abi::MS_RDONLY
        } else {
            0
        };
    let sb = superblock(&fs, device, flags);
    let root_dir = if fs.cache_mode() == CacheMode::Stable {
        let inode = fs.root_inode();
        let ino = inode.metadata()?.ino;
        Some((inode, ino))
    } else {
        None
    };
    let entry = MountEntry {
        covered: Vec::new(),
        propagation,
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
    let point = entry.mount_point.clone();
    drop(propagation::publish(&point, Some(entry), false)?);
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
    let fs = create_fs_flags(source, fstype, data, flags & abi::MS_RDONLY != 0)?;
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
    create_fs_flags(source, fstype, data, false)
}

pub fn fs_type_available(name: &str) -> bool {
    FS_TYPES.contains(&name) || {
        #[cfg(feature = "modules")]
        {
            crate::module::fs::registered(name)
        }
        #[cfg(not(feature = "modules"))]
        {
            false
        }
    }
}

pub fn create_fs_flags(
    source: &str,
    fstype: &str,
    data: &str,
    _readonly: bool,
) -> Result<Arc<dyn FileSystem>, VfsError> {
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
        #[cfg(feature = "modules")]
        _ => crate::module::fs::mount(fstype, source, data, _readonly)?,
        #[cfg(not(feature = "modules"))]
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

/// Bind mounts and namespace copies retain the filesystem's st_dev.
pub fn mount_dev_id(mount: &MountEntry) -> u64 {
    mount
        .sb
        .block_dev
        .unwrap_or_else(|| abi::makedev(0, mount.sb.id))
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
        let readonly = flags & abi::MS_RDONLY != 0;
        if mount
            .fs
            .fixed_readonly()
            .is_some_and(|fixed| fixed != readonly)
        {
            return Err(VfsError::NotSupported);
        }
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
        let readonly = flags & abi::MS_RDONLY != 0;
        if mount
            .fs
            .fixed_readonly()
            .is_some_and(|fixed| fixed != readonly)
        {
            return Err(VfsError::NotSupported);
        }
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
    propagation::relocate(&src, &target)?;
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
    pub propagation: Propagation,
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
    if mount.propagation.unbindable {
        return Err(VfsError::InvalidArgument);
    }
    let mut tree = alloc::vec![DetachedMount {
        propagation: mount.propagation,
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
        let mut skipped: Vec<String> = Vec::new();
        for m in below {
            if m.propagation.unbindable {
                skipped.push(m.mount_point.clone());
                continue;
            }
            if skipped.iter().any(|p| path_is_under(&m.mount_point, p)) {
                continue;
            }
            tree.push(DetachedMount {
                propagation: m.propagation,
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
        mount_fs_rooted(
            &m.device,
            &point,
            m.fs.clone(),
            m.flags,
            &m.root,
            m.propagation,
        )?;
    }
    Ok(())
}

/// `mount_setattr(2)` on an attached mount: `path` must be a mount root.
pub fn mount_setattr_path(
    path: &str,
    set: u64,
    clear: u64,
    recursive: bool,
    propagation: u64,
) -> Result<(), VfsError> {
    let root = current_root();
    let path = normalize_rooted(path, &root);
    let prefix = if path == "/" {
        String::from("/")
    } else {
        format!("{path}/")
    };
    propagation::set_attributes(&path, &prefix, set, clear, recursive, propagation)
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

pub fn set_mount_propagation(target: &str, flags: u64, recursive: bool) -> Result<(), VfsError> {
    let kind = flags & (PROPAGATION_MASK & !abi::MS_REC);
    if kind.count_ones() != 1 || flags & !(PROPAGATION_MASK | abi::MS_SILENT) != 0 {
        return Err(VfsError::InvalidArgument);
    }
    mount_setattr_path(target, 0, 0, recursive, kind)
}

pub fn path_read_only(path: &str) -> bool {
    let root = current_root();
    let path = normalize_rooted(path, &root);
    find_mount(&path)
        .map(|(mount, _)| mount.flags & abi::MS_RDONLY != 0)
        .unwrap_or(false)
}

/// Rebase a path within a moved mount tree, respecting component boundaries.
pub(super) fn rebase(path: &str, from: &str, to: &str) -> String {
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
        if below.propagation.shared.is_some() || parent.propagation.shared.is_some() {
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
    #[cfg(feature = "modules")]
    if !detach {
        let (entry, rest) = find_mount(&mp)?;
        if rest.is_empty() && entry.fs.fixed_readonly().is_some() {
            // A failed checkpoint is visible to umount(2); the mount stays
            // attached so the caller can inspect it or explicitly detach it.
            entry.fs.sync()?;
        }
    }
    let removed = propagation::publish(&mp, None, detach)?;
    for entry in &removed {
        // For fixed-mode volumes the normal unmount already synced above;
        // lazy unmount must not wait for remaining handles to flush.
        if entry.fs.fixed_readonly().is_none() {
            let _ = entry.fs.sync();
        }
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

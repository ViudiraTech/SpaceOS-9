/*
 *       src/syscall/newmount.rs
 *       Linux file-descriptor based mount API
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! `fsopen(2)`, `fsconfig(2)`, `fsmount(2)`, `fspick(2)`, `move_mount(2)`,
//! `open_tree(2)` and `mount_setattr(2)`.
//!
//! A filesystem context fd collects parameters, `FSCONFIG_CMD_CREATE` builds
//! the superblock, and `fsmount()` turns it into a detached mount fd that
//! `move_mount()` attaches. `open_tree(OPEN_TREE_CLONE)` produces the same
//! kind of detached tree from existing mounts.

use super::fsops;
use crate::{
    sync::{Mutex, SpinLock},
    user::uaccess,
    vfs::{
        self, DetachedMount, FileSystem, Inode, InodeKind, Stat, VfsError, abi,
        fd::{FdEntry, OpenFile},
    },
};
use alloc::{format, string::String, sync::Arc, vec::Vec};

const FSOPEN_CLOEXEC: u32 = 1;
const FSPICK_CLOEXEC: u32 = 1;
const FSPICK_SYMLINK_NOFOLLOW: u32 = 2;
const FSPICK_NO_AUTOMOUNT: u32 = 4;
const FSPICK_EMPTY_PATH: u32 = 8;

const FSCONFIG_SET_FLAG: u32 = 0;
const FSCONFIG_SET_STRING: u32 = 1;
const FSCONFIG_SET_BINARY: u32 = 2;
const FSCONFIG_SET_PATH: u32 = 3;
const FSCONFIG_SET_PATH_EMPTY: u32 = 4;
const FSCONFIG_SET_FD: u32 = 5;
const FSCONFIG_CMD_CREATE: u32 = 6;
const FSCONFIG_CMD_RECONFIGURE: u32 = 7;
const FSCONFIG_CMD_CREATE_EXCL: u32 = 8;

const FSMOUNT_CLOEXEC: u32 = 1;

const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;
const MOUNT_ATTR_NOEXEC: u64 = 0x0000_0008;
const MOUNT_ATTR__ATIME: u64 = 0x0000_0070;
const MOUNT_ATTR_RELATIME: u64 = 0x0000_0000;
const MOUNT_ATTR_NOATIME: u64 = 0x0000_0010;
const MOUNT_ATTR_STRICTATIME: u64 = 0x0000_0020;
const MOUNT_ATTR_NODIRATIME: u64 = 0x0000_0080;
const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
const MOUNT_ATTR_NOSYMFOLLOW: u64 = 0x0020_0000;

const MOVE_MOUNT_F_SYMLINKS: u32 = 0x01;
const MOVE_MOUNT_F_AUTOMOUNTS: u32 = 0x02;
const MOVE_MOUNT_F_EMPTY_PATH: u32 = 0x04;
const MOVE_MOUNT_T_SYMLINKS: u32 = 0x10;
const MOVE_MOUNT_T_AUTOMOUNTS: u32 = 0x20;
const MOVE_MOUNT_T_EMPTY_PATH: u32 = 0x40;

const OPEN_TREE_CLONE: u32 = 1;
const AT_NO_AUTOMOUNT: u32 = 0x800;
const AT_RECURSIVE: u32 = 0x8000;

fn status(value: Result<i64, VfsError>) -> i64 {
    match value {
        Ok(v) => v,
        Err(e) => e.to_errno(),
    }
}

fn require_admin() -> Result<(), VfsError> {
    vfs::may_mount()
}

fn install(
    inode: Arc<dyn Inode>,
    path: String,
    flags: u32,
    cloexec: bool,
) -> Result<i64, VfsError> {
    let file = Arc::new(OpenFile::new(inode, path, flags));
    let fd = vfs::fd::install(0, FdEntry { file, cloexec })?;
    Ok(fd as i64)
}

/// Linux `MOUNT_ATTR_*` to the `MS_*` per-mount flags this VFS records.
fn attr_to_ms(attr: u64) -> u64 {
    let mut flags = 0;
    for (a, m) in [
        (MOUNT_ATTR_RDONLY, abi::MS_RDONLY),
        (MOUNT_ATTR_NOSUID, abi::MS_NOSUID),
        (MOUNT_ATTR_NODEV, abi::MS_NODEV),
        (MOUNT_ATTR_NOEXEC, abi::MS_NOEXEC),
        (MOUNT_ATTR_NODIRATIME, abi::MS_NODIRATIME),
    ] {
        if attr & a != 0 {
            flags |= m;
        }
    }
    match attr & MOUNT_ATTR__ATIME {
        MOUNT_ATTR_NOATIME => flags |= abi::MS_NOATIME,
        MOUNT_ATTR_STRICTATIME => flags |= abi::MS_STRICTATIME,
        _ => {}
    }
    flags
}

fn validate_attr(attr: u64) -> Result<(), VfsError> {
    let known = MOUNT_ATTR_RDONLY
        | MOUNT_ATTR_NOSUID
        | MOUNT_ATTR_NODEV
        | MOUNT_ATTR_NOEXEC
        | MOUNT_ATTR__ATIME
        | MOUNT_ATTR_NODIRATIME
        | MOUNT_ATTR_IDMAP
        | MOUNT_ATTR_NOSYMFOLLOW;
    if attr & !known != 0 {
        return Err(VfsError::InvalidArgument);
    }
    if !matches!(
        attr & MOUNT_ATTR__ATIME,
        MOUNT_ATTR_RELATIME | MOUNT_ATTR_NOATIME | MOUNT_ATTR_STRICTATIME
    ) {
        return Err(VfsError::InvalidArgument);
    }
    // ID-mapped mounts and nosymfollow are not supported by this VFS.
    if attr & (MOUNT_ATTR_IDMAP | MOUNT_ATTR_NOSYMFOLLOW) != 0 {
        return Err(VfsError::InvalidArgument);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Collecting parameters for a new superblock.
    Create,
    /// `FSCONFIG_CMD_CREATE` succeeded; ready for `fsmount()`.
    AwaitMount,
    /// `fspick()` context: parameters reconfigure an existing superblock.
    Reconfigure,
    /// A create/reconfigure command failed; the context is dead.
    Failed,
}

struct Context {
    fstype: String,
    source: Option<String>,
    options: Vec<String>,
    readonly: bool,
    phase: Phase,
    fs: Option<Arc<dyn FileSystem>>,
    detached: alloc::sync::Weak<MountFile>,
}

/// An `fsopen()`/`fspick()` filesystem context.
pub struct FsContextFile {
    ino: u64,
    /// Linux `fs_context::uapi_mutex`: held across user copies and mounts,
    /// both of which sleep.
    ctx: Mutex<Context>,
}

impl Inode for FsContextFile {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Regular, 0o600, 0))
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, VfsError> {
        // Linux returns queued error/warning messages; none are queued.
        Err(VfsError::NoData)
    }
}

/// An `fsmount()`/`open_tree()` mount fd. While `tree` holds mounts they
/// are detached; after `move_mount()` the fd names the attached mount.
pub struct MountFile {
    root: Arc<dyn Inode>,
    tree: SpinLock<Option<Vec<DetachedMount>>>,
    attached: SpinLock<Option<String>>,
}

impl Inode for MountFile {
    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        Ok(Some(
            self.root.open(flags)?.unwrap_or_else(|| self.root.clone()),
        ))
    }
    fn metadata(&self) -> Result<Stat, VfsError> {
        self.root.metadata()
    }
    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.root.lookup(name)
    }
    fn readdir(&self) -> Result<Vec<vfs::DirEntry>, VfsError> {
        self.root.readdir()
    }
}

fn downcast<T: Send + Sync + 'static>(inode: &Arc<dyn Inode>) -> Option<Arc<T>> {
    let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
    any.downcast::<T>().ok()
}

fn context_of(fd: i32) -> Result<Arc<FsContextFile>, VfsError> {
    let entry = super::get_open_file(fd)?;
    downcast::<FsContextFile>(&entry.file.inode).ok_or(VfsError::InvalidArgument)
}

fn user_string(pointer: u64, limit: usize) -> Result<Option<String>, VfsError> {
    if pointer == 0 {
        Ok(None)
    } else {
        uaccess::string(pointer, limit).map(Some)
    }
}

pub fn fsopen(fstype: u64, flags: u32) -> i64 {
    status((|| {
        require_admin()?;
        if flags & !FSOPEN_CLOEXEC != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let fstype = uaccess::string(fstype, 256)?;
        if !vfs::fs_type_available(&fstype) {
            return Err(VfsError::NoDevice);
        }
        let ctx = Arc::new(FsContextFile {
            ino: vfs::tree::ino(),
            ctx: Mutex::new(Context {
                fstype,
                source: None,
                options: Vec::new(),
                readonly: false,
                phase: Phase::Create,
                fs: None,
                detached: alloc::sync::Weak::new(),
            }),
        });
        install(
            ctx,
            String::from("anon_inode:[fscontext]"),
            abi::O_RDWR,
            flags & FSOPEN_CLOEXEC != 0,
        )
    })())
}

pub fn fspick(dirfd: i32, path: u64, flags: u32) -> i64 {
    status((|| {
        require_admin()?;
        if flags
            & !(FSPICK_CLOEXEC | FSPICK_SYMLINK_NOFOLLOW | FSPICK_NO_AUTOMOUNT | FSPICK_EMPTY_PATH)
            != 0
        {
            return Err(VfsError::InvalidArgument);
        }
        let (_, resolved) = fsops::resolve(
            dirfd,
            path,
            flags & FSPICK_EMPTY_PATH != 0,
            flags & FSPICK_SYMLINK_NOFOLLOW == 0,
        )?;
        let (mount, rel) = vfs::find_mount(&resolved)?;
        if !rel.is_empty() {
            return Err(VfsError::InvalidArgument);
        }
        let ctx = Arc::new(FsContextFile {
            ino: vfs::tree::ino(),
            ctx: Mutex::new(Context {
                fstype: String::from(mount.fs_type),
                source: Some(mount.device.clone()),
                options: Vec::new(),
                readonly: mount.flags & abi::MS_RDONLY != 0,
                phase: Phase::Reconfigure,
                fs: Some(mount.fs.clone()),
                detached: alloc::sync::Weak::new(),
            }),
        });
        install(
            ctx,
            String::from("anon_inode:[fscontext]"),
            abi::O_RDWR,
            flags & FSPICK_CLOEXEC != 0,
        )
    })())
}

/// Validate one parameter for `fstype` before it is queued.
fn check_param(fstype: &str, key: &str, value: Option<&str>) -> Result<(), VfsError> {
    match fstype {
        "cgroup2" => vfs::cgroup::parse_param(key, value).map(|_| ()),
        "securityfs" | "pstore" => Err(VfsError::InvalidArgument),
        "bpf" => match key {
            "mode" | "uid" | "gid" | "delegate_cmds" | "delegate_maps" | "delegate_progs"
            | "delegate_attachs" => value.map(|_| ()).ok_or(VfsError::InvalidArgument),
            _ => Err(VfsError::InvalidArgument),
        },
        _ => Ok(()),
    }
}

pub fn fsconfig(fd: i32, cmd: u32, key: u64, value: u64, aux: i32) -> i64 {
    status((|| {
        let file = context_of(fd)?;
        let mut ctx = file.ctx.lock();
        if ctx.phase == Phase::Failed || ctx.phase == Phase::AwaitMount {
            return Err(VfsError::Busy);
        }
        match cmd {
            FSCONFIG_SET_FLAG => {
                if value != 0 || aux != 0 {
                    return Err(VfsError::InvalidArgument);
                }
                let key = user_string(key, 256)?.ok_or(VfsError::InvalidArgument)?;
                match key.as_str() {
                    "ro" => ctx.readonly = true,
                    "rw" => ctx.readonly = false,
                    _ => {
                        check_param(&ctx.fstype, &key, None)?;
                        ctx.options.push(key);
                    }
                }
                Ok(0)
            }
            FSCONFIG_SET_STRING => {
                if aux != 0 {
                    return Err(VfsError::InvalidArgument);
                }
                let key = user_string(key, 256)?.ok_or(VfsError::InvalidArgument)?;
                let value = user_string(value, 4096)?.ok_or(VfsError::InvalidArgument)?;
                if key == "source" {
                    if ctx.source.is_some() && ctx.phase == Phase::Create {
                        return Err(VfsError::InvalidArgument);
                    }
                    ctx.source = Some(value);
                } else {
                    check_param(&ctx.fstype, &key, Some(&value))?;
                    ctx.options.push(format!("{key}={value}"));
                }
                Ok(0)
            }
            FSCONFIG_SET_FD => {
                if value != 0 || aux < 0 {
                    return Err(VfsError::InvalidArgument);
                }
                let key = user_string(key, 256)?.ok_or(VfsError::InvalidArgument)?;
                super::get_open_file(aux)?;
                check_param(&ctx.fstype, &key, Some("fd"))?;
                ctx.options.push(format!("{key}={aux}"));
                Ok(0)
            }
            FSCONFIG_SET_BINARY | FSCONFIG_SET_PATH | FSCONFIG_SET_PATH_EMPTY => {
                // No supported filesystem takes binary or path parameters.
                Err(VfsError::InvalidArgument)
            }
            FSCONFIG_CMD_CREATE | FSCONFIG_CMD_CREATE_EXCL => {
                if key != 0 || value != 0 || aux != 0 || ctx.phase != Phase::Create {
                    return Err(VfsError::InvalidArgument);
                }
                require_admin()?;
                let source = ctx.source.clone().unwrap_or_else(|| ctx.fstype.clone());
                let data = ctx.options.join(",");
                if cmd == FSCONFIG_CMD_CREATE_EXCL
                    && matches!(ctx.fstype.as_str(), "ext4" | "ext3" | "ext2")
                    && vfs::list_mounts().iter().any(|m| m.device == source)
                {
                    ctx.phase = Phase::Failed;
                    return Err(VfsError::Busy);
                }
                match vfs::create_fs_flags(&source, &ctx.fstype, &data, ctx.readonly) {
                    Ok(fs) => {
                        ctx.source = Some(source);
                        ctx.fs = Some(fs);
                        ctx.phase = Phase::AwaitMount;
                        Ok(0)
                    }
                    Err(error) => {
                        ctx.phase = Phase::Failed;
                        Err(error)
                    }
                }
            }
            FSCONFIG_CMD_RECONFIGURE => {
                if key != 0 || value != 0 || aux != 0 || ctx.phase != Phase::Reconfigure {
                    return Err(VfsError::InvalidArgument);
                }
                require_admin()?;
                let fs = ctx.fs.clone().ok_or(VfsError::InvalidArgument)?;
                if fs
                    .fixed_readonly()
                    .is_some_and(|fixed| fixed != ctx.readonly)
                {
                    return Err(VfsError::NotSupported);
                }
                if ctx.fstype == "cgroup2" {
                    vfs::cgroup::apply_root_flags(vfs::cgroup::parse_options(
                        &ctx.options.join(","),
                    )?);
                }
                if let Some(mount) = ctx.detached.upgrade()
                    && let Some(tree) = mount.tree.lock().as_mut()
                {
                    for node in tree.iter_mut().filter(|node| Arc::ptr_eq(&node.fs, &fs)) {
                        if ctx.readonly {
                            node.flags |= abi::MS_RDONLY;
                        } else {
                            node.flags &= !abi::MS_RDONLY;
                        }
                    }
                }
                vfs::set_superblock_readonly(&fs, ctx.readonly);
                ctx.options.clear();
                Ok(0)
            }
            _ => Err(VfsError::NotSupported),
        }
    })())
}

pub fn fsmount(fd: i32, flags: u32, attr_flags: u64) -> i64 {
    status((|| {
        require_admin()?;
        if flags & !FSMOUNT_CLOEXEC != 0 {
            return Err(VfsError::InvalidArgument);
        }
        validate_attr(attr_flags)?;
        let file = context_of(fd)?;
        let (fs, device, readonly) = {
            let mut ctx = file.ctx.lock();
            if ctx.phase != Phase::AwaitMount {
                return Err(VfsError::InvalidArgument);
            }
            let fs = ctx.fs.clone().ok_or(VfsError::InvalidArgument)?;
            if fs.fixed_readonly() == Some(false) && attr_flags & MOUNT_ATTR_RDONLY != 0 {
                return Err(VfsError::NotSupported);
            }
            ctx.phase = Phase::Reconfigure;
            ctx.options.clear();
            (fs, ctx.source.clone().unwrap_or_default(), ctx.readonly)
        };
        let mut mflags = attr_to_ms(attr_flags);
        if readonly || fs.fixed_readonly() == Some(true) {
            mflags |= abi::MS_RDONLY;
        }
        let root = fs.root_inode();
        let mount = Arc::new(MountFile {
            root,
            tree: SpinLock::new(Some(alloc::vec![DetachedMount {
                propagation: Default::default(),
                rel: String::new(),
                device,
                fs,
                flags: mflags,
                root: String::from("/"),
            }])),
            attached: SpinLock::new(None),
        });
        file.ctx.lock().detached = Arc::downgrade(&mount);
        install(
            mount,
            String::from("anon_inode:[mount]"),
            abi::O_PATH,
            flags & FSMOUNT_CLOEXEC != 0,
        )
    })())
}

/// What `open_tree(2)` hands out, before it is installed in the fd table.
struct OpenedTree {
    inode: Arc<dyn Inode>,
    resolved: String,
    cloexec: bool,
    /// The detached copy for OPEN_TREE_CLONE; `None` for a plain O_PATH open.
    clone: Option<Arc<MountFile>>,
}

/// Linux `vfs_open_tree()`.
fn open_tree_object(dirfd: i32, path: u64, flags: u32) -> Result<OpenedTree, VfsError> {
    {
        if flags
            & !(OPEN_TREE_CLONE
                | abi::O_CLOEXEC
                | abi::AT_EMPTY_PATH
                | abi::AT_SYMLINK_NOFOLLOW
                | AT_NO_AUTOMOUNT
                | AT_RECURSIVE)
            != 0
            || (flags & AT_RECURSIVE != 0 && flags & OPEN_TREE_CLONE == 0)
        {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, resolved) = fsops::resolve(
            dirfd,
            path,
            flags & abi::AT_EMPTY_PATH != 0,
            flags & abi::AT_SYMLINK_NOFOLLOW == 0,
        )?;
        let cloexec = flags & abi::O_CLOEXEC != 0;
        if flags & OPEN_TREE_CLONE == 0 {
            // Without OPEN_TREE_CLONE this is open(O_PATH) of the object.
            return Ok(OpenedTree {
                inode,
                resolved,
                cloexec,
                clone: None,
            });
        }
        require_admin()?;
        let tree = vfs::clone_tree(&resolved, flags & AT_RECURSIVE != 0)?;
        let mount = Arc::new(MountFile {
            root: inode,
            tree: SpinLock::new(Some(tree)),
            attached: SpinLock::new(None),
        });
        // Lookups through the clone see the same objects as the source.
        Ok(OpenedTree {
            inode: mount.clone(),
            resolved,
            cloexec,
            clone: Some(mount),
        })
    }
}

pub fn open_tree(dirfd: i32, path: u64, flags: u32) -> i64 {
    status((|| {
        let opened = open_tree_object(dirfd, path, flags)?;
        install(opened.inode, opened.resolved, abi::O_PATH, opened.cloexec)
    })())
}

/// open_tree_attr(2) (Linux 6.15): `open_tree()` that applies a
/// `struct mount_attr` to the opened mount before returning its descriptor,
/// as `mount_setattr()` would through that descriptor. A null attribute
/// pointer with a non-zero size is EINVAL; an all-zero attribute is a no-op.
pub fn open_tree_attr(dirfd: i32, path: u64, flags: u32, uattr: u64, size: usize) -> i64 {
    status((|| {
        if uattr == 0 && size != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let opened = open_tree_object(dirfd, path, flags)?;
        if uattr != 0
            && let Some(change) = read_mount_attr(uattr, size)?
        {
            let recursive = flags & AT_RECURSIVE != 0;
            match &opened.clone {
                Some(mount) => mount.apply(change, recursive)?,
                None => vfs::mount_setattr_path(
                    &opened.resolved,
                    change.set,
                    change.clear,
                    recursive,
                    change.propagation,
                )?,
            }
        }
        install(opened.inode, opened.resolved, abi::O_PATH, opened.cloexec)
    })())
}

pub fn move_mount(from_dfd: i32, from_path: u64, to_dfd: i32, to_path: u64, flags: u32) -> i64 {
    status((|| {
        require_admin()?;
        let known = MOVE_MOUNT_F_SYMLINKS
            | MOVE_MOUNT_F_AUTOMOUNTS
            | MOVE_MOUNT_F_EMPTY_PATH
            | MOVE_MOUNT_T_SYMLINKS
            | MOVE_MOUNT_T_AUTOMOUNTS
            | MOVE_MOUNT_T_EMPTY_PATH;
        if flags & !known != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (_, target) = fsops::resolve(
            to_dfd,
            to_path,
            flags & MOVE_MOUNT_T_EMPTY_PATH != 0,
            flags & MOVE_MOUNT_T_SYMLINKS != 0,
        )?;
        let from_name = uaccess::string(from_path, 4096)?;
        if from_name.is_empty() && flags & MOVE_MOUNT_F_EMPTY_PATH != 0 {
            let entry = super::get_open_file(from_dfd)?;
            if let Some(mount) = downcast::<MountFile>(&entry.file.inode) {
                if let Some(tree) = mount.tree.lock().take() {
                    if let Err(error) = vfs::attach_tree(&tree, &target) {
                        *mount.tree.lock() = Some(tree);
                        return Err(error);
                    }
                    *mount.attached.lock() = Some(target);
                    return Ok(0);
                }
                let source = mount
                    .attached
                    .lock()
                    .clone()
                    .ok_or(VfsError::InvalidArgument)?;
                vfs::move_mount_path(&source, &target)?;
                *mount.attached.lock() = Some(target);
                return Ok(0);
            }
        }
        let (_, source) = fsops::resolve(
            from_dfd,
            from_path,
            flags & MOVE_MOUNT_F_EMPTY_PATH != 0,
            flags & MOVE_MOUNT_F_SYMLINKS != 0,
        )?;
        vfs::move_mount_path(&source, &target)?;
        Ok(0)
    })())
}

/// `struct mount_attr` (MOUNT_ATTR_SIZE_VER0).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

unsafe impl crate::user::uaccess::UserPod for MountAttr {}

/// Mount flags a `struct mount_attr` sets and clears.
#[derive(Clone, Copy)]
struct AttrChange {
    propagation: u64,
    set: u64,
    clear: u64,
}

impl MountFile {
    /// Apply `change` to the detached tree: its root, or every mount in it.
    fn apply(&self, change: AttrChange, recursive: bool) -> Result<(), VfsError> {
        if let Some(tree) = self.tree.lock().as_mut() {
            if (change.set | change.clear) & abi::MS_RDONLY != 0
                && tree.iter().enumerate().any(|(i, m)| {
                    (i == 0 || recursive)
                        && m.fs.fixed_readonly().is_some_and(|readonly| {
                            (((m.flags & !change.clear) | change.set) & abi::MS_RDONLY != 0)
                                != readonly
                        })
                })
            {
                return Err(VfsError::NotSupported);
            }
            for (index, m) in tree.iter_mut().enumerate() {
                if index == 0 || recursive {
                    m.flags = (m.flags & !change.clear) | change.set;
                    m.propagation.change(change.propagation);
                }
            }
        }
        Ok(())
    }
}

/// Linux `wants_mount_setattr()` + `build_mount_kattr()`: read and check a
/// user `struct mount_attr` of `size` bytes. `None` when it changes nothing.
fn read_mount_attr(uattr: u64, size: usize) -> Result<Option<AttrChange>, VfsError> {
    if size > 4096 {
        return Err(VfsError::TooBig);
    }
    if size < core::mem::size_of::<MountAttr>() {
        return Err(VfsError::InvalidArgument);
    }
    require_admin()?;
    if size > core::mem::size_of::<MountAttr>() {
        // Larger, newer structures must have zeroed tails.
        let tail = uaccess::read_vec(
            uattr + core::mem::size_of::<MountAttr>() as u64,
            size - core::mem::size_of::<MountAttr>(),
            4096,
        )?;
        if tail.iter().any(|b| *b != 0) {
            return Err(VfsError::TooBig);
        }
    }
    let attr: MountAttr = uaccess::read_value(uattr)?;
    if attr.attr_set == 0 && attr.attr_clr == 0 && attr.propagation == 0 {
        return Ok(None);
    }
    check_mount_attr(&attr)?;
    let set = attr_to_ms(attr.attr_set);
    let mut clear = attr_to_ms(attr.attr_clr & !MOUNT_ATTR__ATIME);
    if attr.attr_clr & MOUNT_ATTR__ATIME != 0 {
        clear |= abi::MS_NOATIME | abi::MS_STRICTATIME;
    }
    Ok(Some(AttrChange {
        set,
        clear,
        propagation: attr.propagation,
    }))
}

pub fn mount_setattr(dirfd: i32, path: u64, flags: u32, uattr: u64, size: usize) -> i64 {
    status((|| {
        if flags & !(abi::AT_EMPTY_PATH | abi::AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_RECURSIVE)
            != 0
        {
            return Err(VfsError::InvalidArgument);
        }
        // As on Linux, an attribute that changes nothing returns before the
        // path is even looked up.
        let Some(change) = read_mount_attr(uattr, size)? else {
            return Ok(0);
        };
        let recursive = flags & AT_RECURSIVE != 0;
        let (inode, resolved) = fsops::resolve(
            dirfd,
            path,
            flags & abi::AT_EMPTY_PATH != 0,
            flags & abi::AT_SYMLINK_NOFOLLOW == 0,
        )?;
        if let Some(mount) = downcast::<MountFile>(&inode).or_else(|| {
            super::get_open_file(dirfd)
                .ok()
                .and_then(|e| downcast::<MountFile>(&e.file.inode))
                .filter(|_| flags & abi::AT_EMPTY_PATH != 0)
        }) && mount.tree.lock().is_some()
        {
            mount.apply(change, recursive)?;
            return Ok(0);
        }
        vfs::mount_setattr_path(
            &resolved,
            change.set,
            change.clear,
            recursive,
            change.propagation,
        )?;
        Ok(0)
    })())
}

/// The checks of Linux `build_mount_kattr()` that this VFS can honor.
fn check_mount_attr(attr: &MountAttr) -> Result<(), VfsError> {
    validate_attr(attr.attr_set)?;
    if attr.attr_clr
        & !(MOUNT_ATTR_RDONLY
            | MOUNT_ATTR_NOSUID
            | MOUNT_ATTR_NODEV
            | MOUNT_ATTR_NOEXEC
            | MOUNT_ATTR__ATIME
            | MOUNT_ATTR_NODIRATIME
            | MOUNT_ATTR_IDMAP
            | MOUNT_ATTR_NOSYMFOLLOW)
        != 0
        || attr.attr_set & attr.attr_clr & !MOUNT_ATTR__ATIME != 0
    {
        return Err(VfsError::InvalidArgument);
    }
    if attr.propagation != 0
        && !matches!(
            attr.propagation,
            p if p == abi::MS_PRIVATE || p == abi::MS_SLAVE || p == abi::MS_SHARED || p == abi::MS_UNBINDABLE
        )
    {
        return Err(VfsError::InvalidArgument);
    }
    Ok(())
}

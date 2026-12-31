/*
 *
 *       src/vfs/ramfs.rs
 *       In-memory hierarchical filesystem (RamFS) supporting files, directories and symlinks
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Full-featured RamFS implementation for `/` and temporary mounts.

use super::{
    abi::RAMFS_MAGIC,
    inode::{DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
};
use crate::{sync::SpinLock, user::uaccess::IoBuffer};
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_RAM_INO: AtomicU64 = AtomicU64::new(100);

const XATTR_CREATE: u32 = 1;
const XATTR_REPLACE: u32 = 2;
const XATTR_NAME_MAX: usize = 255;
const XATTR_SIZE_MAX: usize = 64 * 1024;

fn validate_xattr_name(name: &str) -> Result<(), VfsError> {
    if name.is_empty() || name.as_bytes().contains(&0) {
        return Err(VfsError::InvalidArgument);
    }
    if name.len() > XATTR_NAME_MAX {
        return Err(VfsError::Range);
    }
    Ok(())
}

fn alloc_ino() -> u64 {
    NEXT_RAM_INO.fetch_add(1, Ordering::Relaxed)
}

/// Extended attributes of an inode that only exists in memory.
pub struct Xattrs(SpinLock<BTreeMap<String, Vec<u8>>>);

impl Xattrs {
    pub const fn new() -> Self {
        Self(SpinLock::new(BTreeMap::new()))
    }

    pub fn get(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        validate_xattr_name(name)?;
        self.0.lock().get(name).cloned().ok_or(VfsError::NoData)
    }

    pub fn set(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        validate_xattr_name(name)?;
        if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0
            || (flags & XATTR_CREATE != 0 && flags & XATTR_REPLACE != 0)
        {
            return Err(VfsError::InvalidArgument);
        }
        if value.len() > XATTR_SIZE_MAX {
            return Err(VfsError::NoSpace);
        }
        let mut xattrs = self.0.lock();
        let exists = xattrs.contains_key(name);
        if flags & XATTR_CREATE != 0 && exists {
            return Err(VfsError::AlreadyExists);
        }
        if flags & XATTR_REPLACE != 0 && !exists {
            return Err(VfsError::NoData);
        }
        xattrs.insert(String::from(name), value.to_vec());
        Ok(())
    }

    pub fn list(&self) -> Vec<String> {
        self.0.lock().keys().cloned().collect()
    }

    pub fn remove(&self, name: &str) -> Result<(), VfsError> {
        validate_xattr_name(name)?;
        let removed = self.0.lock().remove(name);
        removed.map(|_| ()).ok_or(VfsError::NoData)
    }
}

enum RamNodeData {
    Regular(Arc<crate::ipc::memfd::MemFd>),
    Socket,
    Directory(BTreeMap<String, Arc<dyn Inode>>),
    Symlink(String),
}

pub struct RamInode {
    ino: u64,
    kind: InodeKind,
    mode: SpinLock<u32>,
    owner: SpinLock<(u32, u32)>,
    data: SpinLock<RamNodeData>,
    xattrs: Xattrs,
}

impl RamInode {
    /// Like inode_init_owner(), sample the caller's filesystem credentials
    /// before taking the children lock. A setgid directory propagates its
    /// group and, for subdirectories, the setgid bit itself.
    fn child_owner(&self, kind: InodeKind, mode: u32) -> (u32, u32, u32) {
        let (uid, gid) = crate::sched::current().map_or((0, 0), |task| {
            let cred = task.credentials();
            (cred.fsuid, cred.fsgid)
        });
        if *self.mode.lock() & 0o2000 == 0 {
            return (uid, gid, mode);
        }
        let inherit = if kind == InodeKind::Directory {
            0o2000
        } else {
            0
        };
        (uid, self.owner.lock().1, mode | inherit)
    }

    // Like Linux shmem, ordinary I/O and MAP_SHARED use the same pages.
    fn shmem(&self) -> Result<Arc<crate::ipc::memfd::MemFd>, VfsError> {
        match &*self.data.lock() {
            RamNodeData::Regular(file) => Ok(file.clone()),
            RamNodeData::Directory(_) => Err(VfsError::IsADirectory),
            _ => Err(VfsError::InvalidArgument),
        }
    }

    pub fn new_dir(mode: u32) -> Arc<Self> {
        Arc::new(Self {
            ino: alloc_ino(),
            kind: InodeKind::Directory,
            owner: SpinLock::new((0, 0)),
            mode: SpinLock::new(mode),
            data: SpinLock::new(RamNodeData::Directory(BTreeMap::new())),
            xattrs: Xattrs::new(),
        })
    }

    pub fn new_file(mode: u32) -> Arc<Self> {
        Arc::new(Self {
            ino: alloc_ino(),
            kind: InodeKind::Regular,
            owner: SpinLock::new((0, 0)),
            mode: SpinLock::new(mode),
            data: SpinLock::new(RamNodeData::Regular(
                crate::ipc::memfd::MemFd::create(String::new(), 0)
                    .expect("valid shmem flags")
                    .0,
            )),
            xattrs: Xattrs::new(),
        })
    }

    fn new_socket(mode: u32) -> Arc<Self> {
        Arc::new(Self {
            ino: alloc_ino(),
            kind: InodeKind::Socket,
            owner: SpinLock::new((0, 0)),
            mode: SpinLock::new(mode),
            data: SpinLock::new(RamNodeData::Socket),
            xattrs: Xattrs::new(),
        })
    }

    pub fn new_symlink(target: &str) -> Arc<Self> {
        Arc::new(Self {
            ino: alloc_ino(),
            kind: InodeKind::Symlink,
            owner: SpinLock::new((0, 0)),
            mode: SpinLock::new(0o777),
            data: SpinLock::new(RamNodeData::Symlink(String::from(target))),
            xattrs: Xattrs::new(),
        })
    }
}

impl Inode for RamInode {
    fn insert_node(&self, name: &str, node: Arc<dyn Inode>) -> Result<(), VfsError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.as_bytes().contains(&0)
            || name.len() > 255
        {
            return Err(VfsError::InvalidArgument);
        }
        if let RamNodeData::Directory(children) = &mut *self.data.lock() {
            if children.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
            children.insert(String::from(name), node);
            Ok(())
        } else {
            Err(VfsError::NotADirectory)
        }
    }
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        *self.mode.lock() = mode & 0o7777;
        Ok(())
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut owner = self.owner.lock();
        if uid != u32::MAX {
            owner.0 = uid;
        }
        if gid != u32::MAX {
            owner.1 = gid;
        }
        Ok(())
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let mode = *self.mode.lock();
        let size = match &*self.data.lock() {
            RamNodeData::Regular(file) => file.metadata()?.size,
            RamNodeData::Socket => 0,
            RamNodeData::Directory(children) => (children.len() * 64) as u64,
            RamNodeData::Symlink(target) => target.len() as u64,
        };
        let mut stat = Stat::simple(self.ino, self.kind, mode, size);
        let (uid, gid) = *self.owner.lock();
        stat.uid = uid;
        stat.gid = gid;
        Ok(stat)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        self.shmem()?.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        self.shmem()?.write_at(offset, buf)
    }

    fn read_iter(
        &self,
        offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        match self.shmem() {
            Ok(file) => file.read_iter(offset, to, length),
            Err(error) => Some(Err(error)),
        }
    }

    fn write_iter(
        &self,
        offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        match self.shmem() {
            Ok(file) => file.write_iter(offset, from, length),
            Err(error) => Some(Err(error)),
        }
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        self.shmem()?.truncate(size)
    }

    fn mmap(
        &self,
        space: &mut crate::user::UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        self.shmem()?.mmap(space, address, length, offset, prot)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        match &*self.data.lock() {
            RamNodeData::Directory(children) => children
                .get(name)
                .cloned()
                .map(|n| n as Arc<dyn Inode>)
                .ok_or(VfsError::NotFound),
            _ => Err(VfsError::NotADirectory),
        }
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.len() > 255
            || name.as_bytes().contains(&0)
            || name.contains('/')
        {
            return Err(VfsError::InvalidArgument);
        }
        let (uid, gid, mode) = self.child_owner(kind, mode);
        match &mut *self.data.lock() {
            RamNodeData::Directory(children) => {
                if children.contains_key(name) {
                    return Err(VfsError::AlreadyExists);
                }
                let node: Arc<dyn Inode> = match kind {
                    InodeKind::Regular => RamInode::new_file(mode),
                    InodeKind::Directory => RamInode::new_dir(mode),
                    InodeKind::Fifo => super::FifoInode::new(mode),
                    InodeKind::Socket => RamInode::new_socket(mode),
                    _ => return Err(VfsError::NotSupported),
                };
                node.chown(uid, gid)?;
                children.insert(String::from(name), node.clone());
                Ok(node)
            }
            _ => Err(VfsError::NotADirectory),
        }
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.create(name, InodeKind::Directory, mode)
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        let (uid, gid, mode) = self.child_owner(kind, mode);
        let node: Arc<dyn Inode> = super::special::SpecialInode::new(kind, mode, rdev)?;
        node.chown(uid, gid)?;
        self.insert_node(name, node.clone())?;
        Ok(node)
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        match &mut *self.data.lock() {
            RamNodeData::Directory(children) => {
                let existing = children.get(name).ok_or(VfsError::NotFound)?;
                if existing.metadata()?.kind == InodeKind::Directory {
                    return Err(VfsError::IsADirectory);
                }
                children.remove(name);
                Ok(())
            }
            _ => Err(VfsError::NotADirectory),
        }
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        match &mut *self.data.lock() {
            RamNodeData::Directory(children) => {
                let existing = children.get(name).ok_or(VfsError::NotFound)?;
                if existing.metadata()?.kind != InodeKind::Directory {
                    return Err(VfsError::NotADirectory);
                }
                if existing
                    .readdir()?
                    .iter()
                    .any(|e| e.name != "." && e.name != "..")
                {
                    return Err(VfsError::NotEmpty);
                }
                children.remove(name);
                Ok(())
            }
            _ => Err(VfsError::NotADirectory),
        }
    }

    fn link(&self, name: &str, target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        if target.metadata()?.kind == InodeKind::Directory {
            return Err(VfsError::NotPermitted);
        }
        self.insert_node(name, target.clone())
    }

    fn rename(
        &self,
        old_name: &str,
        new_parent: &Arc<dyn Inode>,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        let any: Arc<dyn core::any::Any + Send + Sync> = new_parent.clone();
        let destination = any
            .downcast::<RamInode>()
            .map_err(|_| VfsError::CrossDevice)?;
        if new_name.is_empty() || new_name == "." || new_name == ".." || new_name.contains('/') {
            return Err(VfsError::InvalidArgument);
        }
        let node = match &*self.data.lock() {
            RamNodeData::Directory(children) => {
                children.get(old_name).cloned().ok_or(VfsError::NotFound)?
            }
            _ => return Err(VfsError::NotADirectory),
        };
        let moving_dir = node.metadata()?.kind == InodeKind::Directory;
        let existing = match &*destination.data.lock() {
            RamNodeData::Directory(children) => children.get(new_name).cloned(),
            _ => return Err(VfsError::NotADirectory),
        };
        if let Some(existing) = existing {
            if Arc::ptr_eq(&existing, &node) {
                return Ok(());
            }
            if no_replace {
                return Err(VfsError::AlreadyExists);
            }
            let existing_dir = existing.metadata()?.kind == InodeKind::Directory;
            if moving_dir && !existing_dir {
                return Err(VfsError::NotADirectory);
            }
            if !moving_dir && existing_dir {
                return Err(VfsError::IsADirectory);
            }
            if existing_dir
                && existing
                    .readdir()?
                    .iter()
                    .any(|e| e.name != "." && e.name != "..")
            {
                return Err(VfsError::NotEmpty);
            }
        }
        if let RamNodeData::Directory(children) = &mut *destination.data.lock() {
            children.insert(String::from(new_name), node);
        }
        if let RamNodeData::Directory(children) = &mut *self.data.lock() {
            if core::ptr::eq(self, destination.as_ref()) && old_name == new_name {
                return Ok(());
            }
            children.remove(old_name);
        }
        Ok(())
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.len() > 255
            || name.as_bytes().contains(&0)
            || name.contains('/')
        {
            return Err(VfsError::InvalidArgument);
        }
        let (uid, gid, _) = self.child_owner(InodeKind::Symlink, 0o777);
        match &mut *self.data.lock() {
            RamNodeData::Directory(children) => {
                if children.contains_key(name) {
                    return Err(VfsError::AlreadyExists);
                }
                let node = RamInode::new_symlink(target);
                node.chown(uid, gid)?;
                children.insert(String::from(name), node.clone());
                Ok(node)
            }
            _ => Err(VfsError::NotADirectory),
        }
    }

    fn readlink(&self) -> Result<String, VfsError> {
        match &*self.data.lock() {
            RamNodeData::Symlink(target) => Ok(target.clone()),
            _ => Err(VfsError::InvalidArgument),
        }
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        match &*self.data.lock() {
            RamNodeData::Directory(children) => {
                let mut entries = Vec::with_capacity(children.len() + 2);
                entries.push(DirEntry {
                    ino: self.ino,
                    name: String::from("."),
                    kind: InodeKind::Directory,
                });
                entries.push(DirEntry {
                    ino: self.ino,
                    name: String::from(".."),
                    kind: InodeKind::Directory,
                });
                for (name, child) in children.iter() {
                    entries.push(DirEntry {
                        ino: child.metadata()?.ino,
                        name: name.clone(),
                        kind: child.metadata()?.kind,
                    });
                }
                Ok(entries)
            }
            _ => Err(VfsError::NotADirectory),
        }
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        self.xattrs.get(name)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        self.xattrs.set(name, value, flags)
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        Ok(self.xattrs.list())
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        self.xattrs.remove(name)
    }
}

pub struct RamFs {
    root: Arc<RamInode>,
    tmpfs: bool,
}

impl Default for RamFs {
    fn default() -> Self {
        Self::new()
    }
}

impl RamFs {
    pub fn new() -> Self {
        Self {
            root: RamInode::new_dir(0o755),
            tmpfs: false,
        }
    }

    /// Mount options describe the new root, not the covered directory.
    pub fn mount_tmpfs(options: &str) -> Result<Self, VfsError> {
        let mut mode = 0o1777;
        let (mut uid, mut gid) = crate::sched::current().map_or((0, 0), |task| {
            let cred = task.credentials();
            (cred.fsuid, cred.fsgid)
        });
        let parse_id = |value: &str| {
            value
                .parse::<u32>()
                .ok()
                .filter(|&id| id != u32::MAX)
                .ok_or(VfsError::InvalidArgument)
        };
        for opt in options.split(',') {
            let (key, value) = opt.split_once('=').unwrap_or((opt, ""));
            match key {
                "mode" => {
                    mode = u32::from_str_radix(value, 8).map_err(|_| VfsError::InvalidArgument)?
                        & 0o7777;
                }
                "uid" => uid = parse_id(value)?,
                "gid" => gid = parse_id(value)?,
                _ => {}
            }
        }
        let root = RamInode::new_dir(mode);
        root.chown(uid, gid)?;
        Ok(Self { root, tmpfs: true })
    }

    pub fn new_tmpfs() -> Self {
        Self {
            // Linux shmem_init_fs_context defaults tmpfs roots to 01777.
            root: RamInode::new_dir(0o1777),
            tmpfs: true,
        }
    }
}

impl FileSystem for RamFs {
    fn fs_type(&self) -> &'static str {
        if self.tmpfs { "tmpfs" } else { "ramfs" }
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }

    fn statfs(&self) -> Result<StatFs, VfsError> {
        let pmm_stats = crate::mm::pmm::stats();
        Ok(StatFs {
            magic: if self.tmpfs { 0x0102_1994 } else { RAMFS_MAGIC },
            block_size: 4096,
            total_blocks: pmm_stats.frames as u64,
            free_blocks: pmm_stats.free as u64,
            total_files: 4096,
            free_files: 4000,
            max_name_len: 255,
        })
    }
}

/*
 *       src/vfs/special.rs
 *       Character/block special-file inodes for in-memory filesystems
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! A special file created by `mknod(2)` on tmpfs/ramfs/devtmpfs carries only
//! its type and device number. Like Linux `init_special_inode()`, opening it
//! is routed by the VFS to whichever driver owns `rdev` at open time.

use super::{Inode, InodeKind, Stat, VfsError};
use crate::sync::SpinLock;
use alloc::{string::String, sync::Arc, vec::Vec};

/// Permission bits and owner of an inode that only exists in memory.
pub struct Attributes(SpinLock<(u32, u32, u32)>);

impl Attributes {
    /// Those of something that the current task creates.
    pub fn new(mode: u32) -> Self {
        let (uid, gid) = crate::syscall::identity::fs_ids();
        Self::owned_by(mode, uid, gid)
    }

    pub fn owned_by(mode: u32, uid: u32, gid: u32) -> Self {
        Self(SpinLock::new((mode & 0o7777, uid, gid)))
    }

    pub fn fill(&self, mut stat: Stat) -> Stat {
        (stat.mode, stat.uid, stat.gid) = *self.0.lock();
        stat
    }

    pub fn mode(&self) -> u32 {
        self.0.lock().0
    }

    pub fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.0.lock().0 = mode & 0o7777;
        Ok(())
    }

    pub fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut attributes = self.0.lock();
        attributes.1 = uid;
        attributes.2 = gid;
        Ok(())
    }
}

pub struct SpecialInode {
    ino: u64,
    kind: InodeKind,
    rdev: u64,
    attributes: Attributes,
    xattrs: super::ramfs::Xattrs,
}

impl SpecialInode {
    pub fn new(kind: InodeKind, mode: u32, rdev: u64) -> Result<Arc<Self>, VfsError> {
        if !matches!(kind, InodeKind::CharDevice | InodeKind::BlockDevice) {
            return Err(VfsError::InvalidArgument);
        }
        Ok(Arc::new(Self {
            ino: super::tree::ino(),
            kind,
            rdev,
            attributes: Attributes::new(mode),
            xattrs: super::ramfs::Xattrs::new(),
        }))
    }
}

impl Inode for SpecialInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = self
            .attributes
            .fill(Stat::simple(self.ino, self.kind, 0, 0));
        stat.rdev = self.rdev;
        stat.blocks = 0;
        Ok(stat)
    }
    fn device_special(&self) -> bool {
        true
    }
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.attributes.chmod(mode)
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.attributes.chown(uid, gid)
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

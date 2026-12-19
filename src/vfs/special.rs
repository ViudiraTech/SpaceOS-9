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
use alloc::sync::Arc;

pub struct SpecialInode {
    ino: u64,
    kind: InodeKind,
    rdev: u64,
    mode: SpinLock<u32>,
    owner: SpinLock<(u32, u32)>,
}

impl SpecialInode {
    pub fn new(kind: InodeKind, mode: u32, rdev: u64) -> Result<Arc<Self>, VfsError> {
        if !matches!(kind, InodeKind::CharDevice | InodeKind::BlockDevice) {
            return Err(VfsError::InvalidArgument);
        }
        let (uid, gid) = crate::sched::current()
            .map(|task| {
                let cred = task.credentials();
                (cred.fsuid, cred.fsgid)
            })
            .unwrap_or((0, 0));
        Ok(Arc::new(Self {
            ino: super::tree::ino(),
            kind,
            rdev,
            mode: SpinLock::new(mode & 0o7777),
            owner: SpinLock::new((uid, gid)),
        }))
    }
}

impl Inode for SpecialInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(self.ino, self.kind, *self.mode.lock(), 0);
        let (uid, gid) = *self.owner.lock();
        stat.uid = uid;
        stat.gid = gid;
        stat.rdev = self.rdev;
        stat.blocks = 0;
        Ok(stat)
    }
    fn device_special(&self) -> bool {
        true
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
}

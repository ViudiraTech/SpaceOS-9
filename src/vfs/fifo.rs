/*
 *
 *       src/vfs/fifo.rs
 *       Named pipes sharing the pipe buffer implementation
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! A FIFO inode is a persistent directory entry; each `open` returns a fresh
//! endpoint that participates in the shared reader/writer counts.  Blocking
//! open is not implemented: `open` with O_WRONLY|O_NONBLOCK returns ENXIO when
//! no reader exists, and other opens proceed immediately.

use super::{
    abi,
    inode::{Inode, InodeKind, Stat, VfsError},
    pipe::{Pipe, PipeEndInode},
    ramfs::Xattrs,
    special::Attributes,
};
use alloc::{string::String, sync::Arc, vec::Vec};

pub struct FifoInode {
    pub(super) pipe: Arc<Pipe>,
    pub(super) ino: u64,
    pub(super) attributes: Arc<Attributes>,
    xattrs: Xattrs,
}

impl FifoInode {
    pub fn new(mode: u32) -> Arc<Self> {
        Arc::new(Self {
            pipe: Pipe::new(0, 0),
            ino: super::tree::ino(),
            attributes: Arc::new(Attributes::new(mode)),
            xattrs: Xattrs::new(),
        })
    }
}

impl Inode for FifoInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(self
            .attributes
            .fill(Stat::simple(self.ino, InodeKind::Fifo, 0, 0)))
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

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let access = flags & abi::O_ACCMODE;
        let (can_read, can_write) = match access {
            abi::O_RDONLY => (true, false),
            abi::O_WRONLY => (false, true),
            _ => (true, true),
        };
        let nonblock = flags & abi::O_NONBLOCK != 0;
        PipeEndInode::open(self, can_read, can_write, nonblock)
            .map(|end| Some(Arc::new(end) as Arc<dyn Inode>))
    }
}

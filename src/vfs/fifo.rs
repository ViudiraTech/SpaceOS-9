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
};
use alloc::sync::Arc;

pub struct FifoInode {
    pipe: Arc<Pipe>,
    ino: u64,
}

impl FifoInode {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pipe: Pipe::new(0, 0),
            ino: super::tree::ino(),
        })
    }
}

impl Inode for FifoInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::Fifo, 0o600, 0))
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let access = flags & abi::O_ACCMODE;
        let (can_read, can_write) = match access {
            abi::O_RDONLY => (true, false),
            abi::O_WRONLY => (false, true),
            _ => (true, true),
        };
        let nonblock = flags & abi::O_NONBLOCK != 0;
        PipeEndInode::open(&self.pipe, can_read, can_write, nonblock, self.ino)
            .map(|end| Some(Arc::new(end) as Arc<dyn Inode>))
    }
}

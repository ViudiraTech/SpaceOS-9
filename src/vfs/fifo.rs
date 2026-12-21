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
    fd::{PipeBuffer, PipeEndInode},
    inode::{Inode, InodeKind, Stat, VfsError},
};
use crate::sync::SpinLock;
use alloc::sync::Arc;
use core::sync::atomic::AtomicBool;

pub struct FifoInode {
    shared: Arc<SpinLock<PipeBuffer>>,
    ino: u64,
}

impl FifoInode {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(SpinLock::new(PipeBuffer::new(0, 0))),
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
        {
            let mut pipe = self.shared.lock();
            if can_write && !can_read && nonblock && pipe.readers == 0 {
                return Err(VfsError::NoSuchDeviceOrAddress);
            }
            if can_read {
                pipe.readers = pipe.readers.saturating_add(1);
            }
            if can_write {
                pipe.writers = pipe.writers.saturating_add(1);
            }
        }
        Ok(Some(Arc::new(PipeEndInode {
            shared: self.shared.clone(),
            can_read,
            can_write,
            direct: AtomicBool::new(false),
            nonblock: AtomicBool::new(nonblock),
            ino: self.ino,
        })))
    }
}

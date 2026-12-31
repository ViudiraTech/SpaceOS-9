/*
 *
 *       src/vfs/fuse.rs
 *       Linux FUSE v7.31 ABI (/dev/fuse character device and FuseFs filesystem)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Userspace filesystem support implementing Linux `include/uapi/linux/fuse.h`
//! (protocol ABI 7.31):
//!
//! - `/dev/fuse` (misc char device 10:229): each `open()` allocates an
//!   independent `FuseConnection` session.
//! - `mount -t fuse -o fd=<N>,rootmode=...,user_id=...,group_id=...`: binds
//!   the open `/dev/fuse` file descriptor to a `FuseFs` instance and queues an
//!   asynchronous `FUSE_INIT` handshake (matching Linux so single-threaded
//!   daemons never deadlock inside `mount(2)`).
//! - All VFS operations serialize requests onto the connection queue, wake
//!   `/dev/fuse` readers/pollers, and wait interruptibly for the matching
//!   `unique` reply (or connection teardown -> `ENOTCONN`).

use super::{
    abi,
    inode::{CacheMode, DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
};
use crate::{
    kinfo,
    sched::{WaitQueueHead, WaitResult},
    sync::SpinLock,
};
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

// ----------------------------------------------------------------- FUSE ABI

pub const FUSE_KERNEL_VERSION: u32 = 7;
pub const FUSE_KERNEL_MINOR_VERSION: u32 = 31;
pub const FUSE_ROOT_ID: u64 = 1;
pub const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
pub const FUSE_DEV_MAJOR: u64 = 10;
pub const FUSE_DEV_MINOR: u64 = 229;
pub const FUSE_DEV_RDEV: u64 = abi::makedev(FUSE_DEV_MAJOR, FUSE_DEV_MINOR);
pub const FUSE_MIN_READ_BUFFER: usize = 8192;
pub const FUSE_DEFAULT_MAX_WRITE: u32 = 128 * 1024;
pub const FUSE_MAX_READ_CHUNK: usize = 128 * 1024;
const FUSE_MAX_XATTR_SIZE: usize = 64 * 1024;

// Opcodes (`enum fuse_opcode`)
pub const FUSE_LOOKUP: u32 = 1;
pub const FUSE_FORGET: u32 = 2;
pub const FUSE_GETATTR: u32 = 3;
pub const FUSE_SETATTR: u32 = 4;
pub const FUSE_READLINK: u32 = 5;
pub const FUSE_SYMLINK: u32 = 6;
pub const FUSE_MKNOD: u32 = 8;
pub const FUSE_MKDIR: u32 = 9;
pub const FUSE_UNLINK: u32 = 10;
pub const FUSE_RMDIR: u32 = 11;
pub const FUSE_RENAME: u32 = 12;
pub const FUSE_LINK: u32 = 13;
pub const FUSE_OPEN: u32 = 14;
pub const FUSE_READ: u32 = 15;
pub const FUSE_WRITE: u32 = 16;
pub const FUSE_STATFS: u32 = 17;
pub const FUSE_RELEASE: u32 = 18;
pub const FUSE_FSYNC: u32 = 20;
pub const FUSE_SETXATTR: u32 = 21;
pub const FUSE_GETXATTR: u32 = 22;
pub const FUSE_LISTXATTR: u32 = 23;
pub const FUSE_REMOVEXATTR: u32 = 24;
pub const FUSE_FLUSH: u32 = 25;
pub const FUSE_INIT: u32 = 26;
pub const FUSE_OPENDIR: u32 = 27;
pub const FUSE_READDIR: u32 = 28;
pub const FUSE_RELEASEDIR: u32 = 29;
pub const FUSE_FSYNCDIR: u32 = 30;
pub const FUSE_CREATE: u32 = 35;
pub const FUSE_DESTROY: u32 = 38;
pub const FUSE_RENAME2: u32 = 45;

// `FuseSetattrIn::valid` flags (`FATTR_*`)
pub const FATTR_MODE: u32 = 1 << 0;
pub const FATTR_UID: u32 = 1 << 1;
pub const FATTR_GID: u32 = 1 << 2;
pub const FATTR_SIZE: u32 = 1 << 3;
pub const FATTR_ATIME: u32 = 1 << 4;
pub const FATTR_MTIME: u32 = 1 << 5;
pub const FATTR_FH: u32 = 1 << 6;
pub const FATTR_ATIME_NOW: u32 = 1 << 7;
pub const FATTR_MTIME_NOW: u32 = 1 << 8;
pub const FATTR_CTIME: u32 = 1 << 10;

// `FuseGetattrIn::getattr_flags`
pub const FUSE_GETATTR_FH: u32 = 1 << 0;

// `FuseInitIn::flags` / `FuseInitOut::flags`
pub const FUSE_ASYNC_READ: u32 = 1 << 0;
pub const FUSE_BIG_WRITES: u32 = 1 << 5;
pub const FUSE_MAX_PAGES: u32 = 1 << 22;

const RENAME_NOREPLACE: u32 = 1 << 0;

// ------------------------------------------------------------ wire structures

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseInHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub nodeid: u64,
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseOutHeader {
    pub len: u32,
    pub error: i32,
    pub unique: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseInitIn {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseInitOut {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub max_write: u32,
    pub time_gran: u32,
    pub max_pages: u16,
    pub map_alignment: u16,
    pub unused: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseEntryOut {
    pub nodeid: u64,
    pub generation: u64,
    pub entry_valid: u64,
    pub attr_valid: u64,
    pub entry_valid_nsec: u32,
    pub attr_valid_nsec: u32,
    pub attr: FuseAttr,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseAttrOut {
    pub attr_valid: u64,
    pub attr_valid_nsec: u32,
    pub dummy: u32,
    pub attr: FuseAttr,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseGetattrIn {
    pub getattr_flags: u32,
    pub dummy: u32,
    pub fh: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseSetattrIn {
    pub valid: u32,
    pub padding: u32,
    pub fh: u64,
    pub size: u64,
    pub lock_owner: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub unused4: u32,
    pub uid: u32,
    pub gid: u32,
    pub unused5: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseOpenIn {
    pub flags: u32,
    pub open_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseOpenOut {
    pub fh: u64,
    pub open_flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseCreateIn {
    pub flags: u32,
    pub mode: u32,
    pub umask: u32,
    pub open_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseMkdirIn {
    pub mode: u32,
    pub umask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseMknodIn {
    pub mode: u32,
    pub rdev: u32,
    pub umask: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseRenameIn {
    pub newdir: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseRename2In {
    pub newdir: u64,
    pub flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseLinkIn {
    pub oldnodeid: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseReadIn {
    pub fh: u64,
    pub offset: u64,
    pub size: u32,
    pub read_flags: u32,
    pub lock_owner: u64,
    pub flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseWriteIn {
    pub fh: u64,
    pub offset: u64,
    pub size: u32,
    pub write_flags: u32,
    pub lock_owner: u64,
    pub flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseWriteOut {
    pub size: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseReleaseIn {
    pub fh: u64,
    pub flags: u32,
    pub release_flags: u32,
    pub lock_owner: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseFlushIn {
    pub fh: u64,
    pub unused: u32,
    pub padding: u32,
    pub lock_owner: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseFsyncIn {
    pub fh: u64,
    pub fsync_flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseForgetIn {
    pub nlookup: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseSetxattrIn {
    pub size: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseGetxattrIn {
    pub size: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseGetxattrOut {
    pub size: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseKstatfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
    pub padding: u32,
    pub spare: [u32; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseStatfsOut {
    pub st: FuseKstatfs,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FuseDirent {
    pub ino: u64,
    pub off: u64,
    pub namelen: u32,
    pub typ: u32,
}

const _: () = {
    assert!(size_of::<FuseInHeader>() == 40);
    assert!(size_of::<FuseOutHeader>() == 16);
    assert!(size_of::<FuseInitIn>() == 16);
    assert!(size_of::<FuseInitOut>() == 64);
    assert!(size_of::<FuseAttr>() == 88);
    assert!(size_of::<FuseEntryOut>() == 128);
    assert!(size_of::<FuseAttrOut>() == 104);
    assert!(size_of::<FuseGetattrIn>() == 16);
    assert!(size_of::<FuseSetattrIn>() == 88);
    assert!(size_of::<FuseOpenIn>() == 8);
    assert!(size_of::<FuseOpenOut>() == 16);
    assert!(size_of::<FuseCreateIn>() == 16);
    assert!(size_of::<FuseMkdirIn>() == 8);
    assert!(size_of::<FuseMknodIn>() == 16);
    assert!(size_of::<FuseRenameIn>() == 8);
    assert!(size_of::<FuseRename2In>() == 16);
    assert!(size_of::<FuseLinkIn>() == 8);
    assert!(size_of::<FuseReadIn>() == 40);
    assert!(size_of::<FuseWriteIn>() == 40);
    assert!(size_of::<FuseWriteOut>() == 8);
    assert!(size_of::<FuseReleaseIn>() == 24);
    assert!(size_of::<FuseFlushIn>() == 24);
    assert!(size_of::<FuseFsyncIn>() == 16);
    assert!(size_of::<FuseForgetIn>() == 8);
    assert!(size_of::<FuseSetxattrIn>() == 8);
    assert!(size_of::<FuseGetxattrIn>() == 8);
    assert!(size_of::<FuseGetxattrOut>() == 8);
    assert!(size_of::<FuseKstatfs>() == 80);
    assert!(size_of::<FuseStatfsOut>() == 80);
    assert!(size_of::<FuseDirent>() == 24);
};

// ------------------------------------------------------ safe wire codecs

#[inline]
fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[inline]
fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

impl FuseInHeader {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.len);
        push_u32(out, self.opcode);
        push_u64(out, self.unique);
        push_u64(out, self.nodeid);
        push_u32(out, self.uid);
        push_u32(out, self.gid);
        push_u32(out, self.pid);
        push_u32(out, self.padding);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::InvalidArgument);
        }
        Ok(Self {
            len: read_u32(buf, 0),
            opcode: read_u32(buf, 4),
            unique: read_u64(buf, 8),
            nodeid: read_u64(buf, 16),
            uid: read_u32(buf, 24),
            gid: read_u32(buf, 28),
            pid: read_u32(buf, 32),
            padding: read_u32(buf, 36),
        })
    }
}

impl FuseOutHeader {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.len);
        push_i32(out, self.error);
        push_u64(out, self.unique);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::InvalidArgument);
        }
        Ok(Self {
            len: read_u32(buf, 0),
            error: read_i32(buf, 4),
            unique: read_u64(buf, 8),
        })
    }
}

impl FuseInitIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.major);
        push_u32(out, self.minor);
        push_u32(out, self.max_readahead);
        push_u32(out, self.flags);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::InvalidArgument);
        }
        Ok(Self {
            major: read_u32(buf, 0),
            minor: read_u32(buf, 4),
            max_readahead: read_u32(buf, 8),
            flags: read_u32(buf, 12),
        })
    }
}

impl FuseInitOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.major);
        push_u32(out, self.minor);
        push_u32(out, self.max_readahead);
        push_u32(out, self.flags);
        push_u16(out, self.max_background);
        push_u16(out, self.congestion_threshold);
        push_u32(out, self.max_write);
        push_u32(out, self.time_gran);
        push_u16(out, self.max_pages);
        push_u16(out, self.map_alignment);
        for word in self.unused {
            push_u32(out, word);
        }
    }

    /// Parse `FuseInitOut`, accepting shorter pre-7.23 payloads (`>= 8` bytes).
    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < 8 {
            return Err(VfsError::IoError);
        }
        let mut padded = [0u8; size_of::<Self>()];
        let take = buf.len().min(padded.len());
        padded[..take].copy_from_slice(&buf[..take]);
        let mut unused = [0u32; 8];
        for (i, slot) in unused.iter_mut().enumerate() {
            *slot = read_u32(&padded, 32 + i * 4);
        }
        Ok(Self {
            major: read_u32(&padded, 0),
            minor: read_u32(&padded, 4),
            max_readahead: read_u32(&padded, 8),
            flags: read_u32(&padded, 12),
            max_background: read_u16(&padded, 16),
            congestion_threshold: read_u16(&padded, 18),
            max_write: read_u32(&padded, 20),
            time_gran: read_u32(&padded, 24),
            max_pages: read_u16(&padded, 28),
            map_alignment: read_u16(&padded, 30),
            unused,
        })
    }
}

impl FuseAttr {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.ino);
        push_u64(out, self.size);
        push_u64(out, self.blocks);
        push_u64(out, self.atime);
        push_u64(out, self.mtime);
        push_u64(out, self.ctime);
        push_u32(out, self.atimensec);
        push_u32(out, self.mtimensec);
        push_u32(out, self.ctimensec);
        push_u32(out, self.mode);
        push_u32(out, self.nlink);
        push_u32(out, self.uid);
        push_u32(out, self.gid);
        push_u32(out, self.rdev);
        push_u32(out, self.blksize);
        push_u32(out, self.flags);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            ino: read_u64(buf, 0),
            size: read_u64(buf, 8),
            blocks: read_u64(buf, 16),
            atime: read_u64(buf, 24),
            mtime: read_u64(buf, 32),
            ctime: read_u64(buf, 40),
            atimensec: read_u32(buf, 48),
            mtimensec: read_u32(buf, 52),
            ctimensec: read_u32(buf, 56),
            mode: read_u32(buf, 60),
            nlink: read_u32(buf, 64),
            uid: read_u32(buf, 68),
            gid: read_u32(buf, 72),
            rdev: read_u32(buf, 76),
            blksize: read_u32(buf, 80),
            flags: read_u32(buf, 84),
        })
    }

    pub fn to_stat(&self, dev: u64) -> Stat {
        let kind = kind_from_mode(self.mode);
        let blksize = if self.blksize != 0 {
            u64::from(self.blksize)
        } else {
            4096
        };
        Stat {
            dev,
            ino: self.ino,
            kind,
            mode: self.mode & 0o7777,
            nlink: self.nlink.max(1),
            uid: self.uid,
            gid: self.gid,
            rdev: u64::from(self.rdev),
            size: self.size,
            blksize,
            blocks: self.blocks,
            mtime: self.mtime as i64,
            mtime_nsec: i64::from(self.mtimensec),
            atime: self.atime as i64,
            atime_nsec: i64::from(self.atimensec),
            ctime: self.ctime as i64,
            ctime_nsec: i64::from(self.ctimensec),
        }
    }
}

impl FuseEntryOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.nodeid);
        push_u64(out, self.generation);
        push_u64(out, self.entry_valid);
        push_u64(out, self.attr_valid);
        push_u32(out, self.entry_valid_nsec);
        push_u32(out, self.attr_valid_nsec);
        self.attr.write_to(out);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            nodeid: read_u64(buf, 0),
            generation: read_u64(buf, 8),
            entry_valid: read_u64(buf, 16),
            attr_valid: read_u64(buf, 24),
            entry_valid_nsec: read_u32(buf, 32),
            attr_valid_nsec: read_u32(buf, 36),
            attr: FuseAttr::parse(&buf[40..])?,
        })
    }
}

impl FuseAttrOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.attr_valid);
        push_u32(out, self.attr_valid_nsec);
        push_u32(out, self.dummy);
        self.attr.write_to(out);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            attr_valid: read_u64(buf, 0),
            attr_valid_nsec: read_u32(buf, 8),
            dummy: read_u32(buf, 12),
            attr: FuseAttr::parse(&buf[16..])?,
        })
    }
}

impl FuseGetattrIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.getattr_flags);
        push_u32(out, self.dummy);
        push_u64(out, self.fh);
    }
}

impl FuseSetattrIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.valid);
        push_u32(out, self.padding);
        push_u64(out, self.fh);
        push_u64(out, self.size);
        push_u64(out, self.lock_owner);
        push_u64(out, self.atime);
        push_u64(out, self.mtime);
        push_u64(out, self.ctime);
        push_u32(out, self.atimensec);
        push_u32(out, self.mtimensec);
        push_u32(out, self.ctimensec);
        push_u32(out, self.mode);
        push_u32(out, self.unused4);
        push_u32(out, self.uid);
        push_u32(out, self.gid);
        push_u32(out, self.unused5);
    }
}

impl FuseOpenIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.flags);
        push_u32(out, self.open_flags);
    }
}

impl FuseOpenOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.fh);
        push_u32(out, self.open_flags);
        push_u32(out, self.padding);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            fh: read_u64(buf, 0),
            open_flags: read_u32(buf, 8),
            padding: read_u32(buf, 12),
        })
    }
}

impl FuseCreateIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.flags);
        push_u32(out, self.mode);
        push_u32(out, self.umask);
        push_u32(out, self.open_flags);
    }
}

impl FuseMkdirIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.mode);
        push_u32(out, self.umask);
    }
}

impl FuseMknodIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.mode);
        push_u32(out, self.rdev);
        push_u32(out, self.umask);
        push_u32(out, self.padding);
    }
}

impl FuseRenameIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.newdir);
    }
}

impl FuseRename2In {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.newdir);
        push_u32(out, self.flags);
        push_u32(out, self.padding);
    }
}

impl FuseLinkIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.oldnodeid);
    }
}

impl FuseReadIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.fh);
        push_u64(out, self.offset);
        push_u32(out, self.size);
        push_u32(out, self.read_flags);
        push_u64(out, self.lock_owner);
        push_u32(out, self.flags);
        push_u32(out, self.padding);
    }
}

impl FuseWriteIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.fh);
        push_u64(out, self.offset);
        push_u32(out, self.size);
        push_u32(out, self.write_flags);
        push_u64(out, self.lock_owner);
        push_u32(out, self.flags);
        push_u32(out, self.padding);
    }
}

impl FuseWriteOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.size);
        push_u32(out, self.padding);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            size: read_u32(buf, 0),
            padding: read_u32(buf, 4),
        })
    }
}

impl FuseReleaseIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.fh);
        push_u32(out, self.flags);
        push_u32(out, self.release_flags);
        push_u64(out, self.lock_owner);
    }
}

impl FuseFlushIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.fh);
        push_u32(out, self.unused);
        push_u32(out, self.padding);
        push_u64(out, self.lock_owner);
    }
}

impl FuseFsyncIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.fh);
        push_u32(out, self.fsync_flags);
        push_u32(out, self.padding);
    }
}

impl FuseForgetIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.nlookup);
    }
}

impl FuseSetxattrIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.size);
        push_u32(out, self.flags);
    }
}

impl FuseGetxattrIn {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.size);
        push_u32(out, self.padding);
    }
}

impl FuseGetxattrOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u32(out, self.size);
        push_u32(out, self.padding);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            size: read_u32(buf, 0),
            padding: read_u32(buf, 4),
        })
    }
}

impl FuseKstatfs {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        push_u64(out, self.blocks);
        push_u64(out, self.bfree);
        push_u64(out, self.bavail);
        push_u64(out, self.files);
        push_u64(out, self.ffree);
        push_u32(out, self.bsize);
        push_u32(out, self.namelen);
        push_u32(out, self.frsize);
        push_u32(out, self.padding);
        for word in self.spare {
            push_u32(out, word);
        }
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        let mut spare = [0u32; 6];
        for (i, slot) in spare.iter_mut().enumerate() {
            *slot = read_u32(buf, 56 + i * 4);
        }
        Ok(Self {
            blocks: read_u64(buf, 0),
            bfree: read_u64(buf, 8),
            bavail: read_u64(buf, 16),
            files: read_u64(buf, 24),
            ffree: read_u64(buf, 32),
            bsize: read_u32(buf, 40),
            namelen: read_u32(buf, 44),
            frsize: read_u32(buf, 48),
            padding: read_u32(buf, 52),
            spare,
        })
    }
}

impl FuseStatfsOut {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        self.st.write_to(out);
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        Ok(Self {
            st: FuseKstatfs::parse(buf)?,
        })
    }
}

impl FuseDirent {
    pub fn write_entry(out: &mut Vec<u8>, ino: u64, off: u64, typ: u32, name: &[u8]) {
        push_u64(out, ino);
        push_u64(out, off);
        push_u32(out, name.len() as u32);
        push_u32(out, typ);
        out.extend_from_slice(name);
        let pad = (8 - ((24 + name.len()) & 7)) & 7;
        for _ in 0..pad {
            out.push(0);
        }
    }

    pub fn parse(buf: &[u8]) -> Result<Self, VfsError> {
        if buf.len() < size_of::<Self>() {
            return Err(VfsError::IoError);
        }
        Ok(Self {
            ino: read_u64(buf, 0),
            off: read_u64(buf, 8),
            namelen: read_u32(buf, 16),
            typ: read_u32(buf, 20),
        })
    }
}

// --------------------------------------------------------- helper conversions

fn kind_from_mode(mode: u32) -> InodeKind {
    match mode & abi::S_IFMT {
        abi::S_IFREG => InodeKind::Regular,
        abi::S_IFDIR => InodeKind::Directory,
        abi::S_IFCHR => InodeKind::CharDevice,
        abi::S_IFBLK => InodeKind::BlockDevice,
        abi::S_IFLNK => InodeKind::Symlink,
        abi::S_IFIFO => InodeKind::Fifo,
        abi::S_IFSOCK => InodeKind::Socket,
        _ => InodeKind::Regular,
    }
}

fn mode_bits_for_kind(kind: InodeKind) -> u32 {
    match kind {
        InodeKind::Regular => abi::S_IFREG,
        InodeKind::Directory => abi::S_IFDIR,
        InodeKind::CharDevice => abi::S_IFCHR,
        InodeKind::BlockDevice => abi::S_IFBLK,
        InodeKind::Symlink => abi::S_IFLNK,
        InodeKind::Fifo => abi::S_IFIFO,
        InodeKind::Socket => abi::S_IFSOCK,
    }
}

fn kind_from_dtype(typ: u32) -> InodeKind {
    match typ as u8 {
        abi::DT_REG => InodeKind::Regular,
        abi::DT_DIR => InodeKind::Directory,
        abi::DT_CHR => InodeKind::CharDevice,
        abi::DT_BLK => InodeKind::BlockDevice,
        abi::DT_LNK => InodeKind::Symlink,
        abi::DT_FIFO => InodeKind::Fifo,
        abi::DT_SOCK => InodeKind::Socket,
        _ => InodeKind::Regular,
    }
}

fn errno_to_vfs_error(error: i32) -> VfsError {
    let code = i64::from(error.unsigned_abs());
    match code {
        abi::ENOENT => VfsError::NotFound,
        abi::EEXIST => VfsError::AlreadyExists,
        abi::ENOTDIR => VfsError::NotADirectory,
        abi::EISDIR => VfsError::IsADirectory,
        abi::ENOTEMPTY => VfsError::NotEmpty,
        abi::EINVAL => VfsError::InvalidArgument,
        abi::EBADF => VfsError::BadFileDescriptor,
        abi::EACCES => VfsError::PermissionDenied,
        abi::EPERM => VfsError::NotPermitted,
        abi::EROFS => VfsError::ReadOnlyFs,
        abi::ENOSPC => VfsError::NoSpace,
        abi::EIO => VfsError::IoError,
        abi::ENOSYS | abi::EOPNOTSUPP => VfsError::NotSupported,
        abi::ELOOP => VfsError::TooManySymlinks,
        abi::ENAMETOOLONG => VfsError::NameTooLong,
        abi::EBUSY => VfsError::Busy,
        abi::EFAULT => VfsError::Fault,
        abi::EAGAIN => VfsError::WouldBlock,
        abi::ESPIPE => VfsError::IllegalSeek,
        abi::EMFILE => VfsError::TooManyOpenFiles,
        abi::ENFILE => VfsError::FileTableFull,
        abi::ENOTTY => VfsError::NotATty,
        abi::EPIPE => VfsError::BrokenPipe,
        abi::ENOMEM => VfsError::NoMemory,
        abi::ENODEV => VfsError::NoDevice,
        abi::ENXIO => VfsError::NoSuchDeviceOrAddress,
        abi::ETIMEDOUT => VfsError::TimedOut,
        abi::EXDEV => VfsError::CrossDevice,
        abi::ENOTCONN => VfsError::NotConnected,
        abi::EINTR => VfsError::Interrupted,
        abi::ENODATA => VfsError::NoData,
        abi::ERANGE => VfsError::Range,
        _ => VfsError::IoError,
    }
}

fn current_ids() -> (u32, u32, u32) {
    match crate::sched::current() {
        Some(task) => {
            let creds = task.credentials();
            let pid = task.stats().tgid as u32;
            (creds.fsuid, creds.fsgid, pid)
        }
        None => (0, 0, 0),
    }
}

// ------------------------------------------------------ connection & channel

struct ReplySlot {
    result: SpinLock<Option<Result<Vec<u8>, VfsError>>>,
    waitq: WaitQueueHead,
}

impl ReplySlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            result: SpinLock::new(None),
            waitq: WaitQueueHead::new(),
        })
    }

    fn complete(&self, res: Result<Vec<u8>, VfsError>) {
        *self.result.lock() = Some(res);
        self.waitq.wake_all();
    }
}

struct PendingReq {
    payload: Vec<u8>,
}

struct ConnInner {
    pending: VecDeque<PendingReq>,
    in_flight: BTreeMap<u64, Arc<ReplySlot>>,
    /// Fire-and-forget requests (`RELEASE`, `RELEASEDIR`, `FLUSH`, `DESTROY`,
    /// or interrupted callers) whose daemon replies should still be accepted.
    async_in_flight: BTreeSet<u64>,
    init_unique: Option<u64>,
    initialized: bool,
    aborted: bool,
    minor: u32,
    flags: u32,
    max_write: u32,
}

/// Shared channel between one open `/dev/fuse` file description and its mounted
/// `FuseFs` filesystem.
pub struct FuseConnection {
    inner: SpinLock<ConnInner>,
    next_unique: AtomicU64,
    mounted: AtomicBool,
    aborted_fast: AtomicBool,
    read_gen: AtomicU64,
    dev_waitq: WaitQueueHead,
    init_waitq: WaitQueueHead,
}

impl FuseConnection {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: SpinLock::new(ConnInner {
                pending: VecDeque::new(),
                in_flight: BTreeMap::new(),
                async_in_flight: BTreeSet::new(),
                init_unique: None,
                initialized: false,
                aborted: false,
                minor: FUSE_KERNEL_MINOR_VERSION,
                flags: 0,
                max_write: FUSE_DEFAULT_MAX_WRITE,
            }),
            next_unique: AtomicU64::new(1),
            mounted: AtomicBool::new(false),
            aborted_fast: AtomicBool::new(false),
            read_gen: AtomicU64::new(0),
            dev_waitq: WaitQueueHead::new(),
            init_waitq: WaitQueueHead::new(),
        })
    }

    fn alloc_unique(&self) -> u64 {
        self.next_unique.fetch_add(1, Ordering::Relaxed)
    }

    fn is_aborted(&self) -> bool {
        self.aborted_fast.load(Ordering::Acquire)
    }

    fn max_write(&self) -> usize {
        self.inner.lock().max_write as usize
    }

    pub fn negotiated_version(&self) -> (u32, u32) {
        let inner = self.inner.lock();
        (FUSE_KERNEL_VERSION, inner.minor)
    }

    pub fn negotiated_flags(&self) -> u32 {
        self.inner.lock().flags
    }

    fn notify_dev(&self) {
        self.read_gen.fetch_add(1, Ordering::Release);
        self.dev_waitq.wake_one();
        crate::ipc::wake_object(self as *const FuseConnection);
    }

    /// Tear down the connection (e.g. `/dev/fuse` closed) and fail all waiters
    /// with `-ENOTCONN`.
    pub fn abort(&self) {
        self.aborted_fast.store(true, Ordering::Release);
        let slots: Vec<Arc<ReplySlot>> = {
            let mut inner = self.inner.lock();
            if inner.aborted {
                return;
            }
            inner.aborted = true;
            inner.pending.clear();
            inner.async_in_flight.clear();
            inner.init_unique = None;
            core::mem::take(&mut inner.in_flight)
                .into_values()
                .collect()
        };
        for slot in slots {
            slot.complete(Err(VfsError::NotConnected));
        }
        self.init_waitq.wake_all();
        self.dev_waitq.wake_all();
        crate::ipc::wake_object(self as *const FuseConnection);
    }

    /// Queue the asynchronous `FUSE_INIT` handshake without blocking `mount()`.
    fn enqueue_init(&self) -> Result<(), VfsError> {
        let unique = self.alloc_unique();
        let mut body = Vec::with_capacity(size_of::<FuseInitIn>());
        FuseInitIn {
            major: FUSE_KERNEL_VERSION,
            minor: FUSE_KERNEL_MINOR_VERSION,
            max_readahead: FUSE_MAX_READ_CHUNK as u32,
            flags: FUSE_ASYNC_READ | FUSE_BIG_WRITES | FUSE_MAX_PAGES,
        }
        .write_to(&mut body);

        let mut frame = Vec::with_capacity(size_of::<FuseInHeader>() + body.len());
        FuseInHeader {
            len: (size_of::<FuseInHeader>() + body.len()) as u32,
            opcode: FUSE_INIT,
            unique,
            nodeid: 0,
            uid: 0,
            gid: 0,
            pid: 0,
            padding: 0,
        }
        .write_to(&mut frame);
        frame.extend_from_slice(&body);

        {
            let mut inner = self.inner.lock();
            if inner.aborted {
                return Err(VfsError::NotConnected);
            }
            inner.init_unique = Some(unique);
            inner.pending.push_back(PendingReq { payload: frame });
        }
        self.notify_dev();
        Ok(())
    }

    /// Wait until the daemon completes `FUSE_INIT` (or aborts the connection).
    fn ensure_initialized(&self) -> Result<(), VfsError> {
        {
            let inner = self.inner.lock();
            if inner.aborted {
                return Err(VfsError::NotConnected);
            }
            if inner.initialized {
                return Ok(());
            }
        }
        let wait_res = self.init_waitq.wait_interruptible(|| {
            let inner = self.inner.lock();
            inner.initialized || inner.aborted
        });
        if wait_res == WaitResult::Interrupted {
            return Err(VfsError::Interrupted);
        }
        let inner = self.inner.lock();
        if inner.aborted || !inner.initialized {
            Err(VfsError::NotConnected)
        } else {
            Ok(())
        }
    }

    /// Send a synchronous FUSE request and wait interruptibly for the reply.
    fn call(&self, opcode: u32, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, VfsError> {
        self.ensure_initialized()?;
        let unique = self.alloc_unique();
        let (uid, gid, pid) = current_ids();
        let total_len = size_of::<FuseInHeader>()
            .checked_add(body.len())
            .ok_or(VfsError::InvalidArgument)?;
        let len_u32 = u32::try_from(total_len).map_err(|_| VfsError::InvalidArgument)?;

        let mut frame = Vec::with_capacity(total_len);
        FuseInHeader {
            len: len_u32,
            opcode,
            unique,
            nodeid,
            uid,
            gid,
            pid,
            padding: 0,
        }
        .write_to(&mut frame);
        frame.extend_from_slice(body);

        let slot = ReplySlot::new();
        {
            let mut inner = self.inner.lock();
            if inner.aborted {
                return Err(VfsError::NotConnected);
            }
            inner.in_flight.insert(unique, slot.clone());
            inner.pending.push_back(PendingReq { payload: frame });
        }
        self.notify_dev();

        let wait_res = slot
            .waitq
            .wait_interruptible(|| slot.result.lock().is_some() || self.is_aborted());
        if wait_res == WaitResult::Interrupted {
            let mut inner = self.inner.lock();
            if inner.in_flight.remove(&unique).is_some() {
                inner.async_in_flight.insert(unique);
            }
            return Err(VfsError::Interrupted);
        }
        if let Some(res) = slot.result.lock().take() {
            res
        } else {
            Err(VfsError::NotConnected)
        }
    }

    /// Send an asynchronous request (`FUSE_FORGET`, `FUSE_RELEASE`,
    /// `FUSE_RELEASEDIR`, `FUSE_FLUSH`, `FUSE_DESTROY`) without blocking.
    fn send_async(&self, opcode: u32, nodeid: u64, body: &[u8], expects_reply: bool) {
        if self.is_aborted() {
            return;
        }
        let unique = self.alloc_unique();
        let (uid, gid, pid) = current_ids();
        let Some(total_len) = size_of::<FuseInHeader>().checked_add(body.len()) else {
            return;
        };
        let Ok(len_u32) = u32::try_from(total_len) else {
            return;
        };
        let mut frame = Vec::with_capacity(total_len);
        FuseInHeader {
            len: len_u32,
            opcode,
            unique,
            nodeid,
            uid,
            gid,
            pid,
            padding: 0,
        }
        .write_to(&mut frame);
        frame.extend_from_slice(body);

        {
            let mut inner = self.inner.lock();
            if inner.aborted {
                return;
            }
            if !inner.initialized && opcode != FUSE_DESTROY {
                return;
            }
            if expects_reply {
                inner.async_in_flight.insert(unique);
            }
            inner.pending.push_back(PendingReq { payload: frame });
        }
        self.notify_dev();
    }

    fn read_request(&self, nonblock: bool, buf: &mut [u8]) -> Result<usize, VfsError> {
        loop {
            {
                let mut inner = self.inner.lock();
                if inner.aborted {
                    return Err(VfsError::NoDevice);
                }
                if let Some(front) = inner.pending.front() {
                    if buf.len() < front.payload.len() {
                        return Err(VfsError::InvalidArgument);
                    }
                    let req = inner.pending.pop_front().unwrap();
                    let n = req.payload.len();
                    buf[..n].copy_from_slice(&req.payload);
                    return Ok(n);
                }
            }
            if nonblock {
                return Err(VfsError::WouldBlock);
            }
            let wait_res = self.dev_waitq.wait_interruptible(|| {
                let inner = self.inner.lock();
                !inner.pending.is_empty() || inner.aborted
            });
            if wait_res == WaitResult::Interrupted {
                return Err(VfsError::Interrupted);
            }
        }
    }

    fn write_response(&self, buf: &[u8]) -> Result<usize, VfsError> {
        let hdr = FuseOutHeader::parse(buf)?;
        let msg_len = hdr.len as usize;
        if msg_len < size_of::<FuseOutHeader>() || msg_len != buf.len() {
            return Err(VfsError::InvalidArgument);
        }
        if hdr.error > 0 || hdr.error <= -1000 {
            return Err(VfsError::InvalidArgument);
        }
        if hdr.unique == 0 {
            // Asynchronous kernel notification from daemon; accept cleanly.
            return Ok(buf.len());
        }
        let payload = &buf[size_of::<FuseOutHeader>()..msg_len];

        let mut inner = self.inner.lock();
        if inner.aborted {
            return Err(VfsError::NoDevice);
        }

        // Complete FUSE_INIT handshake if this reply matches `init_unique`.
        if inner.init_unique == Some(hdr.unique) {
            inner.init_unique = None;
            if hdr.error != 0 {
                drop(inner);
                self.abort();
                return Ok(buf.len());
            }
            let Ok(init_out) = FuseInitOut::parse(payload) else {
                drop(inner);
                self.abort();
                return Err(VfsError::InvalidArgument);
            };
            if init_out.major != FUSE_KERNEL_VERSION {
                drop(inner);
                self.abort();
                return Err(VfsError::InvalidArgument);
            }
            inner.minor = init_out.minor;
            inner.flags = init_out.flags;
            inner.max_write = if init_out.max_write != 0 {
                init_out.max_write.clamp(4096, 1024 * 1024)
            } else {
                FUSE_DEFAULT_MAX_WRITE
            };
            inner.initialized = true;
            drop(inner);
            self.init_waitq.wake_all();
            return Ok(buf.len());
        }

        if inner.async_in_flight.remove(&hdr.unique) {
            return Ok(buf.len());
        }

        let Some(slot) = inner.in_flight.remove(&hdr.unique) else {
            return Err(VfsError::NotFound);
        };
        drop(inner);

        let res = if hdr.error == 0 {
            Ok(payload.to_vec())
        } else {
            Err(errno_to_vfs_error(hdr.error))
        };
        slot.complete(res);
        Ok(buf.len())
    }
}

// -------------------------------------------------- /dev/fuse device & lookup

/// Internal kernel-only ioctl used to retrieve a `/dev/fuse` session ID even
/// when `/dev/fuse` is wrapped behind `devtmpfs`'s `DeviceNode`.
const FUSE_INTERNAL_QUERY_IOC: u64 = 0x5350_4655_5345_0001;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_DEV_ID: AtomicU64 = AtomicU64::new(0xF500);
static FUSE_SESSIONS: SpinLock<BTreeMap<u64, Weak<FuseConnection>>> =
    SpinLock::new(BTreeMap::new());

#[inline]
fn internal_cookie() -> u64 {
    (&FUSE_SESSIONS as *const _ as usize as u64) ^ 0xA55A_5AA5_1357_9BDF
}

/// Static `/dev/fuse` character device node (major 10, minor 229).
pub struct FuseDevNode;

impl Inode for FuseDevNode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(20, InodeKind::CharDevice, 0o666, 0);
        s.rdev = FUSE_DEV_RDEV;
        Ok(s)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let conn = FuseConnection::new();
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        FUSE_SESSIONS
            .lock()
            .insert(session_id, Arc::downgrade(&conn));
        let nonblock = (flags & abi::O_NONBLOCK) != 0;
        Ok(Some(Arc::new(FuseDevInode {
            conn,
            session_id,
            nonblock: AtomicBool::new(nonblock),
        })))
    }
}

/// Open session for one `/dev/fuse` file description.
pub struct FuseDevInode {
    conn: Arc<FuseConnection>,
    session_id: u64,
    nonblock: AtomicBool,
}

impl FuseDevInode {
    pub fn connection(&self) -> Arc<FuseConnection> {
        self.conn.clone()
    }
}

impl Drop for FuseDevInode {
    fn drop(&mut self) {
        FUSE_SESSIONS.lock().remove(&self.session_id);
        self.conn.abort();
    }
}

impl Inode for FuseDevInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(20, InodeKind::CharDevice, 0o666, 0);
        s.rdev = FUSE_DEV_RDEV;
        Ok(s)
    }

    // A writev is one protocol frame, even when the payload spans many pages.
    fn write_iter(
        &self,
        _: u64,
        from: &crate::user::uaccess::IoBuffer<'_>,
        len: usize,
    ) -> Option<Result<usize, VfsError>> {
        if len < size_of::<FuseOutHeader>() || len > FUSE_MAX_READ_CHUNK + 4096 {
            return Some(Err(VfsError::InvalidArgument));
        }
        let mut frame = vec![0u8; len];
        // SAFETY: frame owns len writable bytes and does not alias userspace.
        if unsafe { from.copy_from(0, frame.as_mut_ptr(), len) } != len {
            return Some(Err(VfsError::Fault));
        }
        Some(self.conn.write_response(&frame))
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.nonblock.store(nonblock, Ordering::Release);
        Ok(())
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        self.conn
            .read_request(self.nonblock.load(Ordering::Acquire), buf)
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        self.conn.write_response(buf)
    }

    fn poll(&self) -> u32 {
        let inner = self.conn.inner.lock();
        if inner.aborted {
            return 0x08 | 0x10; // POLLERR | POLLHUP
        }
        let mut events = 0x04; // POLLOUT
        if !inner.pending.is_empty() {
            events |= 0x01 | 0x40; // POLLIN | POLLRDNORM
        }
        events
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(Arc::as_ptr(&self.conn));
    }

    fn poll_read_generation(&self) -> u64 {
        self.conn.read_gen.load(Ordering::Acquire)
    }

    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        if cmd == FUSE_INTERNAL_QUERY_IOC && arg == internal_cookie() {
            return Ok(self.session_id);
        }
        Err(VfsError::NotATty)
    }
}

/// Return the `/dev/fuse` character device inode (major 10, minor 229).
pub fn dev_inode() -> Arc<dyn Inode> {
    Arc::new(FuseDevNode)
}

fn extract_connection_from_inode(inode: &Arc<dyn Inode>) -> Result<Arc<FuseConnection>, VfsError> {
    let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
    if let Ok(dev) = any.downcast::<FuseDevInode>() {
        return Ok(dev.connection());
    }
    // Fallback for `devtmpfs` (`DeviceNode` wrapper around `FuseDevInode`):
    // verify char device 10:229 and query the session ID via forwarded ioctl.
    let meta = inode.metadata()?;
    if meta.kind != InodeKind::CharDevice || meta.rdev != FUSE_DEV_RDEV {
        return Err(VfsError::InvalidArgument);
    }
    let session_id = inode
        .ioctl(FUSE_INTERNAL_QUERY_IOC, internal_cookie())
        .map_err(|_| VfsError::InvalidArgument)?;
    FUSE_SESSIONS
        .lock()
        .get(&session_id)
        .and_then(Weak::upgrade)
        .ok_or(VfsError::BadFileDescriptor)
}

// ------------------------------------------------------ FuseFs & FuseInode

pub struct FuseFs {
    conn: Arc<FuseConnection>,
    dev_id: u64,
    root_mode: u32,
    user_id: u32,
    group_id: u32,
}

impl Drop for FuseFs {
    fn drop(&mut self) {
        self.conn.send_async(FUSE_DESTROY, 0, &[], true);
    }
}

impl FuseFs {
    pub fn mount_connection(
        conn: Arc<FuseConnection>,
        root_mode: u32,
        user_id: u32,
        group_id: u32,
    ) -> Result<Arc<Self>, VfsError> {
        if conn.mounted.swap(true, Ordering::AcqRel) {
            return Err(VfsError::Busy);
        }
        if let Err(err) = conn.enqueue_init() {
            conn.mounted.store(false, Ordering::Release);
            return Err(err);
        }
        let dev_id = NEXT_DEV_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(Self {
            conn,
            dev_id,
            root_mode,
            user_id,
            group_id,
        }))
    }
}

/// Parse Linux `mount -t fuse -o fd=<N>,rootmode=...,user_id=...,group_id=...`
/// mount data and bind the specified `/dev/fuse` descriptor to a new `FuseFs`.
pub fn mount_from_options(data: &str) -> Result<Arc<FuseFs>, VfsError> {
    let mut fd_opt: Option<usize> = None;
    let mut root_mode: u32 = abi::S_IFDIR | 0o755;
    let mut user_id: u32 = 0;
    let mut group_id: u32 = 0;

    for token in data.split(',').filter(|s| !s.is_empty()) {
        if let Some(val) = token.strip_prefix("fd=") {
            fd_opt = Some(
                val.parse::<usize>()
                    .map_err(|_| VfsError::InvalidArgument)?,
            );
        } else if let Some(val) = token.strip_prefix("rootmode=") {
            root_mode = u32::from_str_radix(val, 8).map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(val) = token.strip_prefix("user_id=") {
            user_id = val.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(val) = token.strip_prefix("group_id=") {
            group_id = val.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        }
    }

    let fd = fd_opt.ok_or(VfsError::InvalidArgument)?;
    let entry = super::current_fd_table()
        .read()
        .get(fd)
        .ok_or(VfsError::BadFileDescriptor)?;
    let conn = extract_connection_from_inode(&entry.file.inode)?;
    FuseFs::mount_connection(conn, root_mode, user_id, group_id)
}

impl FileSystem for FuseFs {
    fn fs_type(&self) -> &'static str {
        "fuse"
    }

    fn cache_mode(&self) -> CacheMode {
        CacheMode::Revalidate
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        Arc::new(FuseInode {
            inner: Arc::new(FuseNodeInner {
                conn: self.conn.clone(),
                nodeid: FUSE_ROOT_ID,
                kind: kind_from_mode(self.root_mode),
                dev_id: self.dev_id,
                default_uid: self.user_id,
                default_gid: self.group_id,
                forget_on_drop: false,
            }),
        })
    }

    fn statfs(&self) -> Result<StatFs, VfsError> {
        let reply = self.conn.call(FUSE_STATFS, FUSE_ROOT_ID, &[])?;
        let out = FuseStatfsOut::parse(&reply)?;
        let bsize = if out.st.bsize != 0 {
            u64::from(out.st.bsize)
        } else if out.st.frsize != 0 {
            u64::from(out.st.frsize)
        } else {
            4096
        };
        let namelen = if out.st.namelen != 0 {
            u64::from(out.st.namelen)
        } else {
            255
        };
        Ok(StatFs {
            magic: FUSE_SUPER_MAGIC,
            block_size: bsize,
            total_blocks: out.st.blocks,
            free_blocks: out.st.bfree,
            total_files: out.st.files,
            free_files: out.st.ffree,
            max_name_len: namelen,
        })
    }
}

/// Shared node identity owned by a `FuseInode` and any `FuseOpenHandle`s
/// opened from it so `FUSE_FORGET` is only sent after every handle closes.
struct FuseNodeInner {
    conn: Arc<FuseConnection>,
    nodeid: u64,
    kind: InodeKind,
    dev_id: u64,
    default_uid: u32,
    default_gid: u32,
    forget_on_drop: bool,
}

impl Drop for FuseNodeInner {
    fn drop(&mut self) {
        if self.forget_on_drop && self.nodeid != FUSE_ROOT_ID {
            let mut body = Vec::with_capacity(size_of::<FuseForgetIn>());
            FuseForgetIn { nlookup: 1 }.write_to(&mut body);
            self.conn.send_async(FUSE_FORGET, self.nodeid, &body, false);
        }
    }
}

/// FUSE filesystem node backed by a `nodeid` on `FuseConnection`.
pub struct FuseInode {
    inner: Arc<FuseNodeInner>,
}

/// Open file or directory session carrying a daemon-assigned file handle (`fh`).
pub struct FuseOpenHandle {
    inner: Arc<FuseNodeInner>,
    fh: u64,
    open_flags: u32,
    is_dir: bool,
}

impl Drop for FuseOpenHandle {
    fn drop(&mut self) {
        if !self.is_dir {
            let mut flush = Vec::with_capacity(size_of::<FuseFlushIn>());
            FuseFlushIn {
                fh: self.fh,
                unused: 0,
                padding: 0,
                lock_owner: 0,
            }
            .write_to(&mut flush);
            self.inner
                .conn
                .send_async(FUSE_FLUSH, self.inner.nodeid, &flush, true);
        }
        let mut rel = Vec::with_capacity(size_of::<FuseReleaseIn>());
        FuseReleaseIn {
            fh: self.fh,
            flags: self.open_flags,
            release_flags: 0,
            lock_owner: 0,
        }
        .write_to(&mut rel);
        let opcode = if self.is_dir {
            FUSE_RELEASEDIR
        } else {
            FUSE_RELEASE
        };
        self.inner
            .conn
            .send_async(opcode, self.inner.nodeid, &rel, true);
    }
}

fn extract_fuse_node(inode: &Arc<dyn Inode>) -> Option<(Arc<FuseConnection>, u64)> {
    let any: Arc<dyn core::any::Any + Send + Sync> = inode.clone();
    match any.downcast::<FuseInode>() {
        Ok(node) => Some((node.inner.conn.clone(), node.inner.nodeid)),
        Err(any) => any
            .downcast::<FuseOpenHandle>()
            .ok()
            .map(|h| (h.inner.conn.clone(), h.inner.nodeid)),
    }
}

impl FuseNodeInner {
    fn make_child(&self, entry: &FuseEntryOut) -> Result<Arc<FuseInode>, VfsError> {
        if entry.nodeid == 0 {
            return Err(VfsError::NotFound);
        }
        Ok(Arc::new(FuseInode {
            inner: Arc::new(FuseNodeInner {
                conn: self.conn.clone(),
                nodeid: entry.nodeid,
                kind: kind_from_mode(entry.attr.mode),
                dev_id: self.dev_id,
                default_uid: self.default_uid,
                default_gid: self.default_gid,
                forget_on_drop: entry.nodeid != FUSE_ROOT_ID,
            }),
        }))
    }

    fn getattr_with_fh(&self, fh: Option<u64>) -> Result<Stat, VfsError> {
        let mut body = Vec::with_capacity(size_of::<FuseGetattrIn>());
        FuseGetattrIn {
            getattr_flags: if fh.is_some() { FUSE_GETATTR_FH } else { 0 },
            dummy: 0,
            fh: fh.unwrap_or(0),
        }
        .write_to(&mut body);
        let reply = self.conn.call(FUSE_GETATTR, self.nodeid, &body)?;
        let out = FuseAttrOut::parse(&reply)?;
        let mut stat = out.attr.to_stat(self.dev_id);
        if self.nodeid == FUSE_ROOT_ID && out.attr.mode == 0 {
            stat.uid = self.default_uid;
            stat.gid = self.default_gid;
        }
        Ok(stat)
    }

    fn setattr(&self, req: FuseSetattrIn) -> Result<(), VfsError> {
        let mut body = Vec::with_capacity(size_of::<FuseSetattrIn>());
        req.write_to(&mut body);
        let reply = self.conn.call(FUSE_SETATTR, self.nodeid, &body)?;
        let _ = FuseAttrOut::parse(&reply)?;
        Ok(())
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.setattr(FuseSetattrIn {
            valid: FATTR_MODE,
            mode: mode & 0o7777,
            ..Default::default()
        })
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut valid = 0u32;
        if uid != u32::MAX {
            valid |= FATTR_UID;
        }
        if gid != u32::MAX {
            valid |= FATTR_GID;
        }
        if valid == 0 {
            return Ok(());
        }
        self.setattr(FuseSetattrIn {
            valid,
            uid,
            gid,
            ..Default::default()
        })
    }

    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        let mut req = FuseSetattrIn::default();
        if let Some((sec, nsec)) = atime {
            req.valid |= FATTR_ATIME;
            req.atime = sec as u64;
            req.atimensec = nsec as u32;
        }
        if let Some((sec, nsec)) = mtime {
            req.valid |= FATTR_MTIME;
            req.mtime = sec as u64;
            req.mtimensec = nsec as u32;
        }
        if req.valid == 0 {
            return Ok(());
        }
        self.setattr(req)
    }

    fn open_handle(&self, flags: u32, is_dir: bool) -> Result<u64, VfsError> {
        let mut body = Vec::with_capacity(size_of::<FuseOpenIn>());
        FuseOpenIn {
            flags,
            open_flags: 0,
        }
        .write_to(&mut body);
        let opcode = if is_dir { FUSE_OPENDIR } else { FUSE_OPEN };
        let reply = self.conn.call(opcode, self.nodeid, &body)?;
        let out = FuseOpenOut::parse(&reply)?;
        Ok(out.fh)
    }

    fn release_handle(&self, fh: u64, flags: u32, is_dir: bool) {
        let mut rel = Vec::with_capacity(size_of::<FuseReleaseIn>());
        FuseReleaseIn {
            fh,
            flags,
            release_flags: 0,
            lock_owner: 0,
        }
        .write_to(&mut rel);
        let opcode = if is_dir {
            FUSE_RELEASEDIR
        } else {
            FUSE_RELEASE
        };
        self.conn.send_async(opcode, self.nodeid, &rel, true);
    }

    fn read_with_fh(
        &self,
        fh: u64,
        flags: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, VfsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(FUSE_MAX_READ_CHUNK);
            let mut body = Vec::with_capacity(size_of::<FuseReadIn>());
            FuseReadIn {
                fh,
                offset: offset.saturating_add(done as u64),
                size: chunk as u32,
                read_flags: 0,
                lock_owner: 0,
                flags,
                padding: 0,
            }
            .write_to(&mut body);
            let reply = self.conn.call(FUSE_READ, self.nodeid, &body)?;
            let got = reply.len().min(chunk);
            buf[done..done + got].copy_from_slice(&reply[..got]);
            done += got;
            if got < chunk {
                break;
            }
        }
        Ok(done)
    }

    fn write_with_fh(
        &self,
        fh: u64,
        flags: u32,
        offset: u64,
        buf: &[u8],
    ) -> Result<usize, VfsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_chunk = self.conn.max_write().max(4096);
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(max_chunk);
            let mut body = Vec::with_capacity(size_of::<FuseWriteIn>() + chunk);
            FuseWriteIn {
                fh,
                offset: offset.saturating_add(done as u64),
                size: chunk as u32,
                write_flags: 0,
                lock_owner: 0,
                flags,
                padding: 0,
            }
            .write_to(&mut body);
            body.extend_from_slice(&buf[done..done + chunk]);
            let reply = self.conn.call(FUSE_WRITE, self.nodeid, &body)?;
            let out = FuseWriteOut::parse(&reply)?;
            let written = (out.size as usize).min(chunk);
            done += written;
            if written < chunk {
                break;
            }
        }
        Ok(done)
    }

    fn readdir_with_fh(&self, fh: u64) -> Result<Vec<DirEntry>, VfsError> {
        let mut entries = Vec::new();
        let mut offset = 0u64;
        for _ in 0..4096 {
            let mut body = Vec::with_capacity(size_of::<FuseReadIn>());
            FuseReadIn {
                fh,
                offset,
                size: 4096,
                read_flags: 0,
                lock_owner: 0,
                flags: 0,
                padding: 0,
            }
            .write_to(&mut body);
            let reply = self.conn.call(FUSE_READDIR, self.nodeid, &body)?;
            if reply.is_empty() {
                break;
            }
            let mut pos = 0usize;
            let mut progressed = false;
            while pos + size_of::<FuseDirent>() <= reply.len() {
                let dirent = FuseDirent::parse(&reply[pos..])?;
                let namelen = dirent.namelen as usize;
                let name_start = pos + size_of::<FuseDirent>();
                let name_end = name_start.checked_add(namelen).ok_or(VfsError::IoError)?;
                if name_end > reply.len() {
                    return Err(VfsError::IoError);
                }
                if let Ok(name) = core::str::from_utf8(&reply[name_start..name_end]) {
                    entries.push(DirEntry {
                        ino: dirent.ino,
                        name: String::from(name),
                        kind: kind_from_dtype(dirent.typ),
                    });
                }
                offset = dirent.off;
                progressed = true;
                let rec_len = (size_of::<FuseDirent>() + namelen + 7) & !7;
                pos += rec_len;
            }
            if !progressed {
                break;
            }
        }
        Ok(entries)
    }

    fn fsync_with_fh(&self, fh: u64, is_dir: bool) -> Result<(), VfsError> {
        let mut body = Vec::with_capacity(size_of::<FuseFsyncIn>());
        FuseFsyncIn {
            fh,
            fsync_flags: 0,
            padding: 0,
        }
        .write_to(&mut body);
        let opcode = if is_dir { FUSE_FSYNCDIR } else { FUSE_FSYNC };
        match self.conn.call(opcode, self.nodeid, &body) {
            Ok(_) | Err(VfsError::NotSupported) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn check_name(name: &str) -> Result<(), VfsError> {
        if name.is_empty() || name.contains('/') || name.as_bytes().contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(VfsError::NameTooLong);
        }
        Ok(())
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        let mut body = Vec::with_capacity(name.len() + 1);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        let reply = self.conn.call(FUSE_LOOKUP, self.nodeid, &body)?;
        let entry = FuseEntryOut::parse(&reply)?;
        Ok(self.make_child(&entry)?)
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        if kind == InodeKind::Directory {
            return self.mkdir(name, mode);
        }
        if kind == InodeKind::Regular {
            let mut body = Vec::with_capacity(size_of::<FuseCreateIn>() + name.len() + 1);
            FuseCreateIn {
                flags: abi::O_CREAT | abi::O_RDWR,
                mode: abi::S_IFREG | (mode & 0o7777),
                umask: super::current_umask(),
                open_flags: 0,
            }
            .write_to(&mut body);
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            match self.conn.call(FUSE_CREATE, self.nodeid, &body) {
                Ok(reply) => {
                    let entry = FuseEntryOut::parse(&reply)?;
                    let child = self.make_child(&entry)?;
                    if reply.len() >= size_of::<FuseEntryOut>() + size_of::<FuseOpenOut>() {
                        let open_out = FuseOpenOut::parse(&reply[size_of::<FuseEntryOut>()..])?;
                        child
                            .inner
                            .release_handle(open_out.fh, abi::O_CREAT | abi::O_RDWR, false);
                    }
                    return Ok(child);
                }
                Err(VfsError::NotSupported) => {
                    // Fall through to FUSE_MKNOD below.
                }
                Err(err) => return Err(err),
            }
        }
        self.mknod_device(name, kind, mode, 0)
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        let mut body = Vec::with_capacity(size_of::<FuseMkdirIn>() + name.len() + 1);
        FuseMkdirIn {
            mode: mode & 0o7777,
            umask: super::current_umask(),
        }
        .write_to(&mut body);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        let reply = self.conn.call(FUSE_MKDIR, self.nodeid, &body)?;
        let entry = FuseEntryOut::parse(&reply)?;
        Ok(self.make_child(&entry)?)
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        let mut body = Vec::with_capacity(size_of::<FuseMknodIn>() + name.len() + 1);
        FuseMknodIn {
            mode: mode_bits_for_kind(kind) | (mode & 0o7777),
            rdev: rdev as u32,
            umask: super::current_umask(),
            padding: 0,
        }
        .write_to(&mut body);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        let reply = self.conn.call(FUSE_MKNOD, self.nodeid, &body)?;
        let entry = FuseEntryOut::parse(&reply)?;
        Ok(self.make_child(&entry)?)
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        let mut body = Vec::with_capacity(name.len() + 1);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.conn.call(FUSE_UNLINK, self.nodeid, &body)?;
        Ok(())
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        let mut body = Vec::with_capacity(name.len() + 1);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.conn.call(FUSE_RMDIR, self.nodeid, &body)?;
        Ok(())
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        if target.is_empty() || target.as_bytes().contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        let mut body = Vec::with_capacity(name.len() + target.len() + 2);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(target.as_bytes());
        body.push(0);
        let reply = self.conn.call(FUSE_SYMLINK, self.nodeid, &body)?;
        let entry = FuseEntryOut::parse(&reply)?;
        Ok(self.make_child(&entry)?)
    }

    fn readlink(&self) -> Result<String, VfsError> {
        if self.kind != InodeKind::Symlink {
            return Err(VfsError::InvalidArgument);
        }
        let mut reply = self.conn.call(FUSE_READLINK, self.nodeid, &[])?;
        while reply.last() == Some(&0) {
            reply.pop();
        }
        String::from_utf8(reply).map_err(|_| VfsError::IoError)
    }

    fn link(&self, name: &str, target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(name)?;
        let (target_conn, oldnodeid) = extract_fuse_node(target).ok_or(VfsError::CrossDevice)?;
        if !Arc::ptr_eq(&target_conn, &self.conn) {
            return Err(VfsError::CrossDevice);
        }
        let mut body = Vec::with_capacity(size_of::<FuseLinkIn>() + name.len() + 1);
        FuseLinkIn { oldnodeid }.write_to(&mut body);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        let reply = self.conn.call(FUSE_LINK, self.nodeid, &body)?;
        let entry = FuseEntryOut::parse(&reply)?;
        if entry.nodeid != 0 && entry.nodeid != FUSE_ROOT_ID {
            let mut forget = Vec::with_capacity(size_of::<FuseForgetIn>());
            FuseForgetIn { nlookup: 1 }.write_to(&mut forget);
            self.conn
                .send_async(FUSE_FORGET, entry.nodeid, &forget, false);
        }
        Ok(())
    }

    fn rename(
        &self,
        old_name: &str,
        new_parent: &Arc<dyn Inode>,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        if self.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        Self::check_name(old_name)?;
        Self::check_name(new_name)?;
        let (dest_conn, newdir) = extract_fuse_node(new_parent).ok_or(VfsError::CrossDevice)?;
        if !Arc::ptr_eq(&dest_conn, &self.conn) {
            return Err(VfsError::CrossDevice);
        }
        if no_replace {
            let mut body = Vec::with_capacity(
                size_of::<FuseRename2In>() + old_name.len() + new_name.len() + 2,
            );
            FuseRename2In {
                newdir,
                flags: RENAME_NOREPLACE,
                padding: 0,
            }
            .write_to(&mut body);
            body.extend_from_slice(old_name.as_bytes());
            body.push(0);
            body.extend_from_slice(new_name.as_bytes());
            body.push(0);
            match self.conn.call(FUSE_RENAME2, self.nodeid, &body) {
                Ok(_) => return Ok(()),
                Err(VfsError::NotSupported) => {}
                Err(err) => return Err(err),
            }
        }
        let mut body =
            Vec::with_capacity(size_of::<FuseRenameIn>() + old_name.len() + new_name.len() + 2);
        FuseRenameIn { newdir }.write_to(&mut body);
        body.extend_from_slice(old_name.as_bytes());
        body.push(0);
        body.extend_from_slice(new_name.as_bytes());
        body.push(0);
        self.conn.call(FUSE_RENAME, self.nodeid, &body)?;
        Ok(())
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(VfsError::Range);
        }
        // FUSE_POSIX_ACL is not advertised in INIT. Do not interpret a
        // daemon's private xattr reply as an ACL for VFS inheritance.
        if matches!(name, super::acl::ACCESS | super::acl::DEFAULT) {
            return Err(VfsError::NotSupported);
        }
        let mut query = Vec::with_capacity(size_of::<FuseGetxattrIn>() + name.len() + 1);
        FuseGetxattrIn {
            size: 0,
            padding: 0,
        }
        .write_to(&mut query);
        query.extend_from_slice(name.as_bytes());
        query.push(0);
        let size_reply = self.conn.call(FUSE_GETXATTR, self.nodeid, &query)?;
        let out = FuseGetxattrOut::parse(&size_reply)?;
        if out.size == 0 {
            return Ok(Vec::new());
        }
        let want = (out.size as usize).min(FUSE_MAX_XATTR_SIZE);
        let mut req = Vec::with_capacity(size_of::<FuseGetxattrIn>() + name.len() + 1);
        FuseGetxattrIn {
            size: want as u32,
            padding: 0,
        }
        .write_to(&mut req);
        req.extend_from_slice(name.as_bytes());
        req.push(0);
        self.conn.call(FUSE_GETXATTR, self.nodeid, &req)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(VfsError::Range);
        }
        if value.len() > FUSE_MAX_XATTR_SIZE {
            return Err(VfsError::NoSpace);
        }
        let mut body =
            Vec::with_capacity(size_of::<FuseSetxattrIn>() + name.len() + 1 + value.len());
        FuseSetxattrIn {
            size: value.len() as u32,
            flags,
        }
        .write_to(&mut body);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value);
        self.conn.call(FUSE_SETXATTR, self.nodeid, &body)?;
        Ok(())
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        let mut query = Vec::with_capacity(size_of::<FuseGetxattrIn>());
        FuseGetxattrIn {
            size: 0,
            padding: 0,
        }
        .write_to(&mut query);
        let size_reply = self.conn.call(FUSE_LISTXATTR, self.nodeid, &query)?;
        let out = FuseGetxattrOut::parse(&size_reply)?;
        if out.size == 0 {
            return Ok(Vec::new());
        }
        let want = (out.size as usize).min(FUSE_MAX_XATTR_SIZE);
        let mut req = Vec::with_capacity(size_of::<FuseGetxattrIn>());
        FuseGetxattrIn {
            size: want as u32,
            padding: 0,
        }
        .write_to(&mut req);
        let payload = self.conn.call(FUSE_LISTXATTR, self.nodeid, &req)?;
        let mut names = Vec::new();
        for slice in payload.split(|&b| b == 0) {
            if !slice.is_empty()
                && let Ok(s) = core::str::from_utf8(slice)
            {
                names.push(String::from(s));
            }
        }
        Ok(names)
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(VfsError::Range);
        }
        let mut body = Vec::with_capacity(name.len() + 1);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.conn.call(FUSE_REMOVEXATTR, self.nodeid, &body)?;
        Ok(())
    }
}

impl Inode for FuseInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        self.inner.getattr_with_fh(None)
    }

    fn open(&self, flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        let is_dir = self.inner.kind == InodeKind::Directory;
        let fh = match self.inner.open_handle(flags, is_dir) {
            Ok(fh) => fh,
            Err(VfsError::NotSupported) => 0,
            Err(err) => return Err(err),
        };
        Ok(Some(Arc::new(FuseOpenHandle {
            inner: self.inner.clone(),
            fh,
            open_flags: flags,
            is_dir,
        })))
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.inner.chmod(mode)
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.inner.chown(uid, gid)
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        self.inner.setattr(FuseSetattrIn {
            valid: FATTR_SIZE,
            size,
            ..Default::default()
        })
    }

    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        self.inner.set_times(atime, mtime)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if self.inner.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        let fh = match self.inner.open_handle(abi::O_RDONLY, false) {
            Ok(fh) => Some(fh),
            Err(VfsError::NotSupported) => None,
            Err(err) => return Err(err),
        };
        let res = self
            .inner
            .read_with_fh(fh.unwrap_or(0), abi::O_RDONLY, offset, buf);
        if let Some(fh) = fh {
            self.inner.release_handle(fh, abi::O_RDONLY, false);
        }
        res
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if self.inner.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        let fh = match self.inner.open_handle(abi::O_WRONLY, false) {
            Ok(fh) => Some(fh),
            Err(VfsError::NotSupported) => None,
            Err(err) => return Err(err),
        };
        let res = self
            .inner
            .write_with_fh(fh.unwrap_or(0), abi::O_WRONLY, offset, buf);
        if let Some(fh) = fh {
            self.inner.release_handle(fh, abi::O_WRONLY, false);
        }
        res
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.lookup(name)
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.create(name, kind, mode)
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.mkdir(name, mode)
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.mknod_device(name, kind, mode, rdev)
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        self.inner.unlink(name)
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        self.inner.rmdir(name)
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.symlink(name, target)
    }

    fn readlink(&self) -> Result<String, VfsError> {
        self.inner.readlink()
    }

    fn link(&self, name: &str, target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        self.inner.link(name, target)
    }

    fn rename(
        &self,
        old_name: &str,
        new_parent: &Arc<dyn Inode>,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        self.inner
            .rename(old_name, new_parent, new_name, no_replace)
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        if self.inner.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        let fh = match self.inner.open_handle(abi::O_RDONLY, true) {
            Ok(fh) => Some(fh),
            Err(VfsError::NotSupported) => None,
            Err(err) => return Err(err),
        };
        let res = self.inner.readdir_with_fh(fh.unwrap_or(0));
        if let Some(fh) = fh {
            self.inner.release_handle(fh, abi::O_RDONLY, true);
        }
        res
    }

    fn sync(&self) -> Result<(), VfsError> {
        self.inner
            .fsync_with_fh(0, self.inner.kind == InodeKind::Directory)
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        self.inner.getxattr(name)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        self.inner.setxattr(name, value, flags)
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        self.inner.listxattr()
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        self.inner.removexattr(name)
    }
}

impl Inode for FuseOpenHandle {
    fn metadata(&self) -> Result<Stat, VfsError> {
        self.inner.getattr_with_fh(Some(self.fh))
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.inner.chmod(mode)
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.inner.chown(uid, gid)
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        self.inner.setattr(FuseSetattrIn {
            valid: FATTR_SIZE | FATTR_FH,
            fh: self.fh,
            size,
            ..Default::default()
        })
    }

    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        self.inner.set_times(atime, mtime)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if self.is_dir {
            return Err(VfsError::IsADirectory);
        }
        self.inner
            .read_with_fh(self.fh, self.open_flags, offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if self.is_dir {
            return Err(VfsError::IsADirectory);
        }
        self.inner
            .write_with_fh(self.fh, self.open_flags, offset, buf)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.lookup(name)
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.create(name, kind, mode)
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.mkdir(name, mode)
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        self.inner.unlink(name)
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        self.inner.rmdir(name)
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.symlink(name, target)
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.inner.mknod_device(name, kind, mode, rdev)
    }

    fn link(&self, name: &str, target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        self.inner.link(name, target)
    }

    fn rename(
        &self,
        old_name: &str,
        new_parent: &Arc<dyn Inode>,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        self.inner
            .rename(old_name, new_parent, new_name, no_replace)
    }

    fn readlink(&self) -> Result<String, VfsError> {
        self.inner.readlink()
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        if !self.is_dir {
            return Err(VfsError::NotADirectory);
        }
        self.inner.readdir_with_fh(self.fh)
    }

    fn sync(&self) -> Result<(), VfsError> {
        self.inner.fsync_with_fh(self.fh, self.is_dir)
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        self.inner.getxattr(name)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        self.inner.setxattr(name, value, flags)
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        self.inner.listxattr()
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        self.inner.removexattr(name)
    }
}

// ----------------------------------------------------------------- self-test

/// Spawn a kernel daemon speaking raw Linux FUSE v7.31 wire frames over
/// `/dev/fuse`, mount `FuseFs` via `mount_from_options`, exercise end-to-end
/// VFS operations, and verify clean shutdown.
pub fn self_test() {
    use super::{FdEntry, OpenFile};
    use crate::sched::Completion;

    let dev = dev_inode();
    let session = dev
        .open(abi::O_RDWR)
        .expect("/dev/fuse open failed")
        .expect("/dev/fuse must return a session inode");

    // Mount through `mount_from_options("fd=N,...")` using the current task's
    // fd table, matching real userspace `mount -t fuse`.
    let fd = super::fd::install(
        3,
        FdEntry {
            file: Arc::new(OpenFile::new(
                session.clone(),
                String::from("/dev/fuse"),
                abi::O_RDWR,
            )),
            cloexec: false,
        },
    )
    .expect("alloc fd for /dev/fuse");
    let opts = alloc::format!("fd={},rootmode=40755,user_id=0,group_id=0", fd);
    let fs = mount_from_options(&opts).expect("fuse mount_from_options failed");
    let _ = super::fd::close(fd);

    let done = Arc::new(Completion::new());
    let daemon_done = done.clone();

    // Real in-memory FUSE v7 daemon communicating exclusively through
    // `session.read_at(0, ...)` and `session.write_at(0, ...)`.
    crate::sched::spawn(
        move || {
            struct MemNode {
                ino: u64,
                mode: u32,
                data: Vec<u8>,
                children: BTreeMap<String, u64>,
                xattrs: BTreeMap<String, Vec<u8>>,
            }

            let mut nodes: BTreeMap<u64, MemNode> = BTreeMap::new();
            nodes.insert(
                FUSE_ROOT_ID,
                MemNode {
                    ino: FUSE_ROOT_ID,
                    mode: abi::S_IFDIR | 0o755,
                    data: Vec::new(),
                    children: BTreeMap::new(),
                    xattrs: BTreeMap::new(),
                },
            );
            let mut next_ino = 2u64;
            let mut next_fh = 1u64;
            let mut req_buf = vec![0u8; 64 * 1024];

            let send_reply = |dev: &Arc<dyn Inode>, unique: u64, error: i32, payload: &[u8]| {
                let mut out = Vec::with_capacity(size_of::<FuseOutHeader>() + payload.len());
                FuseOutHeader {
                    len: (size_of::<FuseOutHeader>() + payload.len()) as u32,
                    error,
                    unique,
                }
                .write_to(&mut out);
                out.extend_from_slice(payload);
                let _ = dev.write_at(0, &out);
            };

            let make_attr = |node: &MemNode| FuseAttr {
                ino: node.ino,
                size: node.data.len() as u64,
                blocks: (node.data.len() as u64).div_ceil(512),
                mode: node.mode,
                nlink: if (node.mode & abi::S_IFMT) == abi::S_IFDIR {
                    2
                } else {
                    1
                },
                blksize: 4096,
                ..Default::default()
            };

            loop {
                let n = match session.read_at(0, &mut req_buf) {
                    Ok(n) if n >= size_of::<FuseInHeader>() => n,
                    _ => break,
                };
                let hdr = match FuseInHeader::parse(&req_buf[..n]) {
                    Ok(h) => h,
                    Err(_) => break,
                };
                let body = &req_buf[size_of::<FuseInHeader>()..n];

                match hdr.opcode {
                    FUSE_INIT => {
                        let _ = FuseInitIn::parse(body);
                        let mut payload = Vec::with_capacity(size_of::<FuseInitOut>());
                        FuseInitOut {
                            major: FUSE_KERNEL_VERSION,
                            minor: FUSE_KERNEL_MINOR_VERSION,
                            max_readahead: 64 * 1024,
                            flags: FUSE_ASYNC_READ | FUSE_BIG_WRITES,
                            max_write: 64 * 1024,
                            ..Default::default()
                        }
                        .write_to(&mut payload);
                        send_reply(&session, hdr.unique, 0, &payload);
                    }
                    FUSE_STATFS => {
                        let mut payload = Vec::with_capacity(size_of::<FuseStatfsOut>());
                        FuseStatfsOut {
                            st: FuseKstatfs {
                                blocks: 1024,
                                bfree: 512,
                                bavail: 512,
                                files: 256,
                                ffree: 200,
                                bsize: 4096,
                                namelen: 255,
                                frsize: 4096,
                                padding: 0,
                                spare: [0; 6],
                            },
                        }
                        .write_to(&mut payload);
                        send_reply(&session, hdr.unique, 0, &payload);
                    }
                    FUSE_GETATTR => {
                        if let Some(node) = nodes.get(&hdr.nodeid) {
                            let mut payload = Vec::with_capacity(size_of::<FuseAttrOut>());
                            FuseAttrOut {
                                attr_valid: 1,
                                attr_valid_nsec: 0,
                                dummy: 0,
                                attr: make_attr(node),
                            }
                            .write_to(&mut payload);
                            send_reply(&session, hdr.unique, 0, &payload);
                        } else {
                            send_reply(&session, hdr.unique, -(abi::ENOENT as i32), &[]);
                        }
                    }
                    FUSE_LOOKUP => {
                        let name_bytes = body.split(|&b| b == 0).next().unwrap_or(&[]);
                        let name = core::str::from_utf8(name_bytes).unwrap_or("");
                        let child_id = nodes
                            .get(&hdr.nodeid)
                            .and_then(|dir| dir.children.get(name).copied());
                        if let Some(cid) = child_id
                            && let Some(child) = nodes.get(&cid)
                        {
                            let mut payload = Vec::with_capacity(size_of::<FuseEntryOut>());
                            FuseEntryOut {
                                nodeid: cid,
                                generation: 1,
                                entry_valid: 1,
                                attr_valid: 1,
                                entry_valid_nsec: 0,
                                attr_valid_nsec: 0,
                                attr: make_attr(child),
                            }
                            .write_to(&mut payload);
                            send_reply(&session, hdr.unique, 0, &payload);
                        } else {
                            send_reply(&session, hdr.unique, -(abi::ENOENT as i32), &[]);
                        }
                    }
                    FUSE_CREATE => {
                        if body.len() < size_of::<FuseCreateIn>() {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                            continue;
                        }
                        let mode = read_u32(body, 4);
                        let name_bytes = body[size_of::<FuseCreateIn>()..]
                            .split(|&b| b == 0)
                            .next()
                            .unwrap_or(&[]);
                        let name = String::from(core::str::from_utf8(name_bytes).unwrap_or(""));
                        let ino = next_ino;
                        next_ino += 1;
                        let fh = next_fh;
                        next_fh += 1;
                        let child = MemNode {
                            ino,
                            mode: abi::S_IFREG | (mode & 0o7777),
                            data: Vec::new(),
                            children: BTreeMap::new(),
                            xattrs: BTreeMap::new(),
                        };
                        let attr = make_attr(&child);
                        nodes.insert(ino, child);
                        if let Some(dir) = nodes.get_mut(&hdr.nodeid) {
                            dir.children.insert(name, ino);
                        }
                        let mut payload = Vec::with_capacity(
                            size_of::<FuseEntryOut>() + size_of::<FuseOpenOut>(),
                        );
                        FuseEntryOut {
                            nodeid: ino,
                            generation: 1,
                            entry_valid: 1,
                            attr_valid: 1,
                            entry_valid_nsec: 0,
                            attr_valid_nsec: 0,
                            attr,
                        }
                        .write_to(&mut payload);
                        FuseOpenOut {
                            fh,
                            open_flags: 0,
                            padding: 0,
                        }
                        .write_to(&mut payload);
                        send_reply(&session, hdr.unique, 0, &payload);
                    }
                    FUSE_OPEN | FUSE_OPENDIR => {
                        let fh = next_fh;
                        next_fh += 1;
                        let mut payload = Vec::with_capacity(size_of::<FuseOpenOut>());
                        FuseOpenOut {
                            fh,
                            open_flags: 0,
                            padding: 0,
                        }
                        .write_to(&mut payload);
                        send_reply(&session, hdr.unique, 0, &payload);
                    }
                    FUSE_WRITE => {
                        if body.len() < size_of::<FuseWriteIn>() {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                            continue;
                        }
                        let offset = read_u64(body, 8) as usize;
                        let size = read_u32(body, 16) as usize;
                        let data = &body[size_of::<FuseWriteIn>()..];
                        let take = size.min(data.len());
                        if let Some(node) = nodes.get_mut(&hdr.nodeid) {
                            let end = offset + take;
                            if end > node.data.len() {
                                node.data.resize(end, 0);
                            }
                            node.data[offset..end].copy_from_slice(&data[..take]);
                            let mut payload = Vec::with_capacity(size_of::<FuseWriteOut>());
                            FuseWriteOut {
                                size: take as u32,
                                padding: 0,
                            }
                            .write_to(&mut payload);
                            send_reply(&session, hdr.unique, 0, &payload);
                        } else {
                            send_reply(&session, hdr.unique, -(abi::ENOENT as i32), &[]);
                        }
                    }
                    FUSE_READ => {
                        if body.len() < size_of::<FuseReadIn>() {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                            continue;
                        }
                        let offset = read_u64(body, 8) as usize;
                        let size = read_u32(body, 16) as usize;
                        if let Some(node) = nodes.get(&hdr.nodeid) {
                            if offset >= node.data.len() {
                                send_reply(&session, hdr.unique, 0, &[]);
                            } else {
                                let end = (offset + size).min(node.data.len());
                                send_reply(&session, hdr.unique, 0, &node.data[offset..end]);
                            }
                        } else {
                            send_reply(&session, hdr.unique, -(abi::ENOENT as i32), &[]);
                        }
                    }
                    FUSE_MKDIR => {
                        if body.len() < size_of::<FuseMkdirIn>() {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                            continue;
                        }
                        let mode = read_u32(body, 0);
                        let name_bytes = body[size_of::<FuseMkdirIn>()..]
                            .split(|&b| b == 0)
                            .next()
                            .unwrap_or(&[]);
                        let name = String::from(core::str::from_utf8(name_bytes).unwrap_or(""));
                        let ino = next_ino;
                        next_ino += 1;
                        let child = MemNode {
                            ino,
                            mode: abi::S_IFDIR | (mode & 0o7777),
                            data: Vec::new(),
                            children: BTreeMap::new(),
                            xattrs: BTreeMap::new(),
                        };
                        let attr = make_attr(&child);
                        nodes.insert(ino, child);
                        if let Some(dir) = nodes.get_mut(&hdr.nodeid) {
                            dir.children.insert(name, ino);
                        }
                        let mut payload = Vec::with_capacity(size_of::<FuseEntryOut>());
                        FuseEntryOut {
                            nodeid: ino,
                            generation: 1,
                            entry_valid: 1,
                            attr_valid: 1,
                            entry_valid_nsec: 0,
                            attr_valid_nsec: 0,
                            attr,
                        }
                        .write_to(&mut payload);
                        send_reply(&session, hdr.unique, 0, &payload);
                    }
                    FUSE_READDIR => {
                        let offset = if body.len() >= size_of::<FuseReadIn>() {
                            read_u64(body, 8) as usize
                        } else {
                            0
                        };
                        let mut list: Vec<(u64, u32, String)> = Vec::new();
                        if let Some(dir) = nodes.get(&hdr.nodeid) {
                            list.push((dir.ino, u32::from(abi::DT_DIR), String::from(".")));
                            list.push((FUSE_ROOT_ID, u32::from(abi::DT_DIR), String::from("..")));
                            for (name, &cid) in &dir.children {
                                let typ = nodes.get(&cid).map_or(u32::from(abi::DT_REG), |c| {
                                    if (c.mode & abi::S_IFMT) == abi::S_IFDIR {
                                        u32::from(abi::DT_DIR)
                                    } else {
                                        u32::from(abi::DT_REG)
                                    }
                                });
                                list.push((cid, typ, name.clone()));
                            }
                        }
                        let mut payload = Vec::new();
                        for (idx, (ino, typ, name)) in list.iter().enumerate().skip(offset) {
                            FuseDirent::write_entry(
                                &mut payload,
                                *ino,
                                (idx + 1) as u64,
                                *typ,
                                name.as_bytes(),
                            );
                        }
                        send_reply(&session, hdr.unique, 0, &payload);
                    }
                    FUSE_UNLINK | FUSE_RMDIR => {
                        let name_bytes = body.split(|&b| b == 0).next().unwrap_or(&[]);
                        let name = core::str::from_utf8(name_bytes).unwrap_or("");
                        let removed = nodes
                            .get_mut(&hdr.nodeid)
                            .and_then(|dir| dir.children.remove(name));
                        if let Some(cid) = removed {
                            nodes.remove(&cid);
                            send_reply(&session, hdr.unique, 0, &[]);
                        } else {
                            send_reply(&session, hdr.unique, -(abi::ENOENT as i32), &[]);
                        }
                    }
                    FUSE_SETXATTR => {
                        if body.len() < size_of::<FuseSetxattrIn>() {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                            continue;
                        }
                        let val_size = read_u32(body, 0) as usize;
                        let rest = &body[size_of::<FuseSetxattrIn>()..];
                        if let Some(nul) = rest.iter().position(|&b| b == 0) {
                            let name = core::str::from_utf8(&rest[..nul]).unwrap_or("");
                            let val_start = nul + 1;
                            let val_end = (val_start + val_size).min(rest.len());
                            if let Some(node) = nodes.get_mut(&hdr.nodeid) {
                                node.xattrs
                                    .insert(String::from(name), rest[val_start..val_end].to_vec());
                                send_reply(&session, hdr.unique, 0, &[]);
                            } else {
                                send_reply(&session, hdr.unique, -(abi::ENOENT as i32), &[]);
                            }
                        } else {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                        }
                    }
                    FUSE_GETXATTR => {
                        if body.len() < size_of::<FuseGetxattrIn>() {
                            send_reply(&session, hdr.unique, -(abi::EINVAL as i32), &[]);
                            continue;
                        }
                        let req_size = read_u32(body, 0) as usize;
                        let name_bytes = body[size_of::<FuseGetxattrIn>()..]
                            .split(|&b| b == 0)
                            .next()
                            .unwrap_or(&[]);
                        let name = core::str::from_utf8(name_bytes).unwrap_or("");
                        let val = nodes
                            .get(&hdr.nodeid)
                            .and_then(|n| n.xattrs.get(name))
                            .cloned();
                        match val {
                            None => send_reply(&session, hdr.unique, -(abi::ENODATA as i32), &[]),
                            Some(v) if req_size == 0 => {
                                let mut payload = Vec::with_capacity(size_of::<FuseGetxattrOut>());
                                FuseGetxattrOut {
                                    size: v.len() as u32,
                                    padding: 0,
                                }
                                .write_to(&mut payload);
                                send_reply(&session, hdr.unique, 0, &payload);
                            }
                            Some(v) if req_size < v.len() => {
                                send_reply(&session, hdr.unique, -(abi::ERANGE as i32), &[]);
                            }
                            Some(v) => send_reply(&session, hdr.unique, 0, &v),
                        }
                    }
                    FUSE_LISTXATTR => {
                        let req_size = if body.len() >= size_of::<FuseGetxattrIn>() {
                            read_u32(body, 0) as usize
                        } else {
                            0
                        };
                        let mut flat = Vec::new();
                        if let Some(node) = nodes.get(&hdr.nodeid) {
                            for k in node.xattrs.keys() {
                                flat.extend_from_slice(k.as_bytes());
                                flat.push(0);
                            }
                        }
                        if req_size == 0 {
                            let mut payload = Vec::with_capacity(size_of::<FuseGetxattrOut>());
                            FuseGetxattrOut {
                                size: flat.len() as u32,
                                padding: 0,
                            }
                            .write_to(&mut payload);
                            send_reply(&session, hdr.unique, 0, &payload);
                        } else {
                            send_reply(&session, hdr.unique, 0, &flat);
                        }
                    }
                    FUSE_REMOVEXATTR => {
                        let name_bytes = body.split(|&b| b == 0).next().unwrap_or(&[]);
                        let name = core::str::from_utf8(name_bytes).unwrap_or("");
                        let ok = nodes
                            .get_mut(&hdr.nodeid)
                            .and_then(|n| n.xattrs.remove(name))
                            .is_some();
                        if ok {
                            send_reply(&session, hdr.unique, 0, &[]);
                        } else {
                            send_reply(&session, hdr.unique, -(abi::ENODATA as i32), &[]);
                        }
                    }
                    FUSE_FLUSH | FUSE_RELEASE | FUSE_RELEASEDIR => {
                        send_reply(&session, hdr.unique, 0, &[]);
                    }
                    FUSE_FORGET => {
                        // FUSE_FORGET never takes a reply.
                    }
                    FUSE_DESTROY => {
                        send_reply(&session, hdr.unique, 0, &[]);
                        break;
                    }
                    _ => {
                        send_reply(&session, hdr.unique, -(abi::ENOSYS as i32), &[]);
                    }
                }
            }
            daemon_done.complete();
        },
        0,
    )
    .expect("spawn fuse self-test daemon");

    // Exercise mounted FuseFs end-to-end.
    let sfs = fs.statfs().expect("fuse statfs failed");
    assert_eq!(sfs.magic, FUSE_SUPER_MAGIC);
    assert_eq!(sfs.total_blocks, 1024);
    assert_eq!(
        fs.conn.negotiated_version(),
        (FUSE_KERNEL_VERSION, FUSE_KERNEL_MINOR_VERSION)
    );
    assert_ne!(fs.conn.negotiated_flags() & FUSE_BIG_WRITES, 0);

    let root = fs.root_inode();
    let root_stat = root.metadata().expect("fuse root getattr failed");
    assert_eq!(root_stat.kind, InodeKind::Directory);
    assert_eq!(root_stat.ino, FUSE_ROOT_ID);

    let created = root
        .create("hello.txt", InodeKind::Regular, 0o644)
        .expect("fuse create failed");
    let looked = root.lookup("hello.txt").expect("fuse lookup failed");
    assert_eq!(
        created.metadata().unwrap().ino,
        looked.metadata().unwrap().ino
    );

    let handle = looked
        .open(abi::O_RDWR)
        .expect("fuse open failed")
        .expect("fuse open must return handle");
    let msg = b"SpaceKernel FUSE v7.31 OK!";
    assert_eq!(
        handle.write_at(0, msg).expect("fuse write failed"),
        msg.len()
    );
    let mut rbuf = vec![0u8; msg.len()];
    assert_eq!(
        handle.read_at(0, &mut rbuf).expect("fuse read failed"),
        msg.len()
    );
    assert_eq!(&rbuf, msg);

    handle
        .setxattr("user.fuse_tag", b"v7.31", 1)
        .expect("fuse setxattr failed");
    assert_eq!(
        handle
            .getxattr("user.fuse_tag")
            .expect("fuse getxattr failed"),
        b"v7.31"
    );
    assert_eq!(
        handle.listxattr().expect("fuse listxattr failed"),
        vec![String::from("user.fuse_tag")]
    );
    handle
        .removexattr("user.fuse_tag")
        .expect("fuse removexattr failed");
    assert_eq!(handle.getxattr("user.fuse_tag"), Err(VfsError::NoData));
    drop(handle);

    let subdir = root.mkdir("subdir", 0o755).expect("fuse mkdir failed");
    let entries = root.readdir().expect("fuse readdir failed");
    assert!(
        entries
            .iter()
            .any(|e| e.name == "hello.txt" && e.kind == InodeKind::Regular)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.name == "subdir" && e.kind == InodeKind::Directory)
    );

    drop(looked);
    drop(created);
    drop(subdir);
    root.unlink("hello.txt").expect("fuse unlink failed");
    assert_eq!(root.lookup("hello.txt").err(), Some(VfsError::NotFound));
    root.rmdir("subdir").expect("fuse rmdir failed");

    drop(root);
    drop(fs);
    done.wait();
    kinfo!("fuse: /dev/fuse + FuseFs v7.31 self-test passed");
}

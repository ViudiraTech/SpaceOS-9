/*
 *
 *       src/vfs/inode.rs
 *       Core VFS Inode, Superblock/FileSystem and DirEntry abstractions
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! VFS Inode and FileSystem traits.

use super::abi;
use crate::user::uaccess::IoBuffer;
use alloc::{string::String, sync::Arc, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    NotEmpty,
    InvalidArgument,
    BadFileDescriptor,
    PermissionDenied,
    NotPermitted,
    ReadOnlyFs,
    NoSpace,
    QuotaExceeded,
    NoSys,
    NotBlockDevice,
    IoError,
    NotSupported,
    TooManySymlinks,
    NameTooLong,
    Busy,
    Fault,
    WouldBlock,
    IllegalSeek,
    TooManyOpenFiles,
    FileTableFull,
    NotATty,
    NoSuchProcess,
    BrokenPipe,
    NoMemory,
    NoDevice,
    NoSuchDeviceOrAddress,
    /// A mapped file page no longer exists (SIGBUS on user access).
    MappedPastEnd,
    TimerExpired,
    TimedOut,
    ExecFormat,
    /// ETXTBSY: the file is being executed, or is open for writing.
    TextBusy,
    AddressInUse,
    AddressNotAvailable,
    NotASocket,
    ConnectionRefused,
    ConnectionReset,
    AlreadyConnected,
    NotConnected,
    ProtocolType,
    ProtocolNotSupported,
    AddressFamilyNotSupported,
    Interrupted,
    RestartSys,
    MessageTooLong,
    TooManyReferences,
    NoProtocolOption,
    DestinationRequired,
    CrossDevice,
    TooManyLinks,
    MessageNotSupported,
    NoBuffers,
    NetworkUnreachable,
    HostUnreachable,
    NetworkDown,
    HostDown,
    InProgress,
    AlreadyInProgress,
    NoData,
    Range,
    /// EOVERFLOW: value too large for the caller's buffer or type.
    Overflow,
    /// E2BIG: argument structure larger than supported with non-zero tail.
    TooBig,
    /// A valid Linux errno supplied by a filesystem or security hook.
    HookErrno(u16),
}

impl VfsError {
    pub fn to_errno(self) -> i64 {
        match self {
            Self::NotFound => -abi::ENOENT,
            Self::AlreadyExists => -abi::EEXIST,
            Self::NotADirectory => -abi::ENOTDIR,
            Self::IsADirectory => -abi::EISDIR,
            Self::NotEmpty => -abi::ENOTEMPTY,
            Self::InvalidArgument => -abi::EINVAL,
            Self::BadFileDescriptor => -abi::EBADF,
            Self::PermissionDenied => -abi::EACCES,
            Self::NotPermitted => -abi::EPERM,
            Self::ReadOnlyFs => -abi::EROFS,
            Self::NoSpace => -abi::ENOSPC,
            Self::QuotaExceeded => -abi::EDQUOT,
            Self::NoSys => -abi::ENOSYS,
            Self::NotBlockDevice => -abi::ENOTBLK,
            Self::IoError => -abi::EIO,
            Self::NotSupported => -95,
            Self::TooManySymlinks => -abi::ELOOP,
            Self::NameTooLong => -abi::ENAMETOOLONG,
            Self::Busy => -abi::EBUSY,
            Self::Fault => -abi::EFAULT,
            Self::WouldBlock => -abi::EAGAIN,
            Self::IllegalSeek => -abi::ESPIPE,
            Self::TooManyOpenFiles => -abi::EMFILE,
            Self::FileTableFull => -abi::ENFILE,
            Self::NoSuchProcess => -abi::ESRCH,
            Self::NotATty => -abi::ENOTTY,
            Self::BrokenPipe => -abi::EPIPE,
            Self::NoMemory => -abi::ENOMEM,
            Self::NoDevice => -abi::ENODEV,
            Self::NoSuchDeviceOrAddress => -6,
            Self::MappedPastEnd => -abi::EFAULT,
            Self::TimerExpired => -62, // ETIME
            Self::TimedOut => -110,
            Self::ExecFormat => -8,
            Self::TextBusy => -26,
            Self::AddressInUse => -abi::EADDRINUSE,
            Self::AddressNotAvailable => -abi::EADDRNOTAVAIL,
            Self::NotASocket => -abi::ENOTSOCK,
            Self::ConnectionRefused => -abi::ECONNREFUSED,
            Self::ConnectionReset => -abi::ECONNRESET,
            Self::AlreadyConnected => -abi::EISCONN,
            Self::NotConnected => -abi::ENOTCONN,
            Self::ProtocolNotSupported => -abi::EPROTONOSUPPORT,
            Self::ProtocolType => -abi::EPROTOTYPE,
            Self::AddressFamilyNotSupported => -abi::EAFNOSUPPORT,
            Self::Interrupted => -abi::EINTR,
            Self::RestartSys => -crate::signal::ERESTARTSYS,
            Self::MessageTooLong => -abi::EMSGSIZE,
            Self::TooManyReferences => -abi::ETOOMANYREFS,
            Self::NoProtocolOption => -abi::ENOPROTOOPT,
            Self::DestinationRequired => -abi::EDESTADDRREQ,
            Self::CrossDevice => -18,
            Self::TooManyLinks => -31,
            Self::MessageNotSupported => -abi::EOPNOTSUPP,
            Self::NoBuffers => -105,
            Self::Overflow => -75,
            Self::TooBig => -7,
            Self::HookErrno(errno) => -i64::from(errno),
            Self::NetworkUnreachable => -abi::ENETUNREACH,
            Self::HostUnreachable => -abi::EHOSTUNREACH,
            Self::NetworkDown => -abi::ENETDOWN,
            Self::HostDown => -abi::EHOSTDOWN,
            Self::InProgress => -abi::EINPROGRESS,
            Self::AlreadyInProgress => -abi::EALREADY,
            Self::NoData => -abi::ENODATA,
            Self::Range => -abi::ERANGE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InodeKind {
    Regular,
    Directory,
    CharDevice,
    BlockDevice,
    Symlink,
    Fifo,
    Socket,
}

#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub kind: InodeKind,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub size: u64,
    pub blksize: u64,
    pub blocks: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub atime: i64,
    pub atime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl Stat {
    pub fn simple(ino: u64, kind: InodeKind, mode: u32, size: u64) -> Self {
        Self {
            dev: 1,
            ino,
            kind,
            mode,
            nlink: if kind == InodeKind::Directory { 2 } else { 1 },
            uid: 0,
            gid: 0,
            rdev: 0,
            size,
            blksize: 4096,
            blocks: size.div_ceil(512),
            mtime: 0,
            mtime_nsec: 0,
            atime: 0,
            atime_nsec: 0,
            ctime: 0,
            ctime_nsec: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StatFs {
    pub magic: u64,
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub total_files: u64,
    pub free_files: u64,
    pub max_name_len: u64,
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub ino: u64,
    pub name: String,
    pub kind: InodeKind,
}

pub trait Inode: Send + Sync + core::any::Any {
    fn metadata(&self) -> Result<Stat, VfsError>;

    /// A fresh open-file session; dup() retains the returned session.
    fn open(&self, _flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        Ok(None)
    }

    /// Filesystem-specific permission check instead of generic DAC and its overrides.
    fn check_permission(&self, _want: u32) -> Option<Result<(), VfsError>> {
        None
    }

    /// Whether the current task may access the file in spite of its mode, as a
    /// process may its own `/proc/<pid>/fd`.
    fn permits_anyway(&self) -> bool {
        false
    }

    fn deactivate(&self) -> Result<(), VfsError> {
        Ok(())
    }

    /// PCM substream behind this file description, used by the PCM link
    /// ioctl.  Non-PCM inodes leave the default.
    #[cfg(feature = "sound")]
    fn sound_substream(&self) -> Option<alloc::sync::Arc<crate::sound::pcm::Substream>> {
        None
    }

    /// For Linux magic symlinks such as `/proc/<pid>/fd/<N>`, return the
    /// underlying open-file inode and path without re-walking the filesystem.
    /// Fails if the caller may not know what the link points to.
    fn magic_target(
        &self,
    ) -> Result<Option<(alloc::sync::Arc<dyn Inode>, alloc::string::String)>, VfsError> {
        Ok(None)
    }

    /// True for a bare character/block special file stored by a filesystem
    /// (ext4, tmpfs). Opening it goes to the driver that owns `stat.rdev`,
    /// as Linux `init_special_inode()` arranges; driver-backed devtmpfs nodes
    /// keep the default and open themselves.
    fn device_special(&self) -> bool {
        false
    }

    fn poll(&self) -> u32 {
        1 | 4
    }

    /// Declare how a blocked task learns that `poll` may have changed. The
    /// default rechecks every millisecond; inodes that announce their changes
    /// override this. Must not sleep: it runs under spin locks.
    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.tick();
    }

    /// Sequence of new readable activity for edge-triggered poll consumers.
    fn poll_read_generation(&self) -> u64 {
        0
    }

    /// Sequence of write-space notifications, even while POLLOUT stays set.
    fn poll_write_generation(&self) -> u64 {
        0
    }

    /// Optional regular-file shared mapping. This may sleep and is called
    /// before acquiring the address-space lock. Returns the maximum protection.
    fn prepare_shared_mmap(&self) -> Option<Result<u32, VfsError>> {
        None
    }

    /// Optional file-backed fault, including installation under the VM lock.
    /// The filesystem may sleep before taking that lock (e.g. for disk I/O).
    fn fault_shared_mmap(
        &self,
        _space: &Arc<crate::sync::Mutex<crate::user::UserAddressSpace>>,
        _address: u64,
        _file: &Arc<dyn Inode>,
        _offset: u64,
    ) -> Option<Result<bool, VfsError>> {
        None
    }

    fn mmap(
        &self,
        _space: &mut crate::user::UserAddressSpace,
        _address: u64,
        _length: u64,
        _offset: u64,
        _prot: u32,
    ) -> Result<(), VfsError> {
        Err(VfsError::NoDevice)
    }

    /// Map the page at file `offset` into `space` at `page` after a fault on a
    /// shared lazy mapping. Called with the address-space lock held, so it must
    /// not sleep. Implemented by page-backed inodes such as memfd.
    fn mmap_page(
        &self,
        _space: &mut crate::user::UserAddressSpace,
        _page: u64,
        _offset: u64,
        _prot: u32,
    ) -> Result<(), VfsError> {
        Err(VfsError::NoDevice)
    }

    /// The page at file `offset` is writable through a shared mapping, so a
    /// filesystem that keeps its pages in the cache has to write it back.
    fn mark_mapped_dirty(&self, _offset: u64) {}

    /// Internal device publication hook. Callers must own the device registry transaction.
    fn remove_node(&self, _name: &str) -> Result<(), VfsError> {
        Err(VfsError::ReadOnlyFs)
    }
    fn insert_node(&self, _name: &str, _node: Arc<dyn Inode>) -> Result<(), VfsError> {
        Err(VfsError::ReadOnlyFs)
    }

    fn chmod(&self, _mode: u32) -> Result<(), VfsError> {
        Err(VfsError::ReadOnlyFs)
    }
    fn chown(&self, _uid: u32, _gid: u32) -> Result<(), VfsError> {
        Err(VfsError::ReadOnlyFs)
    }

    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<usize, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    /// Read straight into `to` without an intermediate buffer. `None` if this
    /// file only implements `read_at`. A fault after some bytes arrived is a
    /// short read, and what did not arrive stays unread.
    fn read_iter(
        &self,
        _offset: u64,
        _to: &IoBuffer<'_>,
        _length: usize,
    ) -> Option<Result<usize, VfsError>> {
        None
    }

    /// Write straight from `from`; the counterpart of `read_iter`.
    fn write_iter(
        &self,
        _offset: u64,
        _from: &IoBuffer<'_>,
        _length: usize,
    ) -> Option<Result<usize, VfsError>> {
        None
    }

    fn truncate(&self, _size: u64) -> Result<(), VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        Err(VfsError::NotADirectory)
    }

    fn create(
        &self,
        _name: &str,
        _kind: InodeKind,
        _mode: u32,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn mkdir(&self, _name: &str, _mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn unlink(&self, _name: &str) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }

    fn rmdir(&self, _name: &str) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }

    fn symlink(&self, _name: &str, _target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    /// Create a persistent device node. Implemented by on-disk filesystems.
    fn mknod_device(
        &self,
        _name: &str,
        _kind: InodeKind,
        _mode: u32,
        _rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    /// Add a hard link named `name` in this directory to `target`.
    fn link(&self, _name: &str, _target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        Err(VfsError::NotPermitted)
    }

    /// Move `old_name` from this directory to `new_name` in `new_parent`.
    /// Fails with `CrossDevice` when `new_parent` lives on another filesystem.
    fn rename(
        &self,
        _old_name: &str,
        _new_parent: &Arc<dyn Inode>,
        _new_name: &str,
        _no_replace: bool,
    ) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }

    /// `None` leaves that timestamp untouched; values are `(seconds, nanoseconds)`.
    fn set_times(
        &self,
        _atime: Option<(i64, i64)>,
        _mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        Ok(())
    }

    fn readlink(&self) -> Result<String, VfsError> {
        Err(VfsError::InvalidArgument)
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        Err(VfsError::NotADirectory)
    }

    fn ioctl(&self, _cmd: u64, _arg: u64) -> Result<u64, VfsError> {
        Err(VfsError::NotATty)
    }

    /// The VT this node names when it is part of the kernel console: `Some(0)`
    /// for "the foreground terminal", `Some(n)` for `/dev/ttyn`.
    fn console_vt(&self) -> Option<usize> {
        None
    }

    /// Status-flag propagation for `fcntl(F_SETFL)`.
    fn set_nonblock(&self, _nonblock: bool) -> Result<(), VfsError> {
        Ok(())
    }

    /// Submit and/or wait for data writeback over an inclusive byte range.
    /// Memory-only and write-through inodes have no cached writes to drain.
    fn sync_file_range(&self, _start: u64, _end: u64, _flags: u32) -> Result<(), VfsError> {
        Ok(())
    }

    fn sync(&self) -> Result<(), VfsError> {
        Ok(())
    }

    fn sync_mapping(&self, _start: u64, _end: u64) -> Result<(), VfsError> {
        self.sync()
    }

    fn sync_filesystem(&self) -> Option<Result<(), VfsError>> {
        None
    }

    fn seek(&self, _offset: i64, _whence: u32) -> Result<u64, VfsError> {
        Err(VfsError::IllegalSeek)
    }

    /// Extended attribute read (Linux `getxattr(2)`).
    fn getxattr(&self, _name: &str) -> Result<Vec<u8>, VfsError> {
        Err(VfsError::NotSupported)
    }

    /// Extended attribute create/replace (Linux `setxattr(2)`, `flags`: `XATTR_CREATE=1`, `XATTR_REPLACE=2`).
    fn setxattr(&self, _name: &str, _value: &[u8], _flags: u32) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }

    /// List extended attribute names (Linux `listxattr(2)`).
    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        Err(VfsError::NotSupported)
    }

    /// Remove an extended attribute (Linux `removexattr(2)`).
    fn removexattr(&self, _name: &str) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMode {
    /// Namespace entries are stable between explicit VFS create/unlink calls
    /// and may be retained in the dentry and inode caches.
    Stable,
    /// Entries are generated from live kernel state and must be revalidated
    /// with the filesystem on every path component (procfs, sysfs, devtmpfs).
    Revalidate,
}

pub trait FileSystem: Send + Sync {
    fn fs_type(&self) -> &'static str;
    fn root_inode(&self) -> Arc<dyn Inode>;
    fn statfs(&self) -> Result<StatFs, VfsError>;
    /// Supported quota classes (user/group/project), not the active set.
    fn quota_types(&self) -> u8 {
        0
    }
    fn quota(
        &self,
        _kind: usize,
        _op: crate::vfs::quota::Op,
    ) -> Result<crate::vfs::quota::Reply, VfsError> {
        Err(VfsError::NoSys)
    }
    fn sync(&self) -> Result<(), VfsError> {
        Ok(())
    }
    fn cache_mode(&self) -> CacheMode {
        CacheMode::Stable
    }
    /// Set for filesystems whose media access mode cannot change once opened.
    fn fixed_readonly(&self) -> Option<bool> {
        None
    }
    /// Filesystem-specific superblock options shown after `rw`/`ro` in
    /// `/proc/<pid>/mountinfo` (Linux `->show_options`), each with a
    /// leading comma.
    fn super_options(&self) -> alloc::string::String {
        alloc::string::String::new()
    }
    /// The filesystem whose superblock this one presents (a bind mount's
    /// source), or `None` for a filesystem instance of its own.
    fn backing_fs(&self) -> Option<alloc::sync::Arc<dyn FileSystem>> {
        None
    }
}

/*
 *       src/ipc/mod.rs
 *       Core IPC objects: eventfd and AF_UNIX socket system calls
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! Core IPC objects.  This module owns the Linux syscall surface for `eventfd2`
//! and AF_UNIX sockets; the socket state machine lives in `unix`.

pub mod epoll;
pub(crate) mod fanotify;
pub mod futex;
pub mod futex_op;
pub mod inotify;
pub mod io_uring;
pub mod memfd;
pub mod message;
pub use crate::net::netlink;
pub mod pollwait;
pub mod shm;
pub mod signalfd;
pub(crate) mod sysv;
pub mod timerfd;

pub use pollwait::{block_briefly, kick_object, wake_object, wake_pollers};
pub mod unix;
pub mod userfaultfd;

use crate::{
    sched,
    sync::SpinLock,
    user::uaccess::{self, IoBuffer},
    vfs::{
        self, FdEntry, Inode, InodeKind, OpenFile, Stat, VfsError,
        abi::{self, O_CLOEXEC, O_NONBLOCK},
    },
};
use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use message::{MSG_PEEK, MSG_WAITALL};

/// Linux `MAX_RW_COUNT`: most bytes one call transfers.
pub const MAX_RW_COUNT: usize = 0x7fff_f000;

const EFD_SEMAPHORE: u32 = 1;
const MAX_COUNTER: u64 = u64::MAX - 1;

pub struct EventFd {
    counter: SpinLock<u64>,
    /// How often it was written to and read from. For edge-triggered epoll
    /// every write is news, even if nobody read the counter in between.
    writes: AtomicU64,
    reads: AtomicU64,
    /// Readers wait for a non-zero counter, writers for room to add.
    wait: sched::WaitQueue,
    semaphore: bool,
    nonblock: bool,
    ino: u64,
}

impl Inode for EventFd {
    fn metadata(&self) -> Result<Stat, VfsError> {
        Ok(Stat::simple(self.ino, InodeKind::CharDevice, 0o600, 0))
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if buf.len() < 8 {
            return Err(VfsError::InvalidArgument);
        }
        loop {
            let mut counter = self.counter.lock();
            if *counter != 0 {
                let value = if self.semaphore {
                    *counter -= 1;
                    1
                } else {
                    let value = *counter;
                    *counter = 0;
                    value
                };
                self.reads.fetch_add(1, Ordering::AcqRel);
                drop(counter);
                self.wait.wake_all();
                wake_object(self as *const Self);
                buf[..8].copy_from_slice(&value.to_le_bytes());
                return Ok(8);
            }
            drop(counter);
            if self.nonblock {
                return Err(VfsError::WouldBlock);
            }
            if self.wait.wait_interruptible(|| *self.counter.lock() != 0)
                == sched::WaitResult::Interrupted
            {
                return Err(VfsError::Interrupted);
            }
        }
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if buf.len() < 8 {
            return Err(VfsError::InvalidArgument);
        }
        let value = u64::from_le_bytes(buf[..8].try_into().unwrap());
        if value == u64::MAX {
            return Err(VfsError::InvalidArgument);
        }
        loop {
            let mut counter = self.counter.lock();
            if counter
                .checked_add(value)
                .is_some_and(|next| next <= MAX_COUNTER)
            {
                *counter += value;
                self.writes.fetch_add(1, Ordering::AcqRel);
                drop(counter);
                self.wait.wake_all();
                wake_object(self as *const Self);
                return Ok(8);
            }
            drop(counter);
            if self.nonblock {
                return Err(VfsError::WouldBlock);
            }
            let fits = || {
                self.counter
                    .lock()
                    .checked_add(value)
                    .is_some_and(|next| next <= MAX_COUNTER)
            };
            if self.wait.wait_interruptible(fits) == sched::WaitResult::Interrupted {
                return Err(VfsError::Interrupted);
            }
        }
    }

    fn poll_sources(&self, sources: &mut pollwait::PollSources) {
        sources.object(self as *const Self);
    }

    fn poll(&self) -> u32 {
        let counter = *self.counter.lock();
        let mut events = 0;
        if counter > 0 {
            events |= unix::POLLIN;
        }
        if counter < MAX_COUNTER {
            events |= unix::POLLOUT;
        }
        events
    }

    fn poll_read_generation(&self) -> u64 {
        self.writes.load(Ordering::Acquire)
    }

    fn poll_write_generation(&self) -> u64 {
        self.reads.load(Ordering::Acquire)
    }
}

pub fn eventfd2(initval: u32, flags: u32) -> i64 {
    if flags & !(EFD_SEMAPHORE | O_CLOEXEC | O_NONBLOCK) != 0 {
        return -abi::EINVAL;
    }
    let nonblock = flags & O_NONBLOCK != 0;
    let inode = Arc::new(EventFd {
        counter: SpinLock::new(initval as u64),
        writes: AtomicU64::new(0),
        reads: AtomicU64::new(0),
        wait: sched::WaitQueue::new(),
        semaphore: flags & EFD_SEMAPHORE != 0,
        nonblock,
        ino: vfs::tree::ino(),
    });
    let file = Arc::new(OpenFile::new(
        inode,
        String::from("anon_inode:[eventfd]"),
        abi::O_RDWR | if nonblock { O_NONBLOCK } else { 0 },
    ));
    let fd = match vfs::fd::install(
        0,
        FdEntry {
            file,
            cloexec: flags & O_CLOEXEC != 0,
        },
    ) {
        Ok(fd) => fd,
        Err(error) => return error.to_errno(),
    };
    fd as i64
}

// ---- AF_UNIX system call surface ------------------------------------------

const MSG_OOB: u64 = 1;
const MSG_CTRUNC: i32 = 0x08;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_EOR: u64 = 0x80;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;

const MAX_SCM_FDS: usize = 253;
const CMSG_HEADER: usize = 16;
/// `net.core.optmem_max`, the bound on control data.
const MAX_CONTROL: usize = 128 * 1024;

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, VfsError> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .ok_or(VfsError::InvalidArgument)?
            .try_into()
            .unwrap(),
    ))
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, VfsError> {
    Ok(u64::from_le_bytes(
        bytes
            .get(offset..offset + 8)
            .ok_or(VfsError::InvalidArgument)?
            .try_into()
            .unwrap(),
    ))
}

fn socket_inode(fd: u64) -> Result<Arc<unix::UnixSocket>, VfsError> {
    if fd > i32::MAX as u64 {
        return Err(VfsError::BadFileDescriptor);
    }
    let inode = vfs::current_fd_table()
        .read()
        .get(fd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file
        .inode
        .clone();
    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    any.downcast::<unix::UnixSocket>()
        .map_err(|_| VfsError::NotASocket)
}

fn current_cwd() -> String {
    vfs::current_cwd()
}

fn read_sockaddr(pointer: u64, length: u64) -> Result<unix::UnixAddress, VfsError> {
    if pointer == 0 || length == 0 {
        return Err(VfsError::InvalidArgument);
    }
    let length = usize::try_from(length).map_err(|_| VfsError::InvalidArgument)?;
    if length > 110 {
        return Err(VfsError::InvalidArgument);
    }
    let bytes = uaccess::read_vec(pointer, length, 110)?;
    let cwd = current_cwd();
    unix::decode_sockaddr(&bytes, &cwd)
}

/// `sockaddr` output follows Linux: copy at most the caller's capacity but
/// always report the full encoded length.
fn write_sockaddr(
    pointer: u64,
    length_pointer: u64,
    address: &unix::UnixAddress,
) -> Result<(), VfsError> {
    if pointer == 0 {
        return Ok(());
    }
    if length_pointer == 0 {
        return Err(VfsError::InvalidArgument);
    }
    let capacity = uaccess::read_value::<u32>(length_pointer)? as usize;
    let encoded = address.encode();
    let copy = capacity.min(encoded.len());
    uaccess::write(pointer, &encoded[..copy])?;
    uaccess::write_value(length_pointer, &(encoded.len() as u32))?;
    Ok(())
}

fn alloc_file(file: Arc<OpenFile>, cloexec: bool) -> Result<i32, VfsError> {
    vfs::fd::install(0, FdEntry { file, cloexec }).map(|fd| fd as i32)
}

fn socket_file(
    socket: Arc<unix::UnixSocket>,
    cloexec: bool,
    nonblock: bool,
) -> Result<i32, VfsError> {
    socket.set_nonblock(nonblock);
    let flags = abi::O_RDWR | if nonblock { O_NONBLOCK } else { 0 };
    alloc_file(unix::open_file(socket, flags), cloexec)
}

fn socket_from_kind(kind: u64) -> Result<(unix::SocketKind, bool, bool), i64> {
    let raw = kind as u32;
    let base = raw & !(unix::SOCK_CLOEXEC | unix::SOCK_NONBLOCK);
    let kind = unix::SocketKind::from_raw(base).map_err(|_| -abi::ESOCKTNOSUPPORT)?;
    Ok((
        kind,
        raw & unix::SOCK_CLOEXEC != 0,
        raw & unix::SOCK_NONBLOCK != 0,
    ))
}

pub fn socket(domain: u64, kind: u64, protocol: u64) -> i64 {
    crate::net::socket::socket(domain, kind, protocol)
}

pub fn socketpair(domain: u64, kind: u64, protocol: u64, address: u64) -> i64 {
    if domain != unix::AF_UNIX as u64 {
        return -abi::EAFNOSUPPORT;
    }
    if protocol != 0 {
        return -abi::EPROTONOSUPPORT;
    }
    let (kind, cloexec, nonblock) = match socket_from_kind(kind) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let (left, right) = match unix::UnixSocket::pair(kind, nonblock) {
        Ok(pair) => pair,
        Err(error) => return error.to_errno(),
    };
    let flags = abi::O_RDWR | if nonblock { O_NONBLOCK } else { 0 };
    let left = unix::open_file(left, flags);
    let right = unix::open_file(right, flags);
    let left_fd = match vfs::fd::install(
        0,
        FdEntry {
            file: left,
            cloexec,
        },
    ) {
        Ok(fd) => fd,
        Err(error) => return error.to_errno(),
    };
    let right_fd = match vfs::fd::install(
        0,
        FdEntry {
            file: right,
            cloexec,
        },
    ) {
        Ok(fd) => fd,
        Err(error) => {
            let _ = vfs::fd::close(left_fd);
            return error.to_errno();
        }
    };
    let pair = [left_fd as i32, right_fd as i32];
    if let Err(error) = uaccess::write_value(address, &pair) {
        let _ = vfs::fd::close(left_fd);
        let _ = vfs::fd::close(right_fd);
        return error.to_errno();
    }
    0
}

/// Deliver a queued netlink datagram into a user buffer and source address.
fn netlink_receive(
    socket: &Arc<netlink::NetlinkSocket>,
    buffer: u64,
    capacity: usize,
    flags: u64,
    source: u64,
    source_length: u64,
) -> Result<(usize, usize), VfsError> {
    let (pid, groups, payload) =
        socket.receive_flags(flags & MSG_DONTWAIT != 0, flags & MSG_PEEK != 0)?;
    let copied = capacity.min(payload.len());
    uaccess::write(buffer, &payload[..copied])?;
    if source != 0 {
        let raw = netlink::encoded_source(pid, groups);
        let room = uaccess::read_value::<u32>(source_length)? as usize;
        uaccess::write(source, &raw[..room.min(raw.len())])?;
        uaccess::write_value(source_length, &(raw.len() as u32))?;
    }
    Ok((copied, payload.len()))
}

pub fn bind(fd: u64, address: u64, length: u64) -> i64 {
    if let Some(socket) = netlink::instance(fd) {
        let result =
            uaccess::read_vec(address, length as usize, 128).and_then(|raw| socket.bind(&raw));
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let result =
            uaccess::read_vec(address, length as usize, 128).and_then(|raw| socket.bind(&raw));
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    let address = match read_sockaddr(address, length) {
        Ok(address) => address,
        Err(error) => return error.to_errno(),
    };
    match socket.bind(address) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn listen(fd: u64, backlog: u64) -> i64 {
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        return match socket.listen(backlog as u32) {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    match socket.listen(backlog as u32) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn connect(fd: u64, address: u64, length: u64) -> i64 {
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let result = uaccess::read_vec(address, length as usize, 128)
            .and_then(|raw| socket.connect(&raw, false));
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    let address = match read_sockaddr(address, length) {
        Ok(address) => address,
        Err(error) => return error.to_errno(),
    };
    let target = match unix::lookup(&address) {
        Ok(target) => target,
        Err(error) => return error.to_errno(),
    };
    match socket.connect(&target, address) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn accept4(fd: u64, address: u64, length: u64, flags: u64) -> i64 {
    if flags & !(unix::SOCK_CLOEXEC as u64 | unix::SOCK_NONBLOCK as u64) != 0 {
        return -abi::EINVAL;
    }
    let nonblock = flags & unix::SOCK_NONBLOCK as u64 != 0;
    let cloexec = flags & unix::SOCK_CLOEXEC as u64 != 0;
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let (inode, peer) = match socket.accept(nonblock) {
            Ok(result) => result,
            Err(error) => return error.to_errno(),
        };
        let file = crate::net::socket::socket_file(inode, "socket:inet", nonblock);
        let accepted = match alloc_file(file, cloexec) {
            Ok(fd) => fd,
            Err(error) => return error.to_errno(),
        };
        if let Some(peer) = peer
            && address != 0
            && length != 0
        {
            let room = match uaccess::read_value::<u32>(length) {
                Ok(room) => room as usize,
                Err(error) => {
                    let _ = vfs::fd::close(accepted as usize);
                    return error.to_errno();
                }
            };
            if let Err(error) = uaccess::write(address, &peer[..room.min(peer.len())]) {
                let _ = vfs::fd::close(accepted as usize);
                return error.to_errno();
            }
            if let Err(error) = uaccess::write_value(length, &(peer.len() as u32)) {
                let _ = vfs::fd::close(accepted as usize);
                return error.to_errno();
            }
        }
        return accepted as i64;
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    let peer = match socket.accept(nonblock) {
        Ok(peer) => peer,
        Err(error) => return error.to_errno(),
    };
    let peer_address = peer.peer_address().unwrap_or(unix::UnixAddress::Unnamed);
    let accepted = match socket_file(peer, cloexec, nonblock) {
        Ok(fd) => fd,
        Err(error) => return error.to_errno(),
    };
    if let Err(error) = write_sockaddr(address, length, &peer_address) {
        let _ = vfs::fd::close(accepted as usize);
        return error.to_errno();
    }
    accepted as i64
}

pub fn getsockname(fd: u64, address: u64, length: u64) -> i64 {
    if let Some(socket) = netlink::instance(fd) {
        let raw = socket.address();
        let result = uaccess::read_value::<u32>(length).and_then(|room| {
            uaccess::write(address, &raw[..(room as usize).min(raw.len())])?;
            uaccess::write_value(length, &(raw.len() as u32))
        });
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let raw = socket.local_address();
        let result = uaccess::read_value::<u32>(length).and_then(|room| {
            uaccess::write(address, &raw[..(room as usize).min(raw.len())])?;
            uaccess::write_value(length, &(raw.len() as u32))
        });
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    match write_sockaddr(address, length, &socket.local_address()) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn getpeername(fd: u64, address: u64, length: u64) -> i64 {
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let Some(raw) = socket.peer_address() else {
            return -abi::ENOTCONN;
        };
        let result = uaccess::read_value::<u32>(length).and_then(|room| {
            uaccess::write(address, &raw[..(room as usize).min(raw.len())])?;
            uaccess::write_value(length, &(raw.len() as u32))
        });
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    let Some(peer) = socket.peer_address() else {
        return -abi::ENOTCONN;
    };
    match write_sockaddr(address, length, &peer) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn shutdown(fd: u64, how: u32) -> i64 {
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        return match socket.shutdown(how) {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    match socket.shutdown(how) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

#[derive(Default)]
struct SendControl {
    descriptors: Vec<Arc<OpenFile>>,
    credentials: Option<unix::Credentials>,
}

fn parse_control(control: &[u8]) -> Result<SendControl, VfsError> {
    let mut result = SendControl::default();
    let mut offset = 0usize;
    let mut saw_rights = false;
    let mut saw_credentials = false;
    while control.len().saturating_sub(offset) >= CMSG_HEADER {
        let length = u64_at(control, offset)? as usize;
        let level = u32_at(control, offset + 8)? as i32;
        let kind = u32_at(control, offset + 12)? as i32;
        if length < CMSG_HEADER || length > control.len() - offset {
            return Err(VfsError::InvalidArgument);
        }
        if level == unix::SOL_SOCKET {
            match kind {
                unix::SCM_RIGHTS => {
                    if saw_rights || !(length - CMSG_HEADER).is_multiple_of(4) {
                        return Err(VfsError::InvalidArgument);
                    }
                    saw_rights = true;
                    let count = (length - CMSG_HEADER) / 4;
                    if count > MAX_SCM_FDS {
                        return Err(VfsError::InvalidArgument);
                    }
                    let table = vfs::current_fd_table();
                    let table = table.read();
                    for index in 0..count {
                        let fd = u32_at(control, offset + CMSG_HEADER + index * 4)? as i32;
                        if fd < 0 {
                            return Err(VfsError::BadFileDescriptor);
                        }
                        let entry = table.get(fd as usize).ok_or(VfsError::BadFileDescriptor)?;
                        result.descriptors.push(entry.file);
                    }
                }
                unix::SCM_CREDENTIALS => {
                    if saw_credentials || length != CMSG_HEADER + 12 {
                        return Err(VfsError::InvalidArgument);
                    }
                    saw_credentials = true;
                    let credentials =
                        unix::Credentials::decode(&control[offset + CMSG_HEADER..offset + length])?;
                    credentials.may_claim()?;
                    result.credentials = Some(credentials);
                }
                // Unknown SOL_SOCKET control messages are ignored, matching
                // Linux's treatment of control data it does not implement.
                _ => {}
            }
        }
        let aligned = (length + 7) & !7;
        if aligned >= control.len() - offset {
            offset = control.len();
        } else {
            offset += aligned;
        }
    }
    if result.descriptors.len() > MAX_SCM_FDS {
        return Err(VfsError::InvalidArgument);
    }
    Ok(result)
}

/// `import_iovec()`: at most `UIO_MAXIOV` parts, cut to `MAX_RW_COUNT` in all.
fn read_iovecs(address: u64, count: u64) -> Result<Vec<(u64, usize)>, VfsError> {
    if count > 1024 {
        return Err(VfsError::MessageTooLong);
    }
    let bytes = uaccess::read_vec(address, count as usize * 16, 16 * 1024)?;
    let mut result = Vec::with_capacity(count as usize);
    let mut total = 0usize;
    for entry in bytes.chunks_exact(16) {
        let base = u64_at(entry, 0)?;
        let length = u64_at(entry, 8)?;
        if length > i64::MAX as u64 {
            return Err(VfsError::InvalidArgument);
        }
        let take = (length as usize).min(MAX_RW_COUNT - total);
        result.push((base, take));
        total += take;
    }
    Ok(result)
}

fn total_length(iovecs: &[(u64, usize)]) -> usize {
    iovecs.iter().map(|(_, length)| length).sum()
}

/// Send `length` bytes of `from` on the socket `fd`, whatever its family.
fn send_message(
    fd: u64,
    from: &IoBuffer<'_>,
    length: usize,
    name: (u64, u64),
    control: (u64, usize),
    flags: u64,
) -> Result<usize, VfsError> {
    if flags & MSG_OOB != 0 {
        return Err(VfsError::NotSupported);
    }
    let named = name.0 != 0 && name.1 != 0;
    if let Some(socket) = netlink::instance(fd) {
        let destination = if named {
            uaccess::read_vec(name.0, name.1 as usize, 128)?
        } else {
            Vec::new()
        };
        let limit = message::Boundary::Message(netlink::MAX_SEND);
        return message::send(limit, from, length, flags, |bytes, _| {
            socket.send(&destination, bytes)
        });
    }
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let destination = if named {
            Some(uaccess::read_vec(name.0, name.1 as usize, 128)?)
        } else {
            None
        };
        return message::send(socket.boundary(), from, length, flags, |bytes, _| {
            socket.send(bytes, destination.as_deref(), flags)
        });
    }
    let socket = socket_inode(fd)?;
    // `unix_seqpacket_sendmsg` ignores an address.
    let destination = if named && socket.kind() != unix::SocketKind::Seqpacket {
        Some(read_sockaddr(name.0, name.1)?)
    } else {
        None
    };
    let control = if control.0 == 0 || control.1 == 0 {
        SendControl::default()
    } else {
        if control.1 > MAX_CONTROL {
            return Err(VfsError::NoBuffers);
        }
        parse_control(&uaccess::read_vec(control.0, control.1, MAX_CONTROL)?)?
    };
    let target = match &destination {
        Some(_) if socket.kind() == unix::SocketKind::Stream => {
            return Err(if socket.has_peer() {
                VfsError::AlreadyConnected
            } else {
                VfsError::NotSupported
            });
        }
        Some(address) if address.is_unnamed() => return Err(VfsError::InvalidArgument),
        Some(address) => Some(unix::lookup(address)?),
        None => None,
    };
    let dontwait = flags & MSG_DONTWAIT != 0;
    message::send(socket.boundary(), from, length, flags, |bytes, first| {
        let descriptors = if first { &control.descriptors[..] } else { &[] };
        match &target {
            Some(target) => {
                socket.send_to(target, bytes, descriptors, control.credentials, dontwait)
            }
            None => socket.send(bytes, descriptors, control.credentials, dontwait),
        }
    })
}

pub fn sendto(
    fd: u64,
    buffer: u64,
    length: u64,
    flags: u64,
    address: u64,
    address_len: u64,
) -> i64 {
    let length = length.min(MAX_RW_COUNT as u64) as usize;
    let from = IoBuffer::user(buffer);
    count(send_message(
        fd,
        &from,
        length,
        (address, address_len),
        (0, 0),
        flags,
    ))
}

pub fn sendmsg(fd: u64, message: u64, flags: u64) -> i64 {
    count((|| {
        let header = read_msghdr(message)?;
        let iovecs = read_iovecs(header.iov, header.iovlen)?;
        send_message(
            fd,
            &IoBuffer::vectors(&iovecs),
            total_length(&iovecs),
            (header.name, u64::from(header.namelen)),
            (header.control, header.controllen as usize),
            flags,
        )
    })())
}

fn count(result: Result<usize, VfsError>) -> i64 {
    match result {
        Ok(count) => count as i64,
        Err(error) => error.to_errno(),
    }
}

/// Linux LP64 mmsghdr is a 56-byte msghdr followed by msg_len and padding.
pub fn sendmmsg(fd: u64, vector: u64, count: u32, flags: u64) -> i64 {
    let mut sent = 0;
    while sent < i64::from(count.min(1024)) {
        let Some(addr) = vector
            .checked_add(sent as u64 * 64)
            .filter(|p| p.checked_add(64).is_some())
        else {
            return if sent == 0 { -abi::EFAULT } else { sent };
        };
        let n = sendmsg(fd, addr, flags);
        if n < 0 {
            return if sent == 0 { n } else { sent };
        }
        if let Err(e) = uaccess::write_value(addr + 56, &(n as u32)) {
            return if sent == 0 { e.to_errno() } else { sent };
        }
        sent += 1;
    }
    sent
}

struct MsgHdr {
    name: u64,
    namelen: u32,
    iov: u64,
    iovlen: u64,
    control: u64,
    controllen: u64,
}

fn read_msghdr(address: u64) -> Result<MsgHdr, VfsError> {
    let bytes = uaccess::read_vec(address, 56, 56)?;
    Ok(MsgHdr {
        name: u64_at(&bytes, 0)?,
        namelen: u32_at(&bytes, 8)?,
        iov: u64_at(&bytes, 16)?,
        iovlen: u64_at(&bytes, 24)?,
        control: u64_at(&bytes, 32)?,
        controllen: u64_at(&bytes, 40)?,
    })
}

/// Receive into `to`. Also returns how many bytes of it were filled.
fn receive_inet(
    socket: &crate::net::socket::InetSocket,
    to: &IoBuffer<'_>,
    capacity: usize,
    flags: u64,
) -> Result<(crate::net::socket::InetReceived, usize), VfsError> {
    let stream = matches!(socket.boundary(), message::Boundary::Stream);
    let flags_once = flags & !MSG_WAITALL;
    let received = socket.receive(message::portion(stream, capacity), flags_once)?;
    message::store(to, 0, &received.data)?;
    let mut copied = received.data.len();
    if stream && !received.eof {
        copied = message::wait_all(to, copied, capacity, flags, |want| {
            let more = socket.receive(want, flags_once)?;
            Ok(Some(more.data))
        });
    }
    Ok((received, copied))
}

/// Receive into `to`. Also returns how many bytes of it were filled.
fn receive_unix(
    socket: &Arc<unix::UnixSocket>,
    to: &IoBuffer<'_>,
    capacity: usize,
    flags: u64,
) -> Result<(unix::Received, usize), VfsError> {
    let dontwait = flags & MSG_DONTWAIT != 0;
    let stream = socket.kind() == unix::SocketKind::Stream;
    let portion = message::portion(stream, capacity);
    let mut received = socket.receive(portion, flags & MSG_PEEK != 0, dontwait)?;
    message::store(to, 0, &received.bytes)?;
    let mut copied = received.bytes.len();
    if stream && !received.eof {
        copied = message::wait_all(to, copied, capacity, flags, |want| {
            // Descriptors mark the end of what one call returns.
            if !received.descriptors.is_empty() {
                return Ok(None);
            }
            let more = socket.receive(want, false, dontwait)?;
            received.descriptors = more.descriptors;
            received.credentials = received.credentials.or(more.credentials);
            Ok(Some(more.bytes))
        });
    }
    Ok((received, copied))
}

fn pad_control(control: &mut Vec<u8>) {
    while control.len() % 8 != 0 {
        control.push(0);
    }
}

fn install_rights(
    received: &mut unix::Received,
    control_pointer: u64,
    capacity: usize,
    cloexec: bool,
) -> Result<(Vec<u8>, bool), VfsError> {
    let mut output = Vec::new();
    let mut truncated = false;
    if received.descriptors.is_empty() {
        return Ok((output, truncated));
    }
    let max_fds = if control_pointer != 0 && capacity >= CMSG_HEADER {
        (capacity - CMSG_HEADER) / 4
    } else {
        0
    };
    let take = received.descriptors.len().min(max_fds);
    let mut installed = Vec::new();
    if take != 0 {
        for descriptor in received.descriptors.drain(..take) {
            match vfs::fd::install(
                0,
                FdEntry {
                    file: descriptor,
                    cloexec,
                },
            ) {
                Ok(fd) => installed.push(fd as i32),
                // Linux scm_detach_fds installs as many descriptors as fit,
                // closes the rest and sets MSG_CTRUNC instead of failing.
                Err(_) => {
                    truncated = true;
                    break;
                }
            }
        }
    }
    // Descriptors that did not fit are closed when the vector drops.
    if !received.descriptors.is_empty() {
        truncated = true;
    }
    if !installed.is_empty() {
        output.extend_from_slice(&((CMSG_HEADER + installed.len() * 4) as u64).to_le_bytes());
        output.extend_from_slice(&unix::SOL_SOCKET.to_le_bytes());
        output.extend_from_slice(&unix::SCM_RIGHTS.to_le_bytes());
        for fd in &installed {
            output.extend_from_slice(&fd.to_le_bytes());
        }
        pad_control(&mut output);
    }
    Ok((output, truncated))
}

/// As in Linux do_recvmmsg, the relative timeout is checked after each
/// successful receive. MSG_WAITFORONE makes subsequent receives nonblocking.
pub fn recvmmsg(fd: u64, vector: u64, count: u32, mut flags: u64, timeout: u64) -> i64 {
    const WAITFORONE: u64 = 0x10000;
    let deadline = if timeout != 0 {
        let [sec, ns] = match uaccess::read_value::<[i64; 2]>(timeout) {
            Ok(ts) => ts,
            Err(e) => return e.to_errno(),
        };
        if sec < 0 || !(0..1_000_000_000).contains(&ns) {
            return -abi::EINVAL;
        }
        Some(crate::time::uptime_nanos() as u128 + sec as u128 * 1_000_000_000 + ns as u128)
    } else {
        None
    };
    let Some(entry) = vfs::current_fd_table().read().get(fd as usize) else {
        return -abi::EBADF;
    };
    if entry.file.flags() & abi::O_PATH != 0 {
        return -abi::EBADF;
    }
    if !entry
        .file
        .inode
        .metadata()
        .is_ok_and(|m| m.kind == InodeKind::Socket)
    {
        return -abi::ENOTSOCK;
    }
    let mut received = 0u32;
    let mut remaining = 0;
    while received < count {
        let Some(addr) = vector
            .checked_add(received as u64 * 64)
            .filter(|p| p.checked_add(60).is_some())
        else {
            if received == 0 {
                return -abi::EFAULT;
            }
            break;
        };
        let n = recvmsg(fd, addr, flags & !WAITFORONE);
        if n < 0 {
            if received == 0 {
                return n;
            }
            break;
        }
        if let Err(e) = uaccess::write_value(addr + 56, &(n as u32)) {
            if received == 0 {
                return e.to_errno();
            }
            break;
        }
        received += 1;
        if flags & WAITFORONE != 0 {
            flags |= MSG_DONTWAIT;
        }
        if let Some(end) = deadline {
            remaining = end.saturating_sub(crate::time::uptime_nanos() as u128);
            if remaining == 0 {
                break;
            }
        }
    }
    if received > 0 && deadline.is_some() {
        let ts = [
            (remaining / 1_000_000_000) as u64,
            (remaining % 1_000_000_000) as u64,
        ];
        if let Err(e) = uaccess::write_value(timeout, &ts) {
            return e.to_errno();
        }
    }
    received as i64
}

pub fn recvmsg(fd: u64, message: u64, flags: u64) -> i64 {
    if let Some(socket) = netlink::instance(fd) {
        const MSG_TRUNC_OUT: u32 = 0x20;
        let result = (|| -> Result<usize, VfsError> {
            let header = read_msghdr(message)?;
            let iovecs = read_iovecs(header.iov, header.iovlen)?;
            let (pid, groups, payload, creds, timestamp, stamp) =
                socket.receive_message(flags & MSG_DONTWAIT != 0, flags & MSG_PEEK != 0)?;
            let mut copied = 0usize;
            for (base, length) in iovecs {
                if copied >= payload.len() {
                    break;
                }
                let take = length.min(payload.len() - copied);
                uaccess::write(base, &payload[copied..copied + take])?;
                copied += take;
            }
            if header.name != 0 {
                let raw = netlink::encoded_source(pid, groups);
                let room = (header.namelen as usize).min(raw.len());
                uaccess::write(header.name, &raw[..room])?;
                uaccess::write_value(message + 8, &(raw.len() as u32))?;
            }
            let mut items = Vec::new();
            timestamp.push_cmsg(stamp, &mut items);
            if let Some(cred) = creds {
                items.push(crate::net::socket::CmsgItem {
                    level: unix::SOL_SOCKET as i32,
                    kind: unix::SCM_CREDENTIALS as i32,
                    data: cred.encode().to_vec(),
                });
            }
            let (control, truncated) = crate::net::socket::encode_cmsgs(
                &items,
                false,
                header.control != 0,
                header.controllen as usize,
            );
            if !control.is_empty() {
                uaccess::write(header.control, &control)?;
            }
            uaccess::write_value(message + 40, &(control.len() as u64))?;
            let control_flags = if truncated { MSG_CTRUNC as u32 } else { 0 };
            let out = control_flags
                | if copied < payload.len() {
                    MSG_TRUNC_OUT
                } else {
                    0
                };
            uaccess::write_value(message + 48, &out)?;
            Ok(if flags & MSG_TRUNC != 0 {
                payload.len()
            } else {
                copied
            })
        })();
        return match result {
            Ok(count) => count as i64,
            Err(error) => error.to_errno(),
        };
    }
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        const MSG_ERRQUEUE: u64 = 0x2000;
        const INET_MSG_CTRUNC: i32 = 0x08;
        if flags & MSG_ERRQUEUE != 0 {
            return -abi::EAGAIN;
        }
        let result = (|| -> Result<usize, VfsError> {
            let header = read_msghdr(message)?;
            let iovecs = read_iovecs(header.iov, header.iovlen)?;
            let to = IoBuffer::vectors(&iovecs);
            let (received, copied) = receive_inet(&socket, &to, total_length(&iovecs), flags)?;
            if header.name != 0
                && let Some(source) = received.source.as_deref()
            {
                if header.namelen != 0 {
                    let room = (header.namelen as usize).min(source.len());
                    uaccess::write(header.name, &source[..room])?;
                }
                uaccess::write_value(message + 8, &(source.len() as u32))?;
            }
            let capacity = usize::try_from(header.controllen).unwrap_or(0);
            let (control, control_truncated) = crate::net::socket::encode_cmsgs(
                &received.cmsgs,
                received.control_truncated,
                header.control != 0,
                capacity,
            );
            if header.control != 0 && !control.is_empty() {
                uaccess::write(header.control, &control)?;
            }
            uaccess::write_value(message + 40, &(control.len() as u64))?;
            let mut message_flags = 0i32;
            if control_truncated {
                message_flags |= INET_MSG_CTRUNC;
            }
            if received.truncated {
                message_flags |= MSG_TRUNC as i32;
            }
            uaccess::write_value(message + 48, &message_flags)?;
            if received.truncated && flags & MSG_TRUNC != 0 {
                Ok(received.full_len)
            } else {
                Ok(copied)
            }
        })();
        return match result {
            Ok(count) => count as i64,
            Err(error) => error.to_errno(),
        };
    }
    let header = match read_msghdr(message) {
        Ok(header) => header,
        Err(error) => return error.to_errno(),
    };
    let iovecs = match read_iovecs(header.iov, header.iovlen) {
        Ok(iovecs) => iovecs,
        Err(error) => return error.to_errno(),
    };
    let to = IoBuffer::vectors(&iovecs);
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    let (mut received, copied) = match receive_unix(&socket, &to, total_length(&iovecs), flags) {
        Ok(received) => received,
        Err(error) => return error.to_errno(),
    };
    let data_truncated = received.truncated;
    let capacity = usize::try_from(header.controllen).unwrap_or(0);
    let (mut control, mut control_truncated) = match install_rights(
        &mut received,
        header.control,
        capacity,
        flags & MSG_CMSG_CLOEXEC != 0,
    ) {
        Ok(result) => result,
        Err(error) => return error.to_errno(),
    };
    if socket.passcred() {
        if let Some(credentials) = received.credentials {
            if header.control != 0 && capacity.saturating_sub(control.len()) >= CMSG_HEADER + 12 {
                control.extend_from_slice(&((CMSG_HEADER + 12) as u64).to_le_bytes());
                control.extend_from_slice(&unix::SOL_SOCKET.to_le_bytes());
                control.extend_from_slice(&unix::SCM_CREDENTIALS.to_le_bytes());
                control.extend_from_slice(&credentials.encode());
                pad_control(&mut control);
            } else {
                control_truncated = true;
            }
        }
    }
    if let Some(nanoseconds) = socket.timestamping()
        && (!received.bytes.is_empty() || received.stamp_us.is_some())
    {
        // SCM_TIMESTAMP carries a timeval, SCM_TIMESTAMPNS a timespec.
        let stamp = received
            .stamp_us
            .unwrap_or_else(crate::time::realtime_micros);
        let seconds = (stamp / 1_000_000) as i64;
        let fraction = if nanoseconds {
            (stamp % 1_000_000 * 1_000) as i64
        } else {
            (stamp % 1_000_000) as i64
        };
        if header.control != 0 && capacity.saturating_sub(control.len()) >= CMSG_HEADER + 16 {
            control.extend_from_slice(&((CMSG_HEADER + 16) as u64).to_le_bytes());
            control.extend_from_slice(&unix::SOL_SOCKET.to_le_bytes());
            let kind = if nanoseconds {
                unix::SO_TIMESTAMPNS
            } else {
                unix::SO_TIMESTAMP
            };
            control.extend_from_slice(&kind.to_le_bytes());
            control.extend_from_slice(&seconds.to_le_bytes());
            control.extend_from_slice(&fraction.to_le_bytes());
            pad_control(&mut control);
        } else {
            control_truncated = true;
        }
    }
    if header.name != 0 {
        let source = received
            .source
            .clone()
            .or_else(|| socket.peer_address())
            .unwrap_or(unix::UnixAddress::Unnamed);
        if header.namelen != 0 {
            let encoded = source.encode();
            let copy = (header.namelen as usize).min(encoded.len());
            if let Err(error) = uaccess::write(header.name, &encoded[..copy]) {
                return error.to_errno();
            }
        }
        if let Err(error) = uaccess::write_value(message + 8, &(source.encoded_len() as u32)) {
            return error.to_errno();
        }
    }
    if header.control != 0 && !control.is_empty() {
        if let Err(error) = uaccess::write(header.control, &control) {
            return error.to_errno();
        }
    }
    if let Err(error) = uaccess::write_value(message + 40, &(control.len() as u64)) {
        return error.to_errno();
    }
    let mut message_flags = 0i32;
    if control_truncated {
        message_flags |= MSG_CTRUNC;
    }
    if data_truncated && socket.kind() != unix::SocketKind::Stream {
        message_flags |= MSG_TRUNC as i32;
    }
    if socket.kind() == unix::SocketKind::Seqpacket && !received.eof {
        message_flags |= MSG_EOR as i32;
    }
    if let Err(error) = uaccess::write_value(message + 48, &message_flags) {
        return error.to_errno();
    }
    if data_truncated && socket.kind() != unix::SocketKind::Stream && flags & MSG_TRUNC != 0 {
        return received.full_len as i64;
    }
    copied as i64
}

pub fn recvfrom_netlink(
    socket: &Arc<netlink::NetlinkSocket>,
    buffer: u64,
    capacity: u64,
    flags: u64,
    source: u64,
    source_length: u64,
) -> i64 {
    match netlink_receive(
        socket,
        buffer,
        capacity as usize,
        flags,
        source,
        source_length,
    ) {
        Ok((copied, total)) => {
            if flags & MSG_TRUNC != 0 {
                total as i64
            } else {
                copied as i64
            }
        }
        Err(error) => error.to_errno(),
    }
}

pub fn recvfrom(
    fd: u64,
    buffer: u64,
    length: u64,
    flags: u64,
    address: u64,
    address_len: u64,
) -> i64 {
    let length = length.min(MAX_RW_COUNT as u64);
    if let Some(socket) = netlink::instance(fd) {
        return recvfrom_netlink(&socket, buffer, length, flags, address, address_len);
    }
    let to = IoBuffer::user(buffer);
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let (received, copied) = match receive_inet(&socket, &to, length as usize, flags) {
            Ok(received) => received,
            Err(error) => return error.to_errno(),
        };
        if address != 0
            && let Some(source) = received.source.as_deref()
        {
            let room = match uaccess::read_value::<u32>(address_len) {
                Ok(room) => room as usize,
                Err(error) => return error.to_errno(),
            };
            if let Err(error) = uaccess::write(address, &source[..room.min(source.len())]) {
                return error.to_errno();
            }
            if let Err(error) = uaccess::write_value(address_len, &(source.len() as u32)) {
                return error.to_errno();
            }
        }
        if received.truncated && flags & MSG_TRUNC != 0 {
            return received.full_len as i64;
        }
        return copied as i64;
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    let (received, copied) = match receive_unix(&socket, &to, length as usize, flags) {
        Ok(received) => received,
        Err(error) => return error.to_errno(),
    };
    if address != 0 {
        let source = received
            .source
            .clone()
            .or_else(|| socket.peer_address())
            .unwrap_or(unix::UnixAddress::Unnamed);
        if let Err(error) = write_sockaddr(address, address_len, &source) {
            return error.to_errno();
        }
    }
    if received.truncated && flags & MSG_TRUNC != 0 {
        return received.full_len as i64;
    }
    copied as i64
}

fn read_optlen(pointer: u64) -> Result<usize, VfsError> {
    if pointer == 0 {
        return Err(VfsError::Fault);
    }
    Ok(uaccess::read_value::<u32>(pointer)? as usize)
}

fn write_option(value: &[u8], pointer: u64, length_pointer: u64) -> Result<(), VfsError> {
    if pointer == 0 || length_pointer == 0 {
        return Err(VfsError::Fault);
    }
    let capacity = read_optlen(length_pointer)?;
    let copy = capacity.min(value.len());
    uaccess::write(pointer, &value[..copy])?;
    uaccess::write_value(length_pointer, &(value.len() as u32))?;
    Ok(())
}

pub fn getsockopt(fd: u64, level: u64, name: u64, value: u64, length: u64) -> i64 {
    const SO_COOKIE: u64 = 57;
    if level as i32 == unix::SOL_SOCKET && name == SO_COOKIE {
        // `sock_gen_cookie`: a number that no other socket ever has, which the
        // inode number already is.
        let result = (|| {
            let file = vfs::current_fd_table()
                .read()
                .get(fd as usize)
                .ok_or(VfsError::BadFileDescriptor)?
                .file;
            let stat = file.inode.metadata()?;
            if stat.kind != InodeKind::Socket {
                return Err(VfsError::NotASocket);
            }
            if read_optlen(length)? < 8 {
                return Err(VfsError::InvalidArgument);
            }
            write_option(&stat.ino.to_ne_bytes(), value, length)
        })();
        return result.map_or_else(|error| error.to_errno(), |()| 0);
    }
    if let Some(socket) = netlink::instance(fd) {
        let result = socket.getsockopt(level, name).and_then(|bytes| {
            let room = uaccess::read_value::<u32>(length)? as usize;
            uaccess::write(value, &bytes[..room.min(bytes.len())])?;
            uaccess::write_value(length, &(bytes.len() as u32))
        });
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let result = socket.getsockopt(level, name).and_then(|bytes| {
            let capacity = read_optlen(length)?;
            let copy = capacity.min(bytes.len());
            if copy != 0 {
                if value == 0 {
                    return Err(VfsError::Fault);
                }
                uaccess::write(value, &bytes[..copy])?;
            }
            uaccess::write_value(length, &(copy as u32))
        });
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    if level as i32 != unix::SOL_SOCKET {
        return -abi::ENOPROTOOPT;
    }
    let (sndbuf, rcvbuf) = socket.buffers();
    let (bytes, result) = match name as i32 {
        unix::SO_TYPE => (socket.kind().raw().to_le_bytes().to_vec(), Ok(())),
        unix::SO_ERROR => (socket.take_error().to_le_bytes().to_vec(), Ok(())),
        unix::SO_SNDBUF => ((sndbuf as i32).to_le_bytes().to_vec(), Ok(())),
        unix::SO_RCVBUF => ((rcvbuf as i32).to_le_bytes().to_vec(), Ok(())),
        unix::SO_PASSCRED => ((socket.passcred() as i32).to_le_bytes().to_vec(), Ok(())),
        unix::SO_PEERCRED => match socket.peer_credentials() {
            Some(credentials) => (credentials.encode().to_vec(), Ok(())),
            None => (Vec::new(), Err(-abi::ENOTCONN)),
        },
        unix::SO_PEERPIDFD => match socket.peer_process() {
            // The descriptor goes to the caller only once it fits.
            Some(_) if !read_optlen(length).is_ok_and(|room| room >= 4) => {
                (Vec::new(), Err(-abi::EINVAL))
            }
            Some(process) => match crate::syscall::install_pidfd(process, 0) {
                Ok(fd) => ((fd as i32).to_le_bytes().to_vec(), Ok(())),
                Err(error) => (Vec::new(), Err(error.to_errno())),
            },
            None => (Vec::new(), Err(-abi::ENODATA)),
        },
        unix::SO_PEERGROUPS => match socket.peer_credentials() {
            Some(_) => {
                let mut gids = Vec::new();
                // The supplementary groups, not the primary one.
                if let Some(task) = socket.peer_process().and_then(|task| task.upgrade()) {
                    gids = task.groups();
                }
                let mut out = Vec::with_capacity(gids.len() * 4);
                for g in gids {
                    out.extend_from_slice(&sched::ns::gid_to_user(g).to_le_bytes());
                }
                (out, Ok(()))
            }
            None => (Vec::new(), Err(-abi::ENOTCONN)),
        },
        unix::SO_TIMESTAMP => (
            i32::from(socket.timestamping() == Some(false))
                .to_le_bytes()
                .to_vec(),
            Ok(()),
        ),
        unix::SO_TIMESTAMPNS => (
            i32::from(socket.timestamping() == Some(true))
                .to_le_bytes()
                .to_vec(),
            Ok(()),
        ),
        unix::SO_ACCEPTCONN => (
            (socket.is_listening() as i32).to_le_bytes().to_vec(),
            Ok(()),
        ),
        unix::SO_PROTOCOL => (0i32.to_le_bytes().to_vec(), Ok(())),
        unix::SO_DOMAIN => ((unix::AF_UNIX as i32).to_le_bytes().to_vec(), Ok(())),
        UNIX_SOCK_COMMON_REUSEADDR
        | UNIX_SOCK_COMMON_DONTROUTE
        | UNIX_SOCK_COMMON_BROADCAST
        | UNIX_SOCK_COMMON_KEEPALIVE
        | UNIX_SOCK_COMMON_OOBINLINE
        | UNIX_SOCK_COMMON_PRIORITY
        | UNIX_SOCK_COMMON_REUSEPORT
        | UNIX_SOCK_COMMON_PASSSEC => (socket.sockopt(name as i32).to_le_bytes().to_vec(), Ok(())),
        _ => (Vec::new(), Err(-abi::ENOPROTOOPT)),
    };
    if let Err(error) = result {
        return error;
    }
    match write_option(&bytes, value, length) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

// ---- epoll / signalfd / timerfd -------------------------------------------

fn anon_fd(
    inode: Arc<dyn Inode>,
    name: alloc::string::String,
    cloexec: bool,
    nonblock: bool,
) -> i64 {
    let flags = abi::O_RDWR | if nonblock { O_NONBLOCK } else { 0 };
    let file = Arc::new(OpenFile::new(inode, name, flags));
    match alloc_file(file, cloexec) {
        Ok(fd) => fd as i64,
        Err(error) => error.to_errno(),
    }
}

pub fn memfd_create(name: u64, flags: u32) -> i64 {
    if flags & !(memfd::MFD_CLOEXEC | memfd::MFD_ALLOW_SEALING) != 0 {
        return -abi::EINVAL;
    }
    // mm/memfd.c: the name is at most MFD_NAME_MAX_LEN (NAME_MAX minus
    // "memfd:", 249) bytes plus its NUL; strnlen_user() finding no NUL in
    // that span is EINVAL, not ENAMETOOLONG.
    let name = match uaccess::string(name, 250) {
        Ok(name) => name,
        Err(VfsError::NameTooLong) => return -abi::EINVAL,
        Err(error) => return error.to_errno(),
    };
    let (memfd, cloexec) = match memfd::MemFd::create(name, flags) {
        Ok(memfd) => memfd,
        Err(error) => return error.to_errno(),
    };
    let path = memfd.file_name();
    let file = Arc::new(OpenFile::new(memfd, path, abi::O_RDWR));
    match alloc_file(file, cloexec) {
        Ok(fd) => fd as i64,
        Err(error) => error.to_errno(),
    }
}

pub fn epoll_create1(flags: u32) -> i64 {
    let instance = match epoll::create(flags) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    anon_fd(
        instance,
        String::from("anon_inode:[eventpoll]"),
        flags & abi::O_CLOEXEC != 0,
        false,
    )
}

pub fn epoll_create(size: i32) -> i64 {
    if size <= 0 {
        return -abi::EINVAL;
    }
    epoll_create1(0)
}

pub fn epoll_ctl(epfd: u64, op: u32, fd: i32, event: u64) -> i64 {
    let instance = match epoll::instance(epfd) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    match instance.control(op, fd, event) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn epoll_wait(epfd: u64, events: u64, maxevents: u32, timeout: i64) -> i64 {
    let instance = match epoll::instance(epfd) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    instance.wait(events, maxevents, timeout)
}

pub fn epoll_pwait(
    epfd: u64,
    events: u64,
    maxevents: u32,
    timeout: i64,
    sigmask: u64,
    sigsetsize: u64,
) -> i64 {
    if sigmask != 0 {
        if sigsetsize != 8 {
            return -abi::EINVAL;
        }
        match uaccess::read_value::<u64>(sigmask) {
            Ok(mask) => crate::signal::install_wait_mask(mask),
            Err(error) => return error.to_errno(),
        }
    }
    epoll_wait(epfd, events, maxevents, timeout)
}

pub fn epoll_pwait2(
    epfd: u64,
    events: u64,
    maxevents: u32,
    timeout: u64,
    sigmask: u64,
    sigsetsize: u64,
) -> i64 {
    let millis = if timeout == 0 {
        -1
    } else {
        let value: [i64; 2] = match uaccess::read_value(timeout) {
            Ok(value) => value,
            Err(error) => return error.to_errno(),
        };
        if value[0] < 0 || !(0..1_000_000_000).contains(&value[1]) {
            return -abi::EINVAL;
        }
        value[0]
            .saturating_mul(1000)
            .saturating_add((value[1] as u64).div_ceil(1_000_000) as i64)
    };
    epoll_pwait(epfd, events, maxevents, millis, sigmask, sigsetsize)
}

pub fn inotify_init1(flags: u32) -> i64 {
    const IN_CLOEXEC: u32 = 0o2000000;
    const IN_NONBLOCK: u32 = 0o4000;
    if flags & !(IN_CLOEXEC | IN_NONBLOCK) != 0 {
        return -abi::EINVAL;
    }
    let instance = match inotify::Inotify::create(flags & IN_NONBLOCK != 0) {
        Ok(i) => i,
        Err(e) => return e.to_errno(),
    };
    let file = Arc::new(OpenFile::new(
        instance,
        alloc::string::String::from("anon_inode:inotify"),
        abi::O_RDONLY,
    ));
    match alloc_file(file, flags & IN_CLOEXEC != 0) {
        Ok(fd) => fd as i64,
        Err(error) => error.to_errno(),
    }
}

pub fn inotify_add_watch(fd: u64, path: u64, mask: u32) -> i64 {
    let instance = match inotify::instance(fd) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    let result = uaccess::string(path, 4096).and_then(|text| {
        let full = vfs::resolve_at_path(abi::AT_FDCWD, &text)?;
        instance.add_watch(&full, mask)
    });
    match result {
        Ok(wd) => i64::from(wd),
        Err(error) => error.to_errno(),
    }
}

pub fn inotify_rm_watch(fd: u64, wd: i32) -> i64 {
    match inotify::instance(fd).and_then(|instance| instance.remove_watch(wd)) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn signalfd4(fd: i64, mask: u64, sigsetsize: u64, flags: u32) -> i64 {
    if sigsetsize != 8 {
        return -abi::EINVAL;
    }
    if flags & !(abi::O_CLOEXEC | O_NONBLOCK) != 0 {
        return -abi::EINVAL;
    }
    let mask = match uaccess::read_value::<u64>(mask) {
        Ok(mask) => mask,
        Err(error) => return error.to_errno(),
    };
    let nonblock = flags & O_NONBLOCK != 0;
    if fd == -1 {
        let inode = signalfd::SignalFd::new();
        inode.set_mask(mask);
        inode.set_nonblock(nonblock);
        return anon_fd(
            inode,
            String::from("anon_inode:[signalfd]"),
            flags & abi::O_CLOEXEC != 0,
            nonblock,
        );
    }
    if fd < 0 {
        return -abi::EBADF;
    }
    let instance = match signalfd::instance(fd as u64) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    instance.set_mask(mask);
    fd
}

pub fn signalfd(fd: i64, mask: u64, sigsetsize: u64) -> i64 {
    signalfd4(fd, mask, sigsetsize, 0)
}

pub fn timerfd_create(clockid: u32, flags: u32) -> i64 {
    const CLOCK_REALTIME: u32 = 0;
    const CLOCK_MONOTONIC: u32 = 1;
    const CLOCK_BOOTTIME: u32 = 7;
    if flags & !(abi::O_CLOEXEC | O_NONBLOCK) != 0 {
        return -abi::EINVAL;
    }
    if !matches!(clockid, CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME) {
        return -abi::EINVAL;
    }
    let nonblock = flags & O_NONBLOCK != 0;
    anon_fd(
        timerfd::TimerFd::create(clockid, nonblock),
        String::from("anon_inode:[timerfd]"),
        flags & abi::O_CLOEXEC != 0,
        nonblock,
    )
}

pub fn timerfd_settime(fd: u64, flags: u32, new_value: u64, old_value: u64) -> i64 {
    let instance = match timerfd::instance(fd) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    let spec = match uaccess::read_value::<[u64; 4]>(new_value) {
        Ok(spec) => spec,
        Err(error) => return error.to_errno(),
    };
    let old = match instance.settime(flags, &spec) {
        Ok(old) => old,
        Err(error) => return error.to_errno(),
    };
    // A task sleeping on this timer computed its wakeup from the old deadline.
    wake_object(Arc::as_ptr(&instance));
    if old_value != 0
        && let Err(error) = uaccess::write_value(old_value, &old)
    {
        return error.to_errno();
    }
    0
}

pub fn timerfd_gettime(fd: u64, old_value: u64) -> i64 {
    let instance = match timerfd::instance(fd) {
        Ok(instance) => instance,
        Err(error) => return error.to_errno(),
    };
    if old_value == 0 {
        return -abi::EFAULT;
    }
    match uaccess::write_value(old_value, &instance.gettime()) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub fn setsockopt(fd: u64, level: u64, name: u64, value: u64, length: u64) -> i64 {
    if let Some(socket) = netlink::instance(fd) {
        let result = uaccess::read_vec(value, length as usize, 4096)
            .and_then(|bytes| socket.setsockopt(level, name, &bytes));
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    if let Some(socket) = crate::net::socket::InetSocket::instance(fd) {
        let result = if length == 0 {
            socket.setsockopt(level, name, &[])
        } else if value == 0 {
            Err(VfsError::Fault)
        } else {
            uaccess::read_vec(value, length as usize, 4096)
                .and_then(|bytes| socket.setsockopt(level, name, &bytes))
        };
        return match result {
            Ok(()) => 0,
            Err(error) => error.to_errno(),
        };
    }
    let socket = match socket_inode(fd) {
        Ok(socket) => socket,
        Err(error) => return error.to_errno(),
    };
    if level as i32 != unix::SOL_SOCKET {
        return -abi::ENOPROTOOPT;
    }
    let length = length as usize;
    if length < 4 || value == 0 {
        return -abi::EINVAL;
    }
    let setting = match uaccess::read_value::<i32>(value) {
        Ok(setting) => setting,
        Err(error) => return error.to_errno(),
    };
    match name as i32 {
        unix::SO_PASSCRED => {
            if socket.passcred() != (setting != 0) {
                if let Err(error) = socket.set_passcred(setting != 0) {
                    return error.to_errno();
                }
            }
            if setting != 0 && socket.local_address().is_unnamed() {
                // SO_PASSCRED on an unbound socket autobinds an abstract name.
                if let Err(error) = socket.bind(unix::UnixAddress::Unnamed) {
                    return error.to_errno();
                }
            }
            0
        }
        unix::SO_SNDBUF => {
            socket.set_buffer(Some(setting.max(0) as usize), None);
            0
        }
        unix::SO_RCVBUF => {
            socket.set_buffer(None, Some(setting.max(0) as usize));
            0
        }
        unix::SO_SNDBUFFORCE => {
            if !crate::sched::ns::current_net_capable(crate::sched::cap::CAP_NET_ADMIN) {
                return -abi::EPERM;
            }
            socket.set_buffer(Some(setting.max(0) as usize), None);
            0
        }
        unix::SO_RCVBUFFORCE => {
            if !crate::sched::ns::current_net_capable(crate::sched::cap::CAP_NET_ADMIN) {
                return -abi::EPERM;
            }
            socket.set_buffer(None, Some(setting.max(0) as usize));
            0
        }
        unix::SO_TIMESTAMP | unix::SO_TIMESTAMPNS => {
            socket.set_timestamping(name as i32 == unix::SO_TIMESTAMPNS, setting != 0);
            0
        }
        // Common socket-layer fields Linux keeps for every family; AF_UNIX
        // stores and reports them but they do not change its behaviour.
        // SO_PASSSEC carries SCM_SECURITY labels, which no LSM here produces.
        UNIX_SOCK_COMMON_REUSEADDR
        | UNIX_SOCK_COMMON_DONTROUTE
        | UNIX_SOCK_COMMON_BROADCAST
        | UNIX_SOCK_COMMON_KEEPALIVE
        | UNIX_SOCK_COMMON_OOBINLINE
        | UNIX_SOCK_COMMON_REUSEPORT
        | UNIX_SOCK_COMMON_PASSSEC => {
            socket.set_sockopt(name as i32, i32::from(setting != 0));
            0
        }
        UNIX_SOCK_COMMON_PRIORITY => {
            if !(0..=6).contains(&setting)
                && !crate::sched::ns::current_net_capable(crate::sched::cap::CAP_NET_ADMIN)
            {
                return -abi::EPERM;
            }
            socket.set_sockopt(name as i32, setting);
            0
        }
        _ => -abi::ENOPROTOOPT,
    }
}

const UNIX_SOCK_COMMON_REUSEADDR: i32 = 2;
const UNIX_SOCK_COMMON_DONTROUTE: i32 = 5;
const UNIX_SOCK_COMMON_BROADCAST: i32 = 6;
const UNIX_SOCK_COMMON_KEEPALIVE: i32 = 9;
const UNIX_SOCK_COMMON_OOBINLINE: i32 = 10;
const UNIX_SOCK_COMMON_PRIORITY: i32 = 12;
const UNIX_SOCK_COMMON_REUSEPORT: i32 = 15;
const UNIX_SOCK_COMMON_PASSSEC: i32 = 34;

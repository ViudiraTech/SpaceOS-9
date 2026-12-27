/*
 *
 *       src/ipc/unix.rs
 *       AF_UNIX single-namespace sockets: stream, datagram and seqpacket
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Single-namespace AF_UNIX sockets with pathname/abstract/unnamed addressing,
//! stream/datagram/seqpacket delivery, SCM_RIGHTS, SCM_CREDENTIALS and
//! SO_PEERCRED.  Endpoint links are weak so a closed endpoint is observed as
//! EOF/EPIPE by its peer instead of keeping both objects alive.
//!
//! Blocking operations poll with a short sleep: the scheduler has no wait
//! channel for socket readiness yet, so a wakeup is at most one millisecond
//! late.  No spin lock is held across a sleep.

use crate::{ipc::message, user::uaccess::IoBuffer};
use crate::{
    sched,
    sync::SpinLock,
    vfs::{self, Inode, InodeKind, OpenFile, Stat, VfsError},
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

pub const AF_UNIX: u16 = 1;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_SEQPACKET: u32 = 5;
pub const SOCK_CLOEXEC: u32 = 0o2000000;
pub const SOCK_NONBLOCK: u32 = 0o4000;

pub const SOL_SOCKET: i32 = 1;
pub const SCM_RIGHTS: i32 = 1;
pub const SCM_CREDENTIALS: i32 = 2;

pub const SO_TYPE: i32 = 3;
pub const SO_ERROR: i32 = 4;
pub const SO_SNDBUF: i32 = 7;
pub const SO_RCVBUF: i32 = 8;
pub const SO_PASSCRED: i32 = 16;
pub const SO_PEERCRED: i32 = 17;
pub const SO_TIMESTAMP: i32 = 29;
pub const SO_ACCEPTCONN: i32 = 30;
pub const SO_SNDBUFFORCE: i32 = 32;
pub const SO_RCVBUFFORCE: i32 = 33;
pub const SO_TIMESTAMPNS: i32 = 35;
pub const SO_PROTOCOL: i32 = 38;
pub const SO_DOMAIN: i32 = 39;
pub const SO_PEERGROUPS: i32 = 59;
pub const SO_PEERPIDFD: i32 = 77;

const STREAM_CAPACITY: usize = 64 * 1024;
const DEFAULT_BUFFER: usize = 212_992;
const MAX_BACKLOG: usize = 4096;
const SOCKADDR_UN_SIZE: usize = 110;

// poll(2) event bits shared with eventfd, pipes and epoll.
pub const POLLIN: u32 = 0x001;
pub const POLLOUT: u32 = 0x004;
pub const POLLERR: u32 = 0x008;
pub const POLLHUP: u32 = 0x010;
pub const POLLNVAL: u32 = 0x020;
pub const POLLRDHUP: u32 = 0x2000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SocketKind {
    Stream,
    Dgram,
    Seqpacket,
}

impl SocketKind {
    pub fn from_raw(kind: u32) -> Result<Self, VfsError> {
        match kind {
            SOCK_STREAM => Ok(Self::Stream),
            SOCK_DGRAM => Ok(Self::Dgram),
            SOCK_SEQPACKET => Ok(Self::Seqpacket),
            _ => Err(VfsError::AddressFamilyNotSupported),
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            Self::Stream => SOCK_STREAM,
            Self::Dgram => SOCK_DGRAM,
            Self::Seqpacket => SOCK_SEQPACKET,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UnixAddress {
    Unnamed,
    Pathname(String),
    Abstract(Vec<u8>),
}

impl UnixAddress {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SOCKADDR_UN_SIZE);
        out.extend_from_slice(&AF_UNIX.to_le_bytes());
        match self {
            Self::Unnamed => {}
            Self::Pathname(path) => {
                let bytes = path.as_bytes();
                let length = bytes.len().min(107);
                out.extend_from_slice(&bytes[..length]);
                out.push(0);
            }
            Self::Abstract(name) => {
                out.push(0);
                let space = 107.min(name.len());
                out.extend_from_slice(&name[..space]);
            }
        }
        out
    }

    pub fn encoded_len(&self) -> usize {
        match self {
            Self::Unnamed => 2,
            Self::Pathname(path) => 2 + path.as_bytes().len().min(107) + 1,
            Self::Abstract(name) => 2 + 1 + name.len().min(107),
        }
    }

    pub fn is_unnamed(&self) -> bool {
        matches!(self, Self::Unnamed)
    }
}

/// Decode `sockaddr_un`.  `cwd` resolves relative pathnames at call time.
pub fn decode_sockaddr(bytes: &[u8], cwd: &str) -> Result<UnixAddress, VfsError> {
    if bytes.len() < 2 || bytes.len() > SOCKADDR_UN_SIZE {
        return Err(VfsError::InvalidArgument);
    }
    let family = u16::from_le_bytes([bytes[0], bytes[1]]);
    if family != AF_UNIX {
        return Err(VfsError::AddressFamilyNotSupported);
    }
    let path = &bytes[2..];
    if path.is_empty() {
        return Ok(UnixAddress::Unnamed);
    }
    if path[0] == 0 {
        // Linux abstract names include every byte supplied, embedded NULs and
        // the trailing NUL of the address, in the name.
        return Ok(UnixAddress::Abstract(path[1..].to_vec()));
    }
    let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    let name = core::str::from_utf8(&path[..end]).map_err(|_| VfsError::InvalidArgument)?;
    if name.is_empty() {
        return Err(VfsError::InvalidArgument);
    }
    let absolute = vfs::normalize_path(cwd, name);
    if absolute.as_bytes().len() >= 108 {
        return Err(VfsError::NameTooLong);
    }
    Ok(UnixAddress::Pathname(absolute))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

impl Credentials {
    /// `struct ucred`, with the IDs that the current task knows.
    pub fn encode(self) -> [u8; 12] {
        let mut out = [0u8; 12];
        let pid = sched::ns::current_ns_proxy().pid.nr(self.pid as u64) as u32;
        out[0..4].copy_from_slice(&pid.to_le_bytes());
        out[4..8].copy_from_slice(&sched::ns::uid_to_user(self.uid).to_le_bytes());
        out[8..12].copy_from_slice(&sched::ns::gid_to_user(self.gid).to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, VfsError> {
        if bytes.len() < 12 {
            return Err(VfsError::InvalidArgument);
        }
        let id = |at: usize, map: fn(u32) -> Option<u32>| {
            map(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
                .ok_or(VfsError::InvalidArgument)
        };
        Ok(Self {
            pid: sched::ns::current_ns_proxy()
                .pid
                .vpid_to_global(u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as u64)
                .ok_or(VfsError::NoSuchProcess)? as u32,
            uid: id(4, sched::ns::uid_from_user)?,
            gid: id(8, sched::ns::gid_from_user)?,
        })
    }
}

impl Credentials {
    /// `scm_check_creds`: whether the current task may send messages as these.
    pub fn may_claim(&self) -> Result<(), VfsError> {
        use sched::cap::{self, CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};
        let Some(task) = sched::current() else {
            return Ok(());
        };
        let own = task.credentials();
        let allowed = (u64::from(self.pid) == task.stats().tgid
            || cap::current_ns_capable(CAP_SYS_ADMIN))
            && ([own.uid, own.euid, own.suid].contains(&self.uid)
                || cap::current_ns_capable(CAP_SETUID))
            && ([own.gid, own.egid, own.sgid].contains(&self.gid)
                || cap::current_ns_capable(CAP_SETGID));
        if !allowed {
            return Err(VfsError::NotPermitted);
        }
        if sched::find_tgid(u64::from(self.pid)).is_none() {
            return Err(VfsError::NoSuchProcess);
        }
        Ok(())
    }
}

/// Who a message is from unless it says otherwise: the real IDs.
pub fn sender_credentials() -> Credentials {
    let mut credentials = current_credentials();
    if let Some(task) = sched::current() {
        let own = task.credentials();
        (credentials.uid, credentials.gid) = (own.uid, own.gid);
    }
    credentials
}

/// Who a connection is from (`SO_PEERCRED`): the effective IDs.
pub fn current_credentials() -> Credentials {
    sched::current().map_or(
        Credentials {
            pid: 0,
            uid: 0,
            gid: 0,
        },
        |task| {
            let credentials = task.credentials();
            Credentials {
                pid: task.stats().tgid as u32,
                uid: credentials.euid,
                gid: credentials.egid,
            }
        },
    )
}

struct Barrier {
    offset: u64,
    descriptors: Vec<Arc<OpenFile>>,
    credentials: Option<Credentials>,
}

#[derive(Default)]
struct StreamQueue {
    data: VecDeque<u8>,
    produced: u64,
    consumed: u64,
    barriers: VecDeque<Barrier>,
}

struct Packet {
    data: Vec<u8>,
    source: UnixAddress,
    credentials: Credentials,
    descriptors: Vec<Arc<OpenFile>>,
    /// CLOCK_REALTIME stamp taken at enqueue when the receiver had
    /// SO_TIMESTAMP{,NS} enabled (Linux `__net_timestamp`).
    stamp_us: Option<u64>,
}

struct State {
    kind: SocketKind,
    bound: Option<UnixAddress>,
    peer: Option<Weak<UnixSocket>>,
    peer_address: Option<UnixAddress>,
    peer_credentials: Option<Credentials>,
    peer_process: Option<sched::TaskWeak>,
    listening: bool,
    backlog: usize,
    pending: VecDeque<Arc<UnixSocket>>,
    read_generation: u64,
    stream: StreamQueue,
    packets: VecDeque<Packet>,
    packet_bytes: usize,
    read_shutdown: bool,
    write_shutdown: bool,
    peer_read_closed: bool,
    peer_write_closed: bool,
    peer_gone: bool,
    passcred: bool,
    sndbuf: usize,
    rcvbuf: usize,
    error: i32,
    /// `sk_max_ack_backlog` of a datagram socket: receive-queue length
    /// limit, sampled from `net.unix.max_dgram_qlen` at creation.
    max_dgram_qlen: usize,
    /// Generic SOL_SOCKET options that AF_UNIX stores and reports but which
    /// have no protocol effect (Linux `sock_setsockopt` common fields).
    sockopts: alloc::collections::BTreeMap<i32, i32>,
}

/// `/proc/sys/net/unix/max_dgram_qlen` (Linux default 10).
pub static MAX_DGRAM_QLEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(10);

impl State {
    fn pending_bytes(&self) -> usize {
        self.stream.data.len()
    }
}

pub struct UnixSocket {
    state: SpinLock<State>,
    /// Bumped by `notify` on every state change a blocked caller may await.
    events: core::sync::atomic::AtomicU64,
    write_generation: core::sync::atomic::AtomicU64,
    /// Tasks blocked on this socket's state: readers and accepters on their
    /// own socket, writers on their own socket for space their peer frees,
    /// connecters on the listener for backlog space.
    wait: crate::sched::WaitQueue,
    nonblock: AtomicBool,
    ino: u64,
    owner: Credentials,
    owner_process: Option<sched::TaskWeak>,
    /// Filesystem user and group of the creator.
    inode_owner: (u32, u32),
    address: SpinLock<Option<UnixAddress>>,
}

impl UnixSocket {
    fn new(kind: SocketKind, nonblock: bool) -> Arc<Self> {
        Arc::new(Self {
            state: SpinLock::new(State {
                kind,
                bound: None,
                peer: None,
                peer_address: None,
                peer_credentials: None,
                peer_process: None,
                listening: false,
                backlog: 0,
                pending: VecDeque::new(),
                read_generation: 0,
                stream: StreamQueue::default(),
                packets: VecDeque::new(),
                packet_bytes: 0,
                read_shutdown: false,
                write_shutdown: false,
                peer_read_closed: false,
                peer_write_closed: false,
                peer_gone: false,
                passcred: false,
                sndbuf: DEFAULT_BUFFER,
                rcvbuf: DEFAULT_BUFFER,
                error: 0,
                max_dgram_qlen: MAX_DGRAM_QLEN.load(Ordering::Relaxed) as usize,
                sockopts: alloc::collections::BTreeMap::new(),
            }),
            events: core::sync::atomic::AtomicU64::new(0),
            write_generation: core::sync::atomic::AtomicU64::new(0),
            wait: crate::sched::WaitQueue::new(),
            nonblock: AtomicBool::new(nonblock),
            ino: vfs::tree::ino(),
            owner: current_credentials(),
            owner_process: sched::current().map(|task| task.downgrade()),
            inode_owner: crate::syscall::identity::fs_ids(),
            address: SpinLock::new(None),
        })
    }

    pub fn pair(kind: SocketKind, nonblock: bool) -> Result<(Arc<Self>, Arc<Self>), VfsError> {
        let left = Self::new(kind, nonblock);
        let right = Self::new(kind, nonblock);
        let credentials = current_credentials();
        {
            let mut state = left.state.lock();
            state.peer = Some(Arc::downgrade(&right));
            state.peer_credentials = Some(credentials);
            state.peer_process = right.owner_process.clone();
        }
        {
            let mut state = right.state.lock();
            state.peer = Some(Arc::downgrade(&left));
            state.peer_credentials = Some(credentials);
            state.peer_process = left.owner_process.clone();
        }
        Ok((left, right))
    }

    pub fn new_socket(kind: SocketKind, nonblock: bool) -> Arc<Self> {
        Self::new(kind, nonblock)
    }

    /// Whether the socket keeps messages apart, and how long one may be.
    pub fn boundary(&self) -> message::Boundary {
        let state = self.state.lock();
        match state.kind {
            SocketKind::Stream => message::Boundary::Stream,
            SocketKind::Dgram | SocketKind::Seqpacket => message::Boundary::Message(state.sndbuf),
        }
    }

    /// The process at the other end.
    pub fn peer_process(&self) -> Option<sched::TaskWeak> {
        self.state.lock().peer_process.clone()
    }

    pub fn kind(&self) -> SocketKind {
        self.state.lock().kind
    }

    pub fn set_nonblock(&self, nonblock: bool) {
        self.nonblock.store(nonblock, Ordering::Release);
    }

    fn nonblocking(&self, flag: bool) -> bool {
        flag || self.nonblock.load(Ordering::Acquire)
    }

    pub fn bind(self: &Arc<Self>, address: UnixAddress) -> Result<(), VfsError> {
        if address.is_unnamed() {
            let address = autobind(self)?;
            let mut state = self.state.lock();
            state.bound = Some(address.clone());
            *self.address.lock() = Some(address);
            return Ok(());
        }
        {
            let state = self.state.lock();
            if state.bound.is_some() {
                return Err(VfsError::InvalidArgument);
            }
        }
        if let UnixAddress::Pathname(path) = &address
            && vfs::lookup_abs(path, false).is_ok()
        {
            return Err(VfsError::AddressInUse);
        }
        register(self, &address)?;
        if let UnixAddress::Pathname(path) = &address
            && let Err(error) = vfs::create_socket_abs(path)
        {
            unregister(&address, self.ino);
            return Err(if error == VfsError::AlreadyExists {
                VfsError::AddressInUse
            } else {
                error
            });
        }
        let mut state = self.state.lock();
        state.bound = Some(address.clone());
        *self.address.lock() = Some(address);
        Ok(())
    }

    pub fn listen(self: &Arc<Self>, backlog: u32) -> Result<(), VfsError> {
        if !matches!(self.kind(), SocketKind::Stream | SocketKind::Seqpacket) {
            return Err(VfsError::NotSupported);
        }
        {
            let state = self.state.lock();
            if state.listening {
                return Err(VfsError::AddressInUse);
            }
            if state.peer.is_some() {
                return Err(VfsError::InvalidArgument);
            }
            if state.bound.is_none() {
                drop(state);
                self.bind(UnixAddress::Unnamed)?;
            }
        }
        let mut state = self.state.lock();
        state.listening = true;
        state.backlog = (backlog as usize).clamp(1, MAX_BACKLOG);
        Ok(())
    }

    pub fn is_listening(&self) -> bool {
        self.state.lock().listening
    }

    fn events(&self) -> u64 {
        self.events.load(Ordering::Acquire)
    }

    /// Announce a state change: wake blocked callers and poll/epoll waiters.
    /// Must be called without this socket's state lock held.
    fn notify(&self) {
        self.events.fetch_add(1, Ordering::AcqRel);
        self.wait.wake_all_sync();
        crate::ipc::wake_object(self as *const Self);
    }

    /// Sleep until `notify` runs after `seen` was read, or a signal arrives.
    /// Callers loop and re-check their state, including pending signals.
    fn wait_change(&self, seen: u64) {
        let _ = self.wait.wait_interruptible(|| self.events() != seen);
    }

    pub fn accept(self: &Arc<Self>, nonblock: bool) -> Result<Arc<UnixSocket>, VfsError> {
        {
            let state = self.state.lock();
            if !state.listening {
                return Err(VfsError::InvalidArgument);
            }
        }
        loop {
            let seen = self.events();
            let accepted = self.state.lock().pending.pop_front();
            if let Some(peer) = accepted {
                // A connecter may be waiting for backlog space.
                self.notify();
                return Ok(peer);
            }
            if nonblock || self.nonblock.load(Ordering::Acquire) {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    pub fn is_nonblock(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    pub fn connect(
        self: &Arc<Self>,
        target: &Arc<UnixSocket>,
        target_address: UnixAddress,
    ) -> Result<(), VfsError> {
        if self.state.lock().listening {
            return Err(VfsError::InvalidArgument);
        }
        let kind = self.kind();
        if kind != target.kind() {
            return Err(VfsError::ProtocolType);
        }
        if matches!(kind, SocketKind::Dgram) {
            let mut state = self.state.lock();
            if state.peer.is_some() {
                return Err(VfsError::AlreadyConnected);
            }
            state.peer = Some(Arc::downgrade(target));
            state.peer_address = Some(target_address);
            state.peer_credentials = Some(target.owner);
            state.peer_process = target.owner_process.clone();
            return Ok(());
        }
        if !target.is_listening() {
            return Err(VfsError::ConnectionRefused);
        }
        if self.state.lock().peer.is_some() {
            return Err(VfsError::AlreadyConnected);
        }
        // `unix_may_passcred`: only a socket that passes credentials gets a
        // name of its own here.
        let (bound, passcred) = {
            let state = self.state.lock();
            (state.bound.clone(), state.passcred)
        };
        let client_address = match bound {
            Some(address) => address,
            None if passcred => {
                let address = autobind(self)?;
                let mut state = self.state.lock();
                state.bound = Some(address.clone());
                *self.address.lock() = Some(address.clone());
                address
            }
            None => UnixAddress::Unnamed,
        };
        let server = Self::new(kind, false);
        // The new end goes by the name of the listener.
        *server.address.lock() = target.address.lock().clone();
        let client_credentials = current_credentials();
        {
            let mut server_state = server.state.lock();
            server_state.peer = Some(Arc::downgrade(self));
            server_state.peer_address = Some(client_address);
            server_state.peer_credentials = Some(client_credentials);
            server_state.peer_process = sched::current().map(|task| task.downgrade());
        }
        {
            let mut state = self.state.lock();
            state.peer = Some(Arc::downgrade(&server));
            state.peer_address = Some(target_address);
            state.peer_credentials = Some(target.owner);
            state.peer_process = target.owner_process.clone();
        }
        let nonblock = self.nonblock.load(Ordering::Acquire);
        loop {
            let seen = target.events();
            {
                let mut listener = target.state.lock();
                if !listener.listening {
                    return Err(VfsError::ConnectionRefused);
                }
                if listener.pending.len() < listener.backlog {
                    listener.pending.push_back(server);
                    listener.read_generation = listener.read_generation.wrapping_add(1);
                    drop(listener);
                    target.notify();
                    return Ok(());
                }
            }
            if nonblock {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            target.wait_change(seen);
        }
    }

    pub fn send(
        &self,
        bytes: &[u8],
        descriptors: &[Arc<OpenFile>],
        credentials: Option<Credentials>,
        dontwait: bool,
    ) -> Result<usize, VfsError> {
        let kind = self.kind();
        match kind {
            SocketKind::Stream => {
                if bytes.is_empty() && !descriptors.is_empty() {
                    return Err(VfsError::InvalidArgument);
                }
                if bytes.is_empty() && credentials.is_some() {
                    return Err(VfsError::InvalidArgument);
                }
                self.send_stream(bytes, descriptors, credentials, dontwait)
            }
            SocketKind::Dgram | SocketKind::Seqpacket => {
                let target = {
                    let state = self.state.lock();
                    state
                        .peer
                        .as_ref()
                        .ok_or(VfsError::NotConnected)?
                        .upgrade()
                        // `unix_dgram_sendmsg` on what was connected once.
                        .ok_or(if kind == SocketKind::Seqpacket {
                            VfsError::BrokenPipe
                        } else {
                            VfsError::ConnectionRefused
                        })?
                };
                let source = self
                    .state
                    .lock()
                    .bound
                    .clone()
                    .unwrap_or(UnixAddress::Unnamed);
                let sndbuf = self.state.lock().sndbuf;
                target.enqueue_packet(
                    self as *const Self,
                    bytes,
                    descriptors,
                    credentials.unwrap_or_else(sender_credentials),
                    source,
                    sndbuf,
                    self.nonblocking(dontwait),
                )?;
                Ok(bytes.len())
            }
        }
    }

    fn send_stream(
        &self,
        bytes: &[u8],
        descriptors: &[Arc<OpenFile>],
        credentials: Option<Credentials>,
        dontwait: bool,
    ) -> Result<usize, VfsError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        {
            let state = self.state.lock();
            if state.peer.is_none() {
                return Err(VfsError::NotConnected);
            }
            if state.write_shutdown {
                return Err(VfsError::BrokenPipe);
            }
        }
        loop {
            // Read before checking state: a change after this ends the wait.
            let seen = self.events();
            let peer = {
                let state = self.state.lock();
                state.peer.as_ref().and_then(Weak::upgrade)
            };
            let Some(peer) = peer else {
                // The weak link existed but the peer object is gone.
                return Err(VfsError::BrokenPipe);
            };
            {
                let mut target = peer.state.lock();
                if target.read_shutdown || target.peer_gone {
                    return Err(VfsError::BrokenPipe);
                }
                // Streams have no message-size atomicity requirement. A
                // request larger than the queue must make partial progress,
                // otherwise even an empty queue can never satisfy it.
                let count = bytes.len().min(STREAM_CAPACITY - target.stream.data.len());
                if count != 0 {
                    target.stream.data.extend(bytes[..count].iter().copied());
                    target.read_generation = target.read_generation.wrapping_add(1);
                    target.stream.produced = target.stream.produced.saturating_add(count as u64);
                    if !descriptors.is_empty() || credentials.is_some() || target.passcred {
                        let offset = target.stream.produced;
                        // With SO_PASSCRED the receiver wants credentials on
                        // every message, even when the sender did not pass
                        // SCM_CREDENTIALS explicitly.
                        let credentials = if credentials.is_none() && target.passcred {
                            Some(sender_credentials())
                        } else {
                            credentials
                        };
                        target.stream.barriers.push_back(Barrier {
                            offset,
                            descriptors: descriptors.to_vec(),
                            credentials,
                        });
                    }
                    drop(target);
                    peer.notify();
                    return Ok(count);
                }
            }
            if self.nonblocking(dontwait) {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_packet(
        &self,
        sender: *const UnixSocket,
        bytes: &[u8],
        descriptors: &[Arc<OpenFile>],
        credentials: Credentials,
        source: UnixAddress,
        sndbuf: usize,
        dontwait: bool,
    ) -> Result<(), VfsError> {
        if bytes.len() > sndbuf {
            return Err(VfsError::MessageTooLong);
        }
        let cost = bytes.len() + 32;
        loop {
            // Read before checking state: a change after this ends the wait.
            let seen = self.events();
            {
                let mut state = self.state.lock();
                if state
                    .peer
                    .as_ref()
                    .is_some_and(|peer| !core::ptr::eq(peer.as_ptr(), sender))
                {
                    return Err(VfsError::NotPermitted);
                }
                if state.read_shutdown || state.peer_gone {
                    return Err(VfsError::BrokenPipe);
                }
                // Linux unix_dgram_sendmsg(): a datagram receiver that is not
                // connected back to the sender accepts at most
                // max_dgram_qlen queued messages (unix_recvq_full()).
                let connected_back = state
                    .peer
                    .as_ref()
                    .is_some_and(|peer| core::ptr::eq(peer.as_ptr(), sender));
                let qlen_full = state.kind == SocketKind::Dgram
                    && !connected_back
                    && state.packets.len() > state.max_dgram_qlen;
                if state.kind == SocketKind::Dgram || state.kind == SocketKind::Seqpacket {
                    if !qlen_full
                        && (state.packets.is_empty()
                            || state.packet_bytes.saturating_add(cost) <= state.rcvbuf)
                    {
                        state.packet_bytes += cost;
                        let stamp_us = state
                            .sockopts
                            .contains_key(&SO_TIMESTAMP)
                            .then(crate::time::realtime_micros);
                        state.packets.push_back(Packet {
                            data: bytes.to_vec(),
                            source: source.clone(),
                            credentials,
                            descriptors: descriptors.to_vec(),
                            stamp_us,
                        });
                        state.read_generation = state.read_generation.wrapping_add(1);
                        drop(state);
                        self.notify();
                        return Ok(());
                    }
                } else {
                    return Err(VfsError::ProtocolType);
                }
            }
            if dontwait {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    /// Send a datagram to an explicitly named destination.
    pub fn send_to(
        self: &Arc<Self>,
        target: &Arc<UnixSocket>,
        bytes: &[u8],
        descriptors: &[Arc<OpenFile>],
        credentials: Option<Credentials>,
        dontwait: bool,
    ) -> Result<usize, VfsError> {
        if self.kind() != SocketKind::Dgram {
            return Err(VfsError::AlreadyConnected);
        }
        if target.kind() != SocketKind::Dgram {
            return Err(VfsError::ProtocolType);
        }
        let source = self
            .state
            .lock()
            .bound
            .clone()
            .unwrap_or(UnixAddress::Unnamed);
        let sndbuf = self.state.lock().sndbuf;
        target.enqueue_packet(
            Arc::as_ptr(self),
            bytes,
            descriptors,
            credentials.unwrap_or_else(sender_credentials),
            source,
            sndbuf,
            self.nonblocking(dontwait),
        )?;
        Ok(bytes.len())
    }

    /// Receive at most `max` bytes.  `peek` leaves the queue untouched.
    pub fn receive(&self, max: usize, peek: bool, dontwait: bool) -> Result<Received, VfsError> {
        match self.kind() {
            SocketKind::Stream => self.receive_stream(max, peek, dontwait),
            SocketKind::Dgram | SocketKind::Seqpacket => self.receive_packet(max, peek, dontwait),
        }
    }

    fn receive_stream(&self, max: usize, peek: bool, dontwait: bool) -> Result<Received, VfsError> {
        if max == 0 {
            return Ok(Received::default());
        }
        if self.state.lock().peer.is_none() {
            return Err(VfsError::NotConnected);
        }
        loop {
            // Read before checking state: a change after this ends the wait.
            let seen = self.events();
            {
                let mut state = self.state.lock();
                if state.read_shutdown {
                    return Ok(Received {
                        eof: true,
                        ..Received::default()
                    });
                }
                if !state.stream.data.is_empty() {
                    let mut count = max.min(state.stream.data.len());
                    if let Some(barrier) = state.stream.barriers.front() {
                        let boundary =
                            barrier.offset.saturating_sub(state.stream.consumed) as usize;
                        count = count.min(boundary.max(0));
                    }
                    let bytes: Vec<u8> = state.stream.data.iter().take(count).copied().collect();
                    let mut descriptors = Vec::new();
                    let mut credentials = None;
                    let barrier_ready = state.stream.barriers.front().is_some_and(|barrier| {
                        barrier.offset == state.stream.consumed + count as u64
                    });
                    if barrier_ready && peek {
                        if let Some(barrier) = state.stream.barriers.front() {
                            descriptors = barrier.descriptors.clone();
                            credentials = barrier.credentials;
                        }
                    } else if barrier_ready {
                        if let Some(barrier) = state.stream.barriers.pop_front() {
                            descriptors = barrier.descriptors;
                            credentials = barrier.credentials;
                        }
                    }
                    if !peek {
                        for _ in 0..count {
                            state.stream.data.pop_front();
                        }
                        state.stream.consumed = state.stream.consumed.saturating_add(count as u64);
                        // Like unix_write_space(), report progress even if the
                        // sender never stopped being writable. EPOLLET clients
                        // use this edge to recheck SIOCOUTQ after passing FDs.
                        let peer = state.peer.as_ref().and_then(Weak::upgrade);
                        drop(state);
                        if let Some(peer) = peer {
                            peer.write_generation.fetch_add(1, Ordering::Release);
                            peer.notify();
                        }
                    }
                    return Ok(Received {
                        bytes,
                        descriptors,
                        credentials,
                        ..Received::default()
                    });
                }
                if state.peer_write_closed || state.peer_gone {
                    return Ok(Received {
                        eof: true,
                        ..Received::default()
                    });
                }
            }
            if self.nonblocking(dontwait) {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    fn receive_packet(&self, max: usize, peek: bool, dontwait: bool) -> Result<Received, VfsError> {
        if self.kind() == SocketKind::Seqpacket && self.state.lock().peer.is_none() {
            return Err(VfsError::NotConnected);
        }
        loop {
            // Read before checking state: a change after this ends the wait.
            let seen = self.events();
            {
                let mut state = self.state.lock();
                if state.read_shutdown {
                    return Ok(Received {
                        eof: true,
                        ..Received::default()
                    });
                }
                if let Some(front) = state.packets.front() {
                    let full_len = front.data.len();
                    let count = max.min(full_len);
                    let bytes = front.data[..count].to_vec();
                    let truncated = count < full_len;
                    if peek {
                        return Ok(Received {
                            bytes,
                            descriptors: front.descriptors.clone(),
                            credentials: Some(front.credentials),
                            source: Some(front.source.clone()),
                            truncated,
                            full_len,
                            stamp_us: front.stamp_us,
                            ..Received::default()
                        });
                    }
                    let packet = state.packets.pop_front().unwrap();
                    state.packet_bytes = state.packet_bytes.saturating_sub(packet.data.len() + 32);
                    drop(state);
                    self.notify();
                    return Ok(Received {
                        bytes,
                        descriptors: packet.descriptors,
                        credentials: Some(packet.credentials),
                        source: Some(packet.source),
                        truncated,
                        full_len,
                        stamp_us: packet.stamp_us,
                        ..Received::default()
                    });
                }
                if state.kind == SocketKind::Seqpacket
                    && (state.peer_write_closed || state.peer_gone)
                {
                    return Ok(Received {
                        eof: true,
                        ..Received::default()
                    });
                }
            }
            if self.nonblocking(dontwait) {
                return Err(VfsError::WouldBlock);
            }
            if crate::signal::pending_for_current() {
                return Err(VfsError::Interrupted);
            }
            self.wait_change(seen);
        }
    }

    pub fn shutdown(&self, how: u32) -> Result<(), VfsError> {
        if how > 2 {
            return Err(VfsError::InvalidArgument);
        }
        let mut state = self.state.lock();
        if how == 0 || how == 2 {
            state.read_shutdown = true;
        }
        if how == 1 || how == 2 {
            state.write_shutdown = true;
        }
        let peer = if state.kind == SocketKind::Dgram {
            None
        } else {
            state.peer.as_ref().and_then(Weak::upgrade)
        };
        drop(state);
        self.notify();
        if let Some(peer) = peer {
            {
                let mut peer_state = peer.state.lock();
                if how == 0 || how == 2 {
                    peer_state.peer_read_closed = true;
                }
                if how == 1 || how == 2 {
                    peer_state.peer_write_closed = true;
                }
            }
            peer.notify();
        }
        Ok(())
    }

    pub fn peer_address(&self) -> Option<UnixAddress> {
        self.state.lock().peer_address.clone()
    }

    pub fn local_address(&self) -> UnixAddress {
        self.address.lock().clone().unwrap_or(UnixAddress::Unnamed)
    }

    pub fn peer_credentials(&self) -> Option<Credentials> {
        self.state.lock().peer_credentials
    }

    pub fn has_peer(&self) -> bool {
        self.state.lock().peer_credentials.is_some()
    }

    pub fn set_passcred(&self, enable: bool) -> Result<(), VfsError> {
        self.state.lock().passcred = enable;
        Ok(())
    }

    pub fn set_sockopt(&self, name: i32, value: i32) {
        self.state.lock().sockopts.insert(name, value);
    }

    /// Linux `sock_set_timestamp()`: SO_TIMESTAMP enables timeval stamps,
    /// SO_TIMESTAMPNS enables timespec stamps, 0 disables both.
    pub fn set_timestamping(&self, nanoseconds: bool, enable: bool) {
        let mut state = self.state.lock();
        state.sockopts.remove(&SO_TIMESTAMP);
        state.sockopts.remove(&SO_TIMESTAMPNS);
        if enable {
            state.sockopts.insert(SO_TIMESTAMP, 1);
            if nanoseconds {
                state.sockopts.insert(SO_TIMESTAMPNS, 1);
            }
        }
    }

    /// `None` when timestamps are off, `Some(true)` for timespec stamps.
    pub fn timestamping(&self) -> Option<bool> {
        let state = self.state.lock();
        state
            .sockopts
            .contains_key(&SO_TIMESTAMP)
            .then(|| state.sockopts.contains_key(&SO_TIMESTAMPNS))
    }

    pub fn sockopt(&self, name: i32) -> i32 {
        self.state.lock().sockopts.get(&name).copied().unwrap_or(0)
    }

    pub fn passcred(&self) -> bool {
        self.state.lock().passcred
    }

    pub fn set_buffer(&self, sndbuf: Option<usize>, rcvbuf: Option<usize>) {
        let mut state = self.state.lock();
        if let Some(size) = sndbuf {
            state.sndbuf = size.clamp(4096, 4 * 1024 * 1024);
        }
        if let Some(size) = rcvbuf {
            state.rcvbuf = size.clamp(4096, 4 * 1024 * 1024);
        }
    }

    pub fn buffers(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.sndbuf, state.rcvbuf)
    }

    pub fn take_error(&self) -> i32 {
        let mut state = self.state.lock();
        core::mem::take(&mut state.error)
    }

    pub fn pending_readable(&self) -> bool {
        let state = self.state.lock();
        if state.listening {
            return !state.pending.is_empty();
        }
        match state.kind {
            SocketKind::Stream => {
                !state.stream.data.is_empty()
                    || state.peer_write_closed
                    || state.peer_gone
                    || state.read_shutdown
            }
            SocketKind::Dgram | SocketKind::Seqpacket => {
                !state.packets.is_empty()
                    || (state.kind == SocketKind::Seqpacket
                        && (state.peer_write_closed || state.peer_gone))
                    || state.read_shutdown
            }
        }
    }

    pub fn pending_write_ready(&self) -> bool {
        let state = self.state.lock();
        if state.listening {
            return false;
        }
        if state.write_shutdown
            || state.peer_read_closed
            || state.peer_gone
            || matches!(state.kind, SocketKind::Stream | SocketKind::Seqpacket)
                && state.peer.is_none()
        {
            return false;
        }
        if state.kind != SocketKind::Stream {
            return true;
        }
        let peer = state.peer.as_ref().and_then(Weak::upgrade);
        // If the peer is closed meanwhile, this is its last reference, and
        // dropping it locks our state.
        drop(state);
        peer.is_some_and(|peer| {
            let state = peer.state.lock();
            !state.read_shutdown && !state.peer_gone && state.stream.data.len() < STREAM_CAPACITY
        })
    }

    fn readable_bytes(&self) -> usize {
        let state = self.state.lock();
        match state.kind {
            SocketKind::Stream => state.pending_bytes(),
            SocketKind::Dgram | SocketKind::Seqpacket => {
                state.packets.front().map_or(0, |packet| packet.data.len())
            }
        }
    }
}

#[derive(Default)]
pub struct Received {
    pub bytes: Vec<u8>,
    pub descriptors: Vec<Arc<OpenFile>>,
    pub credentials: Option<Credentials>,
    pub source: Option<UnixAddress>,
    pub truncated: bool,
    pub full_len: usize,
    pub eof: bool,
    /// Arrival time for SCM_TIMESTAMP{,NS}, in microseconds of CLOCK_REALTIME.
    pub stamp_us: Option<u64>,
}

impl Inode for UnixSocket {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(self.ino, InodeKind::Socket, 0o777, 0);
        (stat.uid, stat.gid) = self.inode_owner;
        Ok(stat)
    }

    fn read_at(&self, _offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        let received = self.receive(buf.len(), false, false)?;
        if received.eof {
            return Ok(0);
        }
        let count = received.bytes.len().min(buf.len());
        buf[..count].copy_from_slice(&received.bytes[..count]);
        Ok(count)
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        // The inode API has no Arc<Self>; connected sends do not need one
        // because packet queues belong to the peer and stream sends look the
        // peer up through the weak link.
        self.send(buf, &[], None, false)
    }

    fn read_iter(
        &self,
        _offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        let portion = message::portion(self.kind() == SocketKind::Stream, length);
        Some((|| {
            let bytes = self.receive(portion, false, false)?.bytes;
            let bytes = &bytes[..bytes.len().min(length)];
            message::store(to, 0, bytes).map(|()| bytes.len())
        })())
    }

    fn write_iter(
        &self,
        _offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        Some(message::send(
            self.boundary(),
            from,
            length,
            0,
            |bytes, _| self.send(bytes, &[], None, false),
        ))
    }

    fn poll_sources(&self, sources: &mut crate::ipc::pollwait::PollSources) {
        sources.object(self as *const Self);
    }

    fn poll(&self) -> u32 {
        let mut events = 0;
        if self.pending_readable() {
            events |= POLLIN;
        }
        if self.pending_write_ready() {
            events |= POLLOUT;
        }
        let state = self.state.lock();
        if state.error != 0 {
            events |= POLLERR;
        }
        if state.peer_gone {
            // A read returns at once: with what is left, then the end.
            events |= POLLHUP | POLLRDHUP | POLLIN;
        } else if state.peer_write_closed {
            events |= POLLRDHUP | POLLIN;
        }
        events
    }

    fn poll_read_generation(&self) -> u64 {
        self.state.lock().read_generation
    }

    fn poll_write_generation(&self) -> u64 {
        self.write_generation.load(Ordering::Acquire)
    }

    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        const SIOCOUTQ: u64 = 0x5411;
        const FIONREAD: u64 = 0x541B;
        let bytes = match cmd {
            FIONREAD => self.readable_bytes(),
            SIOCOUTQ if self.kind() == SocketKind::Stream => {
                // Streams charge queued bytes directly to the peer's receive
                // buffer. Never hold both endpoints' locks at once.
                let peer = self.state.lock().peer.as_ref().and_then(Weak::upgrade);
                peer.map_or(0, |peer| peer.state.lock().pending_bytes())
            }
            _ => return Err(VfsError::InvalidArgument),
        };
        crate::user::uaccess::write_value(arg, &(bytes as i32))?;
        Ok(0)
    }

    fn set_nonblock(&self, nonblock: bool) -> Result<(), VfsError> {
        self.set_nonblock(nonblock);
        Ok(())
    }
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        let bound = self.state.lock().bound.clone();
        // A datagram connect selects a destination. Closing one sender
        // must not hang up the receiver for all other senders.
        let peer = self.state.lock().peer.clone();
        if self.kind() != SocketKind::Dgram
            && let Some(peer) = peer.and_then(|weak| weak.upgrade())
        {
            {
                let mut state = peer.state.lock();
                state.peer_gone = true;
                state.peer_write_closed = true;
                state.peer_read_closed = true;
            }
            // The peer's blocked reader sees EOF, its writer EPIPE.
            peer.notify();
        }
        if let Some(address) = bound {
            unregister(&address, self.ino);
        }
    }
}

struct RegistryEntry {
    ino: u64,
    socket: Weak<UnixSocket>,
}

struct Registry {
    paths: BTreeMap<String, RegistryEntry>,
    abstract_names: BTreeMap<Vec<u8>, RegistryEntry>,
    next_autobind: u64,
}

impl Registry {
    const fn new() -> Self {
        Self {
            paths: BTreeMap::new(),
            abstract_names: BTreeMap::new(),
            next_autobind: 1,
        }
    }
}

static REGISTRY: SpinLock<Registry> = SpinLock::new(Registry::new());

fn register(socket: &Arc<UnixSocket>, address: &UnixAddress) -> Result<(), VfsError> {
    let mut registry = REGISTRY.lock();
    registry
        .paths
        .retain(|_, entry| entry.socket.strong_count() != 0);
    registry
        .abstract_names
        .retain(|_, entry| entry.socket.strong_count() != 0);
    let entry = RegistryEntry {
        ino: socket.ino,
        socket: Arc::downgrade(socket),
    };
    match address {
        UnixAddress::Unnamed => Ok(()),
        UnixAddress::Pathname(path) => {
            if registry.paths.contains_key(path) {
                return Err(VfsError::AddressInUse);
            }
            registry.paths.insert(path.clone(), entry);
            Ok(())
        }
        UnixAddress::Abstract(name) => {
            if registry.abstract_names.contains_key(name) {
                return Err(VfsError::AddressInUse);
            }
            registry.abstract_names.insert(name.clone(), entry);
            Ok(())
        }
    }
}

fn unregister(address: &UnixAddress, ino: u64) {
    let mut registry = REGISTRY.lock();
    match address {
        UnixAddress::Unnamed => {}
        UnixAddress::Pathname(path) => {
            if registry
                .paths
                .get(path)
                .is_some_and(|entry| entry.ino == ino)
            {
                registry.paths.remove(path);
            }
        }
        UnixAddress::Abstract(name) => {
            if registry
                .abstract_names
                .get(name)
                .is_some_and(|entry| entry.ino == ino)
            {
                registry.abstract_names.remove(name);
            }
        }
    }
}

fn autobind(socket: &Arc<UnixSocket>) -> Result<UnixAddress, VfsError> {
    let mut registry = REGISTRY.lock();
    for _ in 0..(1 << 20) {
        let value = registry.next_autobind;
        registry.next_autobind = registry.next_autobind.wrapping_add(1).max(1);
        let name = format!("{:05x}", value & 0xf_ffff).into_bytes();
        if !registry.abstract_names.contains_key(&name) {
            registry.abstract_names.insert(
                name.clone(),
                RegistryEntry {
                    ino: socket.ino,
                    socket: Arc::downgrade(socket),
                },
            );
            return Ok(UnixAddress::Abstract(name));
        }
    }
    Err(VfsError::AddressNotAvailable)
}

pub fn lookup(address: &UnixAddress) -> Result<Arc<UnixSocket>, VfsError> {
    // `unix_find_bsd`: talking to a socket takes write permission on it.
    if let UnixAddress::Pathname(path) = address {
        let (inode, _) = vfs::lookup_abs(path, true)?;
        vfs::permission::permission(&*inode, vfs::permission::MAY_WRITE)?;
        if inode.metadata()?.kind != InodeKind::Socket {
            return Err(VfsError::ConnectionRefused);
        }
    }
    let socket = {
        let registry = REGISTRY.lock();
        match address {
            UnixAddress::Unnamed => return Err(VfsError::ConnectionRefused),
            UnixAddress::Pathname(path) => registry
                .paths
                .get(path)
                .and_then(|entry| entry.socket.upgrade()),
            UnixAddress::Abstract(name) => registry
                .abstract_names
                .get(name)
                .and_then(|entry| entry.socket.upgrade()),
        }
    };
    socket.ok_or(match address {
        UnixAddress::Pathname(_) => VfsError::NotFound,
        _ => VfsError::ConnectionRefused,
    })
}

/// Remove a pathname socket binding for `unlink(2)`.
pub fn unbind_path(path: &str) -> bool {
    let mut registry = REGISTRY.lock();
    registry.paths.remove(path).is_some()
}

/// Metadata for `stat` on a bound pathname socket.
pub fn path_metadata(path: &str) -> Option<Stat> {
    let socket = {
        let registry = REGISTRY.lock();
        registry
            .paths
            .get(path)
            .and_then(|entry| entry.socket.upgrade())
    }?;
    socket.metadata().ok()
}

pub fn is_bound_path(path: &str) -> bool {
    let registry = REGISTRY.lock();
    registry.paths.contains_key(path)
}

pub fn open_file(socket: Arc<UnixSocket>, flags: u32) -> Arc<OpenFile> {
    let name = format!("socket:[{}]", socket.metadata().map(|s| s.ino).unwrap_or(0));
    Arc::new(OpenFile::new(socket, name, flags).in_socket_namespace())
}

pub fn ino_of(socket: &UnixSocket) -> u64 {
    socket.ino
}

#[cfg(feature = "boot-self-test")]
pub(crate) fn datagram_release_test() {
    let receiver = UnixSocket::new(SocketKind::Dgram, true);
    for _ in 0..2 {
        let sender = UnixSocket::new(SocketKind::Dgram, true);
        sender.connect(&receiver, UnixAddress::Unnamed).unwrap();
        assert_eq!(sender.send(b"log", &[], None, true).unwrap(), 3);
        sender.shutdown(2).unwrap();
        drop(sender);
        assert_eq!(receiver.receive(16, false, true).unwrap().bytes, b"log");
        assert_eq!(receiver.poll() & (POLLHUP | POLLRDHUP), 0);
    }
    receiver.shutdown(0).unwrap();
    let sender = UnixSocket::new(SocketKind::Dgram, true);
    assert!(matches!(
        sender.send_to(&receiver, b"log", &[], None, true),
        Err(VfsError::BrokenPipe)
    ));
}

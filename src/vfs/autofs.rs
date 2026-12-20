/*
 *
 *       src/vfs/autofs.rs
 *       Linux autofs4 filesystem and /dev/autofs control device
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Minimal clean-room implementation matching Linux `fs/autofs/` and
//! `include/uapi/linux/{auto_fs.h,auto_dev-ioctl.h}`:
//!
//! - `/dev/autofs` (misc char device 10:235, published at `/sys/class/misc/autofs`)
//!   handles the `AUTOFS_DEV_IOCTL_*` control plane.
//! - `autofs` / `autofs4` superblocks track protocol version (5.6), daemon
//!   pipe, pgrp, timeout, indirect/direct/offset mode, and pending
//!   `wait_queue_token` requests notified via 304-byte `autofs_v5_packet` writes.

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::{
    OpenFile, abi,
    inode::{CacheMode, DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
};
use crate::{
    sched::{self, WaitQueueHead, WaitResult},
    sync::SpinLock,
    user::uaccess,
};

pub const AUTOFS_SUPER_MAGIC: u64 = 0x0187;
pub const AUTOFS_DEV_MAJOR: u64 = 10;
pub const AUTOFS_DEV_MINOR: u64 = 235;
pub const AUTOFS_DEV_RDEV: u64 = abi::makedev(AUTOFS_DEV_MAJOR, AUTOFS_DEV_MINOR);

const AUTOFS_DEV_IOCTL_VERSION_MAJOR: u32 = 1;
const AUTOFS_DEV_IOCTL_VERSION_MINOR: u32 = 1;
const AUTOFS_DEV_IOCTL_SIZE: usize = 24;

const AUTOFS_PROTO_VERSION: u32 = 5;
const AUTOFS_PROTO_SUBVERSION: u32 = 6;
const AUTOFS_MIN_PROTO_VERSION: u32 = 3;
const AUTOFS_MAX_PROTO_VERSION: u32 = 5;

const AUTOFS_IOCTL_TYPE: u64 = 0x93;

const AUTOFS_IOC_READY_CMD: u64 = 0x60;
const AUTOFS_IOC_FAIL_CMD: u64 = 0x61;
const AUTOFS_IOC_CATATONIC_CMD: u64 = 0x62;
const AUTOFS_IOC_PROTOVER_CMD: u64 = 0x63;
const AUTOFS_IOC_SETTIMEOUT_CMD: u64 = 0x64;
const AUTOFS_IOC_EXPIRE_MULTI_CMD: u64 = 0x67;
const AUTOFS_IOC_PROTOSUBVER_CMD: u64 = 0x68;
const AUTOFS_IOC_ASKUMOUNT_CMD: u64 = 0x70;

const AUTOFS_DEV_IOCTL_VERSION_CMD: u64 = 0x71;
const AUTOFS_DEV_IOCTL_PROTOVER_CMD: u64 = 0x72;
const AUTOFS_DEV_IOCTL_PROTOSUBVER_CMD: u64 = 0x73;
const AUTOFS_DEV_IOCTL_OPENMOUNT_CMD: u64 = 0x74;
const AUTOFS_DEV_IOCTL_CLOSEMOUNT_CMD: u64 = 0x75;
const AUTOFS_DEV_IOCTL_READY_CMD: u64 = 0x76;
const AUTOFS_DEV_IOCTL_FAIL_CMD: u64 = 0x77;
const AUTOFS_DEV_IOCTL_SETPIPEFD_CMD: u64 = 0x78;
const AUTOFS_DEV_IOCTL_CATATONIC_CMD: u64 = 0x79;
const AUTOFS_DEV_IOCTL_TIMEOUT_CMD: u64 = 0x7a;
const AUTOFS_DEV_IOCTL_REQUESTER_CMD: u64 = 0x7b;
const AUTOFS_DEV_IOCTL_EXPIRE_CMD: u64 = 0x7c;
const AUTOFS_DEV_IOCTL_ASKUMOUNT_CMD: u64 = 0x7d;
const AUTOFS_DEV_IOCTL_ISMOUNTPOINT_CMD: u64 = 0x7e;

const AUTOFS_TYPE_ANY: u32 = 0;
const AUTOFS_TYPE_INDIRECT: u32 = 1;
const AUTOFS_TYPE_DIRECT: u32 = 2;
const AUTOFS_TYPE_OFFSET: u32 = 4;

const AUTOFS_PTYPE_MISSING_INDIRECT: i32 = 3;
const AUTOFS_V5_PACKET_SIZE: usize = 304;
const NAME_MAX: usize = 255;

static NEXT_INO: AtomicU64 = AtomicU64::new(2);
static NEXT_DEVID: AtomicU64 = AtomicU64::new(1);

struct WaitEntry {
    wait: WaitQueueHead,
    done: AtomicBool,
    status: SpinLock<i32>,
}

impl WaitEntry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            wait: WaitQueueHead::new(),
            done: AtomicBool::new(false),
            status: SpinLock::new(0),
        })
    }

    fn complete(&self, status: i32) {
        *self.status.lock() = status;
        self.done.store(true, Ordering::Release);
        self.wait.wake_all();
    }
}

pub struct AutofsFs {
    devid: u64,
    pipe: SpinLock<Option<Arc<OpenFile>>>,
    pgrp: AtomicU32,
    proto_ver: AtomicU32,
    proto_subver: AtomicU32,
    kind: AtomicU32,
    catatonic: AtomicBool,
    timeout_secs: AtomicU64,
    uid: AtomicU32,
    gid: AtomicU32,
    mode: AtomicU32,
    last_uid: AtomicU32,
    last_gid: AtomicU32,
    next_token: AtomicU32,
    waiters: SpinLock<BTreeMap<u32, Arc<WaitEntry>>>,
    root: Arc<AutofsDir>,
}

impl AutofsFs {
    fn new(
        pipe: Option<Arc<OpenFile>>,
        pgrp: u32,
        kind: u32,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> Arc<Self> {
        let devid = NEXT_DEVID.fetch_add(1, Ordering::Relaxed);
        let root_ino = 1;
        let root = Arc::new(AutofsDir {
            ino: root_ino,
            fs: SpinLock::new(alloc::sync::Weak::new()),
            uid,
            gid,
            mode,
            entries: SpinLock::new(BTreeMap::new()),
        });
        let fs = Arc::new(Self {
            devid,
            pipe: SpinLock::new(pipe),
            pgrp: AtomicU32::new(pgrp),
            proto_ver: AtomicU32::new(AUTOFS_PROTO_VERSION),
            proto_subver: AtomicU32::new(AUTOFS_PROTO_SUBVERSION),
            kind: AtomicU32::new(kind),
            catatonic: AtomicBool::new(false),
            timeout_secs: AtomicU64::new(300),
            uid: AtomicU32::new(uid),
            gid: AtomicU32::new(gid),
            mode: AtomicU32::new(mode),
            last_uid: AtomicU32::new(0),
            last_gid: AtomicU32::new(0),
            next_token: AtomicU32::new(1),
            waiters: SpinLock::new(BTreeMap::new()),
            root: root.clone(),
        });
        *root.fs.lock() = Arc::downgrade(&fs);
        fs
    }

    fn is_daemon_pgrp(&self) -> bool {
        let pgrp = self.pgrp.load(Ordering::Acquire);
        pgrp != 0 && sched::current().is_some_and(|t| t.stats().pgid == u64::from(pgrp))
    }

    fn set_catatonic(&self) {
        self.catatonic.store(true, Ordering::Release);
        let _ = self.pipe.lock().take();
        let waiters: Vec<Arc<WaitEntry>> = self.waiters.lock().values().cloned().collect();
        self.waiters.lock().clear();
        for w in waiters {
            w.complete(-(abi::ENOENT as i32));
        }
    }

    fn finish_wait(&self, token: u32, status: i32) -> Result<(), VfsError> {
        let entry = self.waiters.lock().remove(&token);
        if let Some(waiter) = entry {
            waiter.complete(status);
            Ok(())
        } else {
            Err(VfsError::NotFound)
        }
    }

    fn notify_missing(&self, name: &str) -> Result<(), VfsError> {
        if self.catatonic.load(Ordering::Acquire) || self.is_daemon_pgrp() {
            return Err(VfsError::NotFound);
        }
        let Some(pipe) = self.pipe.lock().clone() else {
            return Err(VfsError::NotFound);
        };
        if name.len() > NAME_MAX {
            return Err(VfsError::NameTooLong);
        }
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let waiter = WaitEntry::new();
        self.waiters.lock().insert(token, waiter.clone());
        let (uid, gid, pid, tgid) = sched::current().map_or((0, 0, 0, 0), |t| {
            let c = t.credentials();
            let s = t.stats();
            (c.uid, c.gid, s.ltid as u32, s.tgid as u32)
        });
        self.last_uid.store(uid, Ordering::Release);
        self.last_gid.store(gid, Ordering::Release);
        let mut pkt = [0u8; AUTOFS_V5_PACKET_SIZE];
        pkt[0..4].copy_from_slice(&(self.proto_ver.load(Ordering::Acquire) as i32).to_le_bytes());
        pkt[4..8].copy_from_slice(&AUTOFS_PTYPE_MISSING_INDIRECT.to_le_bytes());
        pkt[8..12].copy_from_slice(&token.to_le_bytes());
        pkt[12..16].copy_from_slice(&(self.devid as u32).to_le_bytes());
        pkt[16..24].copy_from_slice(&self.root.ino.to_le_bytes());
        pkt[24..28].copy_from_slice(&uid.to_le_bytes());
        pkt[28..32].copy_from_slice(&gid.to_le_bytes());
        pkt[32..36].copy_from_slice(&pid.to_le_bytes());
        pkt[36..40].copy_from_slice(&tgid.to_le_bytes());
        pkt[40..44].copy_from_slice(&(name.len() as u32).to_le_bytes());
        pkt[44..44 + name.len()].copy_from_slice(name.as_bytes());
        if let Err(err) = pipe.write(&pkt) {
            self.waiters.lock().remove(&token);
            return Err(err);
        }
        let res = waiter
            .wait
            .wait_interruptible(|| waiter.done.load(Ordering::Acquire));
        if res == WaitResult::Interrupted {
            self.waiters.lock().remove(&token);
            return Err(VfsError::Interrupted);
        }
        let status = *waiter.status.lock();
        if status == 0 {
            Ok(())
        } else {
            Err(VfsError::NotFound)
        }
    }

    fn set_pipe_fd(&self, fd: i32) -> Result<(), VfsError> {
        if fd < 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        let entry = super::current_fd_table()
            .lock()
            .get(fd as usize)
            .ok_or(VfsError::BadFileDescriptor)?;
        if !entry.file.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        *self.pipe.lock() = Some(entry.file);
        self.catatonic.store(false, Ordering::Release);
        Ok(())
    }

    fn has_submounts(&self, mount_point: &str) -> bool {
        let prefix = if mount_point == "/" {
            String::from("/")
        } else {
            alloc::format!("{}/", mount_point.trim_end_matches('/'))
        };
        super::list_mounts()
            .iter()
            .any(|m| m.mount_point != mount_point && m.mount_point.starts_with(&prefix))
    }
}

impl FileSystem for AutofsFs {
    fn fs_type(&self) -> &'static str {
        "autofs"
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        self.root.clone()
    }

    fn statfs(&self) -> Result<StatFs, VfsError> {
        Ok(StatFs {
            magic: AUTOFS_SUPER_MAGIC,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_files: 0,
            free_files: 0,
            max_name_len: NAME_MAX as u64,
        })
    }

    fn cache_mode(&self) -> CacheMode {
        CacheMode::Revalidate
    }

    fn super_options(&self) -> String {
        let mode = match self.kind.load(Ordering::Acquire) {
            AUTOFS_TYPE_DIRECT => "direct",
            AUTOFS_TYPE_OFFSET => "offset",
            _ => "indirect",
        };
        alloc::format!(
            "pgrp={},timeout={},minproto={},maxproto={},{}",
            self.pgrp.load(Ordering::Acquire),
            self.timeout_secs.load(Ordering::Acquire),
            AUTOFS_MIN_PROTO_VERSION,
            AUTOFS_MAX_PROTO_VERSION,
            mode
        )
    }
}

struct AutofsDir {
    ino: u64,
    fs: SpinLock<alloc::sync::Weak<AutofsFs>>,
    uid: u32,
    gid: u32,
    mode: u32,
    entries: SpinLock<BTreeMap<String, Arc<dyn Inode>>>,
}

impl AutofsDir {
    fn fs(&self) -> Option<Arc<AutofsFs>> {
        self.fs.lock().upgrade()
    }
}

struct AutofsSymlink {
    ino: u64,
    uid: u32,
    gid: u32,
    target: String,
}

impl Inode for AutofsSymlink {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(
            self.ino,
            InodeKind::Symlink,
            0o777,
            self.target.len() as u64,
        );
        s.uid = self.uid;
        s.gid = self.gid;
        Ok(s)
    }

    fn readlink(&self) -> Result<String, VfsError> {
        Ok(self.target.clone())
    }
}

impl Inode for AutofsDir {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(self.ino, InodeKind::Directory, self.mode, 0);
        s.uid = self.uid;
        s.gid = self.gid;
        s.nlink = 2;
        Ok(s)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if let Some(node) = self.entries.lock().get(name).cloned() {
            return Ok(node);
        }
        let fs = self.fs().ok_or(VfsError::NotFound)?;
        if fs.kind.load(Ordering::Acquire) == AUTOFS_TYPE_INDIRECT {
            fs.notify_missing(name)?;
            if let Some(node) = self.entries.lock().get(name).cloned() {
                return Ok(node);
            }
        }
        Err(VfsError::NotFound)
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        let mut out = Vec::new();
        out.push(DirEntry {
            ino: self.ino,
            name: String::from("."),
            kind: InodeKind::Directory,
        });
        out.push(DirEntry {
            ino: self.ino,
            name: String::from(".."),
            kind: InodeKind::Directory,
        });
        let snapshot: Vec<(String, Arc<dyn Inode>)> = self
            .entries
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (name, node) in snapshot {
            if let Ok(meta) = node.metadata() {
                out.push(DirEntry {
                    ino: meta.ino,
                    name,
                    kind: meta.kind,
                });
            }
        }
        Ok(out)
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(VfsError::InvalidArgument);
        }
        let mut entries = self.entries.lock();
        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let fs_weak = self.fs.lock().clone();
        let (uid, gid) = sched::current().map_or((0, 0), |t| {
            let c = t.credentials();
            (c.fsuid, c.fsgid)
        });
        let dir = Arc::new(AutofsDir {
            ino: NEXT_INO.fetch_add(1, Ordering::Relaxed),
            fs: SpinLock::new(fs_weak),
            uid,
            gid,
            mode: mode & 0o7777,
            entries: SpinLock::new(BTreeMap::new()),
        });
        entries.insert(name.to_string(), dir.clone());
        Ok(dir)
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(VfsError::InvalidArgument);
        }
        let mut entries = self.entries.lock();
        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let (uid, gid) = sched::current().map_or((0, 0), |t| {
            let c = t.credentials();
            (c.fsuid, c.fsgid)
        });
        let node = Arc::new(AutofsSymlink {
            ino: NEXT_INO.fetch_add(1, Ordering::Relaxed),
            uid,
            gid,
            target: target.to_string(),
        });
        entries.insert(name.to_string(), node.clone());
        Ok(node)
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        let mut entries = self.entries.lock();
        let Some(node) = entries.get(name).cloned() else {
            return Err(VfsError::NotFound);
        };
        if node.metadata()?.kind != InodeKind::Directory {
            return Err(VfsError::NotADirectory);
        }
        if let Some(dir) = (&*node as &dyn core::any::Any).downcast_ref::<AutofsDir>()
            && !dir.entries.lock().is_empty()
        {
            return Err(VfsError::NotEmpty);
        }
        entries.remove(name);
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        let mut entries = self.entries.lock();
        let Some(node) = entries.get(name).cloned() else {
            return Err(VfsError::NotFound);
        };
        if node.metadata()?.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        entries.remove(name);
        Ok(())
    }

    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        let ioc_type = (cmd >> 8) & 0xff;
        let ioc_nr = cmd & 0xff;
        if ioc_type != AUTOFS_IOCTL_TYPE {
            return Err(VfsError::NotATty);
        }
        let fs = self.fs().ok_or(VfsError::NoDevice)?;
        match ioc_nr {
            AUTOFS_IOC_READY_CMD => {
                fs.finish_wait(arg as u32, 0)?;
                Ok(0)
            }
            AUTOFS_IOC_FAIL_CMD => {
                fs.finish_wait(arg as u32, -(abi::ENOENT as i32))?;
                Ok(0)
            }
            AUTOFS_IOC_CATATONIC_CMD => {
                if !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN) {
                    return Err(VfsError::NotPermitted);
                }
                fs.set_catatonic();
                Ok(0)
            }
            AUTOFS_IOC_PROTOVER_CMD => {
                let ver = fs.proto_ver.load(Ordering::Acquire) as i32;
                uaccess::write_value(arg, &ver)?;
                Ok(0)
            }
            AUTOFS_IOC_PROTOSUBVER_CMD => {
                let sub = fs.proto_subver.load(Ordering::Acquire) as i32;
                uaccess::write_value(arg, &sub)?;
                Ok(0)
            }
            AUTOFS_IOC_SETTIMEOUT_CMD => {
                if !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN) {
                    return Err(VfsError::NotPermitted);
                }
                let next: u64 = uaccess::read_value(arg)?;
                let prev = fs.timeout_secs.swap(next, Ordering::AcqRel);
                uaccess::write_value(arg, &prev)?;
                Ok(0)
            }
            AUTOFS_IOC_EXPIRE_MULTI_CMD => Err(VfsError::WouldBlock),
            AUTOFS_IOC_ASKUMOUNT_CMD => {
                let may_umount = i32::from(
                    !super::list_mounts()
                        .iter()
                        .any(|m| m.fs_type == "autofs" && fs.has_submounts(&m.mount_point)),
                );
                uaccess::write_value(arg, &may_umount)?;
                Ok(0)
            }
            _ => Err(VfsError::NotATty),
        }
    }
}

/// Mount an `autofs` / `autofs4` superblock from comma-separated mount options.
pub fn mount_from_options(data: &str) -> Result<Arc<AutofsFs>, VfsError> {
    let mut fd: Option<i32> = None;
    let mut pgrp: u32 = 0;
    let mut minproto: u32 = AUTOFS_MIN_PROTO_VERSION;
    let mut maxproto: u32 = AUTOFS_MAX_PROTO_VERSION;
    let mut kind: u32 = AUTOFS_TYPE_INDIRECT;
    let mut uid: u32 = 0;
    let mut gid: u32 = 0;
    let mut mode: u32 = 0o755;

    for opt in data.split(',').filter(|s| !s.is_empty()) {
        if let Some(v) = opt.strip_prefix("fd=") {
            fd = Some(v.parse::<i32>().map_err(|_| VfsError::InvalidArgument)?);
        } else if let Some(v) = opt.strip_prefix("pgrp=") {
            pgrp = v.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(v) = opt.strip_prefix("minproto=") {
            minproto = v.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(v) = opt.strip_prefix("maxproto=") {
            maxproto = v.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(v) = opt.strip_prefix("uid=") {
            uid = v.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(v) = opt.strip_prefix("gid=") {
            gid = v.parse::<u32>().map_err(|_| VfsError::InvalidArgument)?;
        } else if let Some(v) = opt.strip_prefix("mode=") {
            mode = u32::from_str_radix(v, 8).map_err(|_| VfsError::InvalidArgument)? & 0o7777;
        } else if opt == "indirect" {
            kind = AUTOFS_TYPE_INDIRECT;
        } else if opt == "direct" {
            kind = AUTOFS_TYPE_DIRECT;
        } else if opt == "offset" {
            kind = AUTOFS_TYPE_OFFSET;
        } else if opt.starts_with("pipe_ino=") || opt == "strictexpire" || opt == "ignore" {
            // Accepted for compatibility with systemd/autofs mount strings.
        }
    }

    if minproto > AUTOFS_MAX_PROTO_VERSION
        || maxproto < AUTOFS_MIN_PROTO_VERSION
        || minproto > maxproto
    {
        return Err(VfsError::InvalidArgument);
    }
    let pipe = if let Some(pipe_fd) = fd {
        if pipe_fd < 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        let entry = super::current_fd_table()
            .lock()
            .get(pipe_fd as usize)
            .ok_or(VfsError::BadFileDescriptor)?;
        if !entry.file.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        Some(entry.file)
    } else {
        None
    };

    Ok(AutofsFs::new(pipe, pgrp, kind, uid, gid, mode))
}

fn autofs_fs_from_fd(fd: i32) -> Result<Arc<AutofsFs>, VfsError> {
    if fd < 0 {
        return Err(VfsError::BadFileDescriptor);
    }
    let entry = super::current_fd_table()
        .lock()
        .get(fd as usize)
        .ok_or(VfsError::BadFileDescriptor)?;
    let dir = (&*entry.file.inode as &dyn core::any::Any)
        .downcast_ref::<AutofsDir>()
        .ok_or(VfsError::InvalidArgument)?;
    dir.fs().ok_or(VfsError::NoDevice)
}

fn autofs_mount_at(path: &str) -> Result<(super::MountEntry, Arc<AutofsFs>), VfsError> {
    let (mount, _rel) = super::find_mount(path)?;
    let root = mount.fs.root_inode();
    let dir = (&*root as &dyn core::any::Any)
        .downcast_ref::<AutofsDir>()
        .ok_or(VfsError::InvalidArgument)?;
    let afs = dir.fs().ok_or(VfsError::NoDevice)?;
    Ok((mount, afs))
}

fn read_dev_ioctl_path(arg: u64, size: usize) -> Result<String, VfsError> {
    if size <= AUTOFS_DEV_IOCTL_SIZE {
        return Ok(String::new());
    }
    let path_len = size - AUTOFS_DEV_IOCTL_SIZE;
    if path_len > 4096 {
        return Err(VfsError::InvalidArgument);
    }
    let bytes = uaccess::read_vec(arg + AUTOFS_DEV_IOCTL_SIZE as u64, path_len, 4096)?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    core::str::from_utf8(&bytes[..end])
        .map(String::from)
        .map_err(|_| VfsError::InvalidArgument)
}

pub struct AutofsDevInode;

impl Inode for AutofsDevInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut s = Stat::simple(235, InodeKind::CharDevice, 0o644, 0);
        s.rdev = AUTOFS_DEV_RDEV;
        Ok(s)
    }

    fn ioctl(&self, cmd: u64, arg: u64) -> Result<u64, VfsError> {
        let ioc_type = (cmd >> 8) & 0xff;
        let ioc_nr = cmd & 0xff;
        if ioc_type != AUTOFS_IOCTL_TYPE {
            return Err(VfsError::NotATty);
        }
        let mut hdr = uaccess::read_vec(arg, AUTOFS_DEV_IOCTL_SIZE, AUTOFS_DEV_IOCTL_SIZE)?;
        let r32 = |o: usize| u32::from_le_bytes(hdr[o..o + 4].try_into().unwrap());
        let w32 =
            |buf: &mut [u8], o: usize, v: u32| buf[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let w64 =
            |buf: &mut [u8], o: usize, v: u64| buf[o..o + 8].copy_from_slice(&v.to_le_bytes());
        let size = r32(8) as usize;
        if size < AUTOFS_DEV_IOCTL_SIZE {
            return Err(VfsError::InvalidArgument);
        }
        let ioctlfd = r32(12) as i32;
        if ioc_nr != AUTOFS_DEV_IOCTL_VERSION_CMD
            && ioc_nr != AUTOFS_DEV_IOCTL_ISMOUNTPOINT_CMD
            && !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN)
        {
            return Err(VfsError::NotPermitted);
        }
        match ioc_nr {
            AUTOFS_DEV_IOCTL_VERSION_CMD => {
                w32(&mut hdr, 0, AUTOFS_DEV_IOCTL_VERSION_MAJOR);
                w32(&mut hdr, 4, AUTOFS_DEV_IOCTL_VERSION_MINOR);
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_PROTOVER_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                w32(&mut hdr, 16, fs.proto_ver.load(Ordering::Acquire));
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_PROTOSUBVER_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                w32(&mut hdr, 16, fs.proto_subver.load(Ordering::Acquire));
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_OPENMOUNT_CMD => {
                let path = read_dev_ioctl_path(arg, size)?;
                let (_mount, fs) = autofs_mount_at(&path)?;
                let file = Arc::new(OpenFile::new(fs.root.clone(), path, abi::O_RDONLY));
                let fd = super::current_fd_table().lock().alloc_fd(
                    0,
                    super::FdEntry {
                        file,
                        cloexec: true,
                    },
                )?;
                w32(&mut hdr, 12, fd as u32);
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_CLOSEMOUNT_CMD => {
                if ioctlfd < 0 {
                    return Err(VfsError::BadFileDescriptor);
                }
                super::current_fd_table()
                    .lock()
                    .close(ioctlfd as usize)
                    .map_err(|_| VfsError::BadFileDescriptor)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_READY_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                let token = r32(16);
                fs.finish_wait(token, 0)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_FAIL_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                let token = r32(16);
                let status = r32(20) as i32;
                let err = if status == 0 {
                    -(abi::ENOENT as i32)
                } else {
                    status
                };
                fs.finish_wait(token, err)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_SETPIPEFD_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                let pipefd = r32(16) as i32;
                fs.set_pipe_fd(pipefd)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_CATATONIC_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                fs.set_catatonic();
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_TIMEOUT_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                let next = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
                let prev = fs.timeout_secs.swap(next, Ordering::AcqRel);
                w64(&mut hdr, 16, prev);
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_REQUESTER_CMD => {
                let path = read_dev_ioctl_path(arg, size)?;
                let (_mount, fs) = autofs_mount_at(&path)?;
                w32(&mut hdr, 16, fs.last_uid.load(Ordering::Acquire));
                w32(&mut hdr, 20, fs.last_gid.load(Ordering::Acquire));
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_EXPIRE_CMD => {
                let _fs = autofs_fs_from_fd(ioctlfd)?;
                Err(VfsError::WouldBlock)
            }
            AUTOFS_DEV_IOCTL_ASKUMOUNT_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                let entry = super::current_fd_table()
                    .lock()
                    .get(ioctlfd as usize)
                    .ok_or(VfsError::BadFileDescriptor)?;
                let may_umount = u32::from(!fs.has_submounts(&entry.file.abs_path));
                w32(&mut hdr, 16, may_umount);
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_ISMOUNTPOINT_CMD => {
                let path = read_dev_ioctl_path(arg, size)?;
                let kind_filter = r32(16);
                let norm = super::normalize_path("/", &path);
                let (mount, rel) = super::find_mount(&norm)?;
                let is_mp = rel == "/" || rel.is_empty();
                if !is_mp {
                    return Ok(0);
                }
                if kind_filter != AUTOFS_TYPE_ANY {
                    let root = mount.fs.root_inode();
                    let Some(dir) = (&*root as &dyn core::any::Any).downcast_ref::<AutofsDir>()
                    else {
                        return Ok(0);
                    };
                    let Some(afs) = dir.fs() else {
                        return Ok(0);
                    };
                    if (afs.kind.load(Ordering::Acquire) & kind_filter) == 0 {
                        return Ok(0);
                    }
                }
                let magic = mount.fs.statfs().map(|s| s.magic as u32).unwrap_or(0);
                w32(&mut hdr, 16, mount.sb as u32);
                w32(&mut hdr, 20, magic);
                uaccess::write(arg, &hdr)?;
                Ok(1)
            }
            _ => Err(VfsError::NotATty),
        }
    }
}

pub fn dev_inode() -> Arc<dyn Inode> {
    Arc::new(AutofsDevInode)
}

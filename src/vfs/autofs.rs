/*
 *
 *       src/vfs/autofs.rs
 *       Linux autofs4 filesystem and /dev/autofs control device
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Clean-room implementation matching Linux `fs/autofs/` and
//! `include/uapi/linux/{auto_fs.h,auto_dev-ioctl.h}`:
//!
//! - `/dev/autofs` (misc char device 10:235, published at `/sys/class/misc/autofs`)
//!   handles the `AUTOFS_DEV_IOCTL_*` control plane with version/path checks.
//! - `autofs` / `autofs4` superblocks track protocol version (5.6), daemon
//!   pipe (with optional `pipe_ino=` check and auto-catatonic on `BrokenPipe`),
//!   pgrp, timeout, indirect/direct/offset mode, `last_used_us`, and pending
//!   `wait_queue_token` requests notified via 304-byte `autofs_v5_packet` writes
//!   (missing/expire for both indirect and direct/offset mounts) plus legacy
//!   v3 `AUTOFS_IOC_EXPIRE` and `AUTOFS_IOC_EXPIRE_MULTI`.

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
const AUTOFS_IOC_EXPIRE_CMD: u64 = 0x65;
const AUTOFS_IOC_EXPIRE_MULTI_CMD: u64 = 0x66;
const AUTOFS_IOC_PROTOSUBVER_CMD: u64 = 0x67;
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
const AUTOFS_PTYPE_EXPIRE_INDIRECT: i32 = 4;
const AUTOFS_PTYPE_MISSING_DIRECT: i32 = 5;
const AUTOFS_PTYPE_EXPIRE_DIRECT: i32 = 6;
const AUTOFS_EXP_NORMAL: u32 = 0;
const AUTOFS_EXP_IMMEDIATE: u32 = 1;
const AUTOFS_EXP_LEAVES: u32 = 2;
const AUTOFS_EXP_FORCED: u32 = 4;
const AUTOFS_PACKET_EXPIRE_V3_SIZE: usize = 268;
const AUTOFS_V5_PACKET_SIZE: usize = 304;
const NAME_MAX: usize = 255;

static NEXT_INO: AtomicU64 = AtomicU64::new(2);
static NEXT_DEVID: AtomicU64 = AtomicU64::new(1);
static AUTOFS_ACTIVE: AtomicU32 = AtomicU32::new(0);

struct WaitEntry {
    name: String,
    ptype: i32,
    wait: WaitQueueHead,
    done: AtomicBool,
    status: SpinLock<i32>,
}

impl WaitEntry {
    fn new(name: &str, ptype: i32) -> Arc<Self> {
        Arc::new(Self {
            name: String::from(name),
            ptype,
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
    pipe_ino: AtomicU64,
    pgrp: AtomicU32,
    proto_ver: AtomicU32,
    proto_subver: AtomicU32,
    kind: AtomicU32,
    catatonic: AtomicBool,
    strictexpire: AtomicBool,
    ignore: AtomicBool,
    timeout_secs: AtomicU64,
    timeouts: SpinLock<BTreeMap<String, u64>>,
    last_used_us: AtomicU64,
    uid: AtomicU32,
    gid: AtomicU32,
    mode: AtomicU32,
    last_uid: AtomicU32,
    last_gid: AtomicU32,
    next_token: AtomicU32,
    waiters: SpinLock<BTreeMap<u32, Arc<WaitEntry>>>,
    root: Arc<AutofsDir>,
}

impl Drop for AutofsFs {
    fn drop(&mut self) {
        AUTOFS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AutofsFs {
    #[allow(clippy::too_many_arguments)]
    fn new(
        pipe: Option<Arc<OpenFile>>,
        pipe_ino: u64,
        pgrp: u32,
        kind: u32,
        strictexpire: bool,
        ignore: bool,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> Arc<Self> {
        let now = crate::time::uptime_micros();
        let devid = NEXT_DEVID.fetch_add(1, Ordering::Relaxed);
        let root_ino = 1;
        let root = Arc::new(AutofsDir {
            ino: root_ino,
            fs: SpinLock::new(alloc::sync::Weak::new()),
            uid,
            gid,
            mode,
            last_used_us: AtomicU64::new(now),
            entries: SpinLock::new(BTreeMap::new()),
        });
        AUTOFS_ACTIVE.fetch_add(1, Ordering::AcqRel);
        let fs = Arc::new(Self {
            devid,
            pipe: SpinLock::new(pipe),
            pipe_ino: AtomicU64::new(pipe_ino),
            pgrp: AtomicU32::new(pgrp),
            proto_ver: AtomicU32::new(AUTOFS_PROTO_VERSION),
            proto_subver: AtomicU32::new(AUTOFS_PROTO_SUBVERSION),
            kind: AtomicU32::new(kind),
            catatonic: AtomicBool::new(false),
            strictexpire: AtomicBool::new(strictexpire),
            ignore: AtomicBool::new(ignore),
            timeout_secs: AtomicU64::new(0),
            timeouts: SpinLock::new(BTreeMap::new()),
            last_used_us: AtomicU64::new(now),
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

    fn touch(&self) {
        let now = crate::time::uptime_micros();
        self.last_used_us.store(now, Ordering::Release);
        self.root.last_used_us.store(now, Ordering::Release);
    }

    fn is_direct_like(&self) -> bool {
        matches!(
            self.kind.load(Ordering::Acquire),
            AUTOFS_TYPE_DIRECT | AUTOFS_TYPE_OFFSET
        )
    }

    fn mount_point(&self) -> Option<String> {
        for m in super::list_mounts() {
            if m.fs_type != "autofs" && m.fs_type != "autofs4" {
                continue;
            }
            let root = m.fs.root_inode();
            if let Some(dir) = (&*root as &dyn core::any::Any).downcast_ref::<AutofsDir>()
                && dir.fs().is_some_and(|f| f.devid == self.devid)
            {
                return Some(m.mount_point);
            }
        }
        None
    }

    fn is_daemon_pgrp(&self) -> bool {
        let pgrp = self.pgrp.load(Ordering::Acquire);
        pgrp != 0 && sched::current().is_some_and(|t| t.stats().pgid == u64::from(pgrp))
    }

    fn set_catatonic(&self) {
        self.catatonic.store(true, Ordering::Release);
        let _ = self.pipe.lock().take();
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for w in waiters.into_values() {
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

    fn notify_packet(&self, ptype: i32, name: &str) -> Result<(), VfsError> {
        let missing = matches!(
            ptype,
            AUTOFS_PTYPE_MISSING_DIRECT | AUTOFS_PTYPE_MISSING_INDIRECT
        );
        if self.catatonic.load(Ordering::Acquire) || (missing && self.is_daemon_pgrp()) {
            return Err(VfsError::NotFound);
        }
        let Some(pipe) = self.pipe.lock().clone() else {
            return Err(VfsError::NotFound);
        };
        if name.len() > NAME_MAX {
            return Err(VfsError::NameTooLong);
        }
        let (token, waiter) = {
            let mut waiters = self.waiters.lock();
            if self.catatonic.load(Ordering::Acquire) {
                return Err(VfsError::NotFound);
            }
            if let Some(existing) = waiters
                .values()
                .find(|w| w.name == name && w.ptype == ptype)
                .cloned()
            {
                drop(waiters);
                return self.await_reply(&existing);
            }
            let token = loop {
                let token = self.next_token.fetch_add(1, Ordering::Relaxed);
                if token != 0 && !waiters.contains_key(&token) {
                    break token;
                }
            };
            let waiter = WaitEntry::new(name, ptype);
            waiters.insert(token, waiter.clone());
            (token, waiter)
        };
        let (uid, gid, pid, tgid) = sched::current().map_or((0, 0, 0, 0), |t| {
            let c = t.credentials();
            let s = t.stats();
            (c.uid, c.gid, s.ltid as u32, s.tgid as u32)
        });
        self.last_uid.store(uid, Ordering::Release);
        self.last_gid.store(gid, Ordering::Release);
        let mut pkt = [0u8; AUTOFS_V5_PACKET_SIZE];
        pkt[0..4].copy_from_slice(&(self.proto_ver.load(Ordering::Acquire) as i32).to_le_bytes());
        pkt[4..8].copy_from_slice(&ptype.to_le_bytes());
        pkt[8..12].copy_from_slice(&token.to_le_bytes());
        let dev = super::list_mounts()
            .iter()
            .find(|m| {
                matches!(m.fs_type, "autofs" | "autofs4") && {
                    let root = m.fs.root_inode();
                    (&*root as &dyn core::any::Any)
                        .downcast_ref::<AutofsDir>()
                        .is_some_and(|d| core::ptr::eq(d, &*self.root))
                }
            })
            .map(super::mount_dev_id)
            .unwrap_or(self.devid);
        pkt[12..16].copy_from_slice(&(dev as u32).to_le_bytes());
        pkt[16..24].copy_from_slice(&self.root.ino.to_le_bytes());
        pkt[24..28].copy_from_slice(&uid.to_le_bytes());
        pkt[28..32].copy_from_slice(&gid.to_le_bytes());
        pkt[32..36].copy_from_slice(&pid.to_le_bytes());
        pkt[36..40].copy_from_slice(&tgid.to_le_bytes());
        pkt[40..44].copy_from_slice(&(name.len() as u32).to_le_bytes());
        pkt[44..44 + name.len()].copy_from_slice(name.as_bytes());
        let packet = if self.proto_ver.load(Ordering::Acquire) < 5 {
            let legacy: i32 = if missing { 0 } else { 2 };
            pkt[4..8].copy_from_slice(&legacy.to_le_bytes());
            pkt[12..].fill(0);
            pkt[12..16].copy_from_slice(&(name.len() as u32).to_le_bytes());
            pkt[16..16 + name.len()].copy_from_slice(name.as_bytes());
            &pkt[..272]
        } else {
            &pkt[..]
        };
        if let Err(err) = pipe.write(packet).and_then(|n| {
            if n == packet.len() {
                Ok(())
            } else {
                Err(VfsError::IoError)
            }
        }) {
            let _ = self.finish_wait(token, -(abi::ENOENT as i32));
            if matches!(err, VfsError::BrokenPipe) {
                self.set_catatonic();
            }
            return Err(err);
        }
        self.await_reply(&waiter)
    }

    fn await_reply(&self, waiter: &WaitEntry) -> Result<(), VfsError> {
        let res = waiter
            .wait
            .wait_interruptible(|| waiter.done.load(Ordering::Acquire));
        if res == WaitResult::Interrupted {
            return Err(VfsError::Interrupted);
        }
        let status = *waiter.status.lock();
        if status == 0 {
            self.touch();
            Ok(())
        } else {
            Err(VfsError::NotFound)
        }
    }

    fn notify_missing(&self, name: &str) -> Result<(), VfsError> {
        self.notify_packet(AUTOFS_PTYPE_MISSING_INDIRECT, name)
    }

    fn notify_missing_direct(&self) -> Result<(), VfsError> {
        self.notify_packet(AUTOFS_PTYPE_MISSING_DIRECT, "")
    }

    fn expire_eligible(&self, name: &str, last_used_us: u64, how: u32, now_us: u64) -> bool {
        if how & (AUTOFS_EXP_IMMEDIATE | AUTOFS_EXP_FORCED) != 0 {
            return true;
        }
        let timeout_secs = self
            .timeouts
            .lock()
            .get(name)
            .copied()
            .unwrap_or_else(|| self.timeout_secs.load(Ordering::Acquire));
        timeout_secs > 0
            && now_us.saturating_sub(last_used_us) >= timeout_secs.saturating_mul(1_000_000)
    }

    fn expire(&self, mount_point: &str, how: u32) -> Result<String, VfsError> {
        let name = self.expire_candidate(mount_point, how)?;
        let kind = if self.is_direct_like() {
            AUTOFS_PTYPE_EXPIRE_DIRECT
        } else {
            AUTOFS_PTYPE_EXPIRE_INDIRECT
        };
        self.notify_packet(kind, &name)?;
        Ok(name)
    }

    fn busy(&self, path: &str, how: u32) -> bool {
        if how & AUTOFS_EXP_FORCED != 0 {
            return false;
        }
        let ns = super::current_mount_namespace();
        sched::all_tasks().iter().any(|task| {
            if !Arc::ptr_eq(&task.mount_namespace(), &ns) {
                return false;
            }
            let files = task.files();
            let table = files.lock();
            table.open_files().any(|file| {
                let under = file.abs_path == path
                    || file
                        .abs_path
                        .strip_prefix(path)
                        .is_some_and(|s| s.starts_with('/'));
                under && !(&*file.inode as &dyn core::any::Any).is::<AutofsDir>()
            })
        })
    }

    fn expire_candidate(&self, mount_point: &str, how: u32) -> Result<String, VfsError> {
        if self.catatonic.load(Ordering::Acquire) || self.pipe.lock().is_none() {
            return Err(VfsError::WouldBlock);
        }
        let now = crate::time::uptime_micros();
        if self.is_direct_like() {
            let covered = self.has_covering_mount(mount_point);
            if !covered || self.busy(mount_point, how) {
                return Err(VfsError::WouldBlock);
            }
            if !self.expire_eligible("", self.last_used_us.load(Ordering::Acquire), how, now) {
                return Err(VfsError::WouldBlock);
            }
            return Ok(String::new());
        }

        let leaves_only = how & AUTOFS_EXP_LEAVES != 0;
        let candidates: Vec<(String, Arc<dyn Inode>)> = self
            .root
            .entries
            .lock()
            .iter()
            .map(|(name, node)| (name.clone(), node.clone()))
            .collect();
        let mounts = super::list_mounts();
        let base = mount_point.trim_end_matches('/');
        for (name, node) in candidates {
            let child_mp = if base.is_empty() {
                alloc::format!("/{}", name)
            } else {
                alloc::format!("{}/{}", base, name)
            };
            let has_child_mount = mounts.iter().any(|m| m.mount_point == child_mp);
            if self.busy(&child_mp, how) {
                continue;
            }
            let last_used =
                if let Some(dir) = (&*node as &dyn core::any::Any).downcast_ref::<AutofsDir>() {
                    if !has_child_mount {
                        if dir.entries.lock().is_empty() {
                            continue;
                        }
                        if leaves_only {
                            let prefix = alloc::format!("{child_mp}/");
                            if let Some(leaf) =
                                mounts.iter().find(|m| m.mount_point.starts_with(&prefix))
                                && self.expire_eligible(
                                    &name,
                                    dir.last_used_us.load(Ordering::Acquire),
                                    how,
                                    now,
                                )
                            {
                                return Ok(String::from(&leaf.mount_point[base.len() + 1..]));
                            }
                            continue;
                        }
                    }
                    &dir.last_used_us
                } else {
                    &self.last_used_us
                };
            if !self.expire_eligible(&name, last_used.load(Ordering::Acquire), how, now) {
                continue;
            }
            last_used.store(now, Ordering::Release);
            return Ok(name);
        }
        Err(VfsError::WouldBlock)
    }

    fn set_pipe_fd(&self, fd: i32) -> Result<(), VfsError> {
        if fd == -1 {
            return Err(VfsError::InvalidArgument);
        }
        if !self.catatonic.load(Ordering::Acquire) {
            return Err(VfsError::Busy);
        }
        if fd < 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        let entry = super::current_fd_table()
            .lock()
            .get(fd as usize)
            .ok_or(VfsError::BadFileDescriptor)?;
        if !entry.file.can_write() || entry.file.pipe().is_none() {
            return Err(VfsError::BrokenPipe);
        }
        let ino = entry.file.inode.metadata().map(|m| m.ino).unwrap_or(0);
        let pgrp = sched::current().map_or(0, |t| t.stats().pgid as u32);
        let mut pipe = self.pipe.lock();
        if pipe.is_some() {
            return Err(VfsError::Busy);
        }
        *pipe = Some(entry.file);
        self.pgrp.store(pgrp, Ordering::Release);
        self.pipe_ino.store(ino, Ordering::Release);
        self.catatonic.store(false, Ordering::Release);
        Ok(())
    }

    fn has_covering_mount(&self, mount_point: &str) -> bool {
        super::list_mounts().iter().any(|m| {
            m.mount_point == mount_point && m.fs_type != "autofs" && m.fs_type != "autofs4"
        })
    }

    fn has_submounts(&self, mount_point: &str) -> bool {
        let prefix = if mount_point == "/" {
            String::from("/")
        } else {
            alloc::format!("{}/", mount_point.trim_end_matches('/'))
        };
        super::list_mounts().iter().any(|m| {
            (m.mount_point != mount_point && m.mount_point.starts_with(&prefix))
                || (self.is_direct_like()
                    && m.mount_point == mount_point
                    && m.fs_type != "autofs"
                    && m.fs_type != "autofs4")
        })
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
            block_size: 1024,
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
        let mut opts = alloc::format!(
            "pgrp={},timeout={},minproto={},maxproto={},{}",
            self.pgrp.load(Ordering::Acquire),
            self.timeout_secs.load(Ordering::Acquire),
            AUTOFS_MIN_PROTO_VERSION,
            AUTOFS_MAX_PROTO_VERSION,
            mode
        );
        let pipe_ino = self.pipe_ino.load(Ordering::Acquire);
        if pipe_ino != 0 {
            opts.push_str(&alloc::format!(",pipe_ino={}", pipe_ino));
        }
        let uid = self.uid.load(Ordering::Acquire);
        if uid != 0 {
            opts.push_str(&alloc::format!(",uid={}", uid));
        }
        let gid = self.gid.load(Ordering::Acquire);
        if gid != 0 {
            opts.push_str(&alloc::format!(",gid={}", gid));
        }
        let perm = self.mode.load(Ordering::Acquire);
        if perm != 0o755 {
            opts.push_str(&alloc::format!(",mode={:o}", perm));
        }
        if self.strictexpire.load(Ordering::Acquire) {
            opts.push_str(",strictexpire");
        }
        if self.ignore.load(Ordering::Acquire) {
            opts.push_str(",ignore");
        }
        opts
    }
}

struct AutofsDir {
    ino: u64,
    fs: SpinLock<alloc::sync::Weak<AutofsFs>>,
    uid: u32,
    gid: u32,
    mode: u32,
    last_used_us: AtomicU64,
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
        let node = self.entries.lock().get(name).cloned();
        if let Some(node) = node {
            if self
                .fs()
                .is_some_and(|fs| fs.strictexpire.load(Ordering::Acquire) || fs.is_daemon_pgrp())
            {
                return Ok(node);
            }
            let now = crate::time::uptime_micros();
            if let Some(dir) = (&*node as &dyn core::any::Any).downcast_ref::<AutofsDir>() {
                dir.last_used_us.store(now, Ordering::Release);
            }
            if let Some(fs) = self.fs() {
                fs.last_used_us.store(now, Ordering::Release);
            }
            return Ok(node);
        }
        let fs = self.fs().ok_or(VfsError::NotFound)?;
        if fs.kind.load(Ordering::Acquire) == AUTOFS_TYPE_INDIRECT && self.ino == fs.root.ino {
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
            last_used_us: AtomicU64::new(crate::time::uptime_micros()),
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
        if !fs.is_daemon_pgrp()
            && !fs.catatonic.load(Ordering::Acquire)
            && !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN)
        {
            return Err(VfsError::NotPermitted);
        }
        let encoding = match ioc_nr {
            AUTOFS_IOC_READY_CMD | AUTOFS_IOC_FAIL_CMD | AUTOFS_IOC_CATATONIC_CMD => 0,
            AUTOFS_IOC_PROTOVER_CMD | AUTOFS_IOC_PROTOSUBVER_CMD | AUTOFS_IOC_ASKUMOUNT_CMD => {
                0x8004
            }
            AUTOFS_IOC_SETTIMEOUT_CMD => 0xc008,
            AUTOFS_IOC_EXPIRE_CMD => 0x810c,
            AUTOFS_IOC_EXPIRE_MULTI_CMD => 0x4004,
            _ => return Err(VfsError::NotATty),
        };
        if cmd >> 16 != encoding {
            return Err(VfsError::InvalidArgument);
        }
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
                let next: u64 = uaccess::read_value(arg)?;
                let prev = fs.timeout_secs.swap(next, Ordering::AcqRel);
                uaccess::write_value(arg, &prev)?;
                Ok(0)
            }
            AUTOFS_IOC_EXPIRE_CMD => {
                let mp = fs.mount_point().ok_or(VfsError::NoDevice)?;
                if fs.is_direct_like() {
                    return Err(VfsError::WouldBlock);
                }
                let name = fs.expire_candidate(&mp, AUTOFS_EXP_NORMAL)?;
                let mut pkt = [0u8; AUTOFS_PACKET_EXPIRE_V3_SIZE];
                pkt[0..4].copy_from_slice(&fs.proto_ver.load(Ordering::Acquire).to_le_bytes());
                pkt[4..8].copy_from_slice(&1i32.to_le_bytes());
                let bytes = name.as_bytes();
                let copy = bytes.len().min(NAME_MAX);
                pkt[8..12].copy_from_slice(&(copy as i32).to_le_bytes());
                pkt[12..12 + copy].copy_from_slice(&bytes[..copy]);
                uaccess::write(arg, &pkt)?;
                Ok(0)
            }
            AUTOFS_IOC_EXPIRE_MULTI_CMD => {
                let how = if arg != 0 {
                    uaccess::read_value::<i32>(arg)? as u32
                } else {
                    AUTOFS_EXP_NORMAL
                };
                let mp = fs.mount_point().ok_or(VfsError::NoDevice)?;
                let _ = fs.expire(&mp, how)?;
                Ok(0)
            }
            AUTOFS_IOC_ASKUMOUNT_CMD => {
                let may_umount =
                    i32::from(fs.mount_point().is_none_or(|mp| !fs.has_submounts(&mp)));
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
    let mut expected_pipe_ino: Option<u64> = None;
    let mut pgrp: u32 = sched::current().map_or(0, |t| t.stats().pgid as u32);
    let mut minproto: u32 = AUTOFS_MIN_PROTO_VERSION;
    let mut maxproto: u32 = AUTOFS_MAX_PROTO_VERSION;
    let mut kind: u32 = AUTOFS_TYPE_INDIRECT;
    let mut strictexpire = false;
    let mut ignore = false;
    let mut uid: u32 = 0;
    let mut gid: u32 = 0;
    let mut mode: u32 = 0o755;

    for opt in data.split(',').filter(|s| !s.is_empty()) {
        if let Some(v) = opt.strip_prefix("fd=") {
            fd = Some(v.parse::<i32>().map_err(|_| VfsError::InvalidArgument)?);
        } else if let Some(v) = opt.strip_prefix("pipe_ino=") {
            expected_pipe_ino = Some(v.parse::<u64>().map_err(|_| VfsError::InvalidArgument)?);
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
        } else if opt == "strictexpire" {
            strictexpire = true;
        } else if opt == "ignore" {
            ignore = true;
        } else {
            return Err(VfsError::InvalidArgument);
        }
    }

    if minproto > AUTOFS_MAX_PROTO_VERSION
        || maxproto < AUTOFS_MIN_PROTO_VERSION
        || minproto > maxproto
    {
        return Err(VfsError::InvalidArgument);
    }
    let (pipe, pipe_ino) = if let Some(pipe_fd) = fd {
        if pipe_fd < 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        let entry = super::current_fd_table()
            .lock()
            .get(pipe_fd as usize)
            .ok_or(VfsError::BadFileDescriptor)?;
        if !entry.file.can_write() || entry.file.pipe().is_none() {
            return Err(VfsError::InvalidArgument);
        }
        let ino = entry.file.inode.metadata().map(|m| m.ino).unwrap_or(0);
        if let Some(expect) = expected_pipe_ino
            && expect != ino
        {
            return Err(VfsError::InvalidArgument);
        }
        (Some(entry.file), ino)
    } else {
        return Err(VfsError::InvalidArgument);
    };

    let fs = AutofsFs::new(
        pipe,
        pipe_ino,
        pgrp,
        kind,
        strictexpire,
        ignore,
        uid,
        gid,
        mode,
    );
    let ver = maxproto.min(AUTOFS_MAX_PROTO_VERSION);
    fs.proto_ver.store(ver, Ordering::Release);
    fs.proto_subver.store(
        match ver {
            3 => 0,
            4 => 7,
            _ => AUTOFS_PROTO_SUBVERSION,
        },
        Ordering::Release,
    );
    Ok(fs)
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
    let path = super::normalize_path("/", path);
    let mount = super::list_mounts()
        .into_iter()
        .find(|m| m.mount_point == path && matches!(m.fs_type, "autofs" | "autofs4"))
        .ok_or(VfsError::NotFound)?;
    let root = mount.fs.root_inode();
    let dir = (&*root as &dyn core::any::Any)
        .downcast_ref::<AutofsDir>()
        .ok_or(VfsError::InvalidArgument)?;
    let afs = dir.fs().ok_or(VfsError::NoDevice)?;
    Ok((mount, afs))
}

/// Trigger a direct or offset autofs mountpoint when traversed with no
/// covering mount. Returns `Ok(true)` if the daemon answered `READY`.
pub fn maybe_trigger_direct(mount: &super::MountEntry) -> Result<bool, VfsError> {
    if mount.fs_type != "autofs" && mount.fs_type != "autofs4" {
        return Ok(false);
    }
    let root = mount.fs.root_inode();
    let Some(dir) = (&*root as &dyn core::any::Any).downcast_ref::<AutofsDir>() else {
        return Ok(false);
    };
    let Some(fs) = dir.fs() else {
        return Ok(false);
    };
    if !fs.is_direct_like() {
        return Ok(false);
    }
    if fs.is_daemon_pgrp() || fs.catatonic.load(Ordering::Acquire) || fs.pipe.lock().is_none() {
        return Ok(false);
    }
    fs.notify_missing_direct()?;
    Ok(true)
}

/// Record activity on any autofs mount matching or enclosing `abs_path` so
/// idle expiration respects open files beneath covering submounts.
pub fn touch_path(abs_path: &str) {
    if AUTOFS_ACTIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let ns = super::current_mount_namespace();
    let mounts: Vec<_> = ns
        .lock()
        .mounts
        .iter()
        .filter(|m| matches!(m.fs_type, "autofs" | "autofs4"))
        .cloned()
        .collect();
    for m in mounts {
        let matches = abs_path == m.mount_point
            || (m.mount_point == "/" && abs_path.starts_with('/'))
            || abs_path
                .strip_prefix(m.mount_point.trim_end_matches('/'))
                .is_some_and(|rest| rest.starts_with('/'));
        if !matches {
            continue;
        }
        let root = m.fs.root_inode();
        if let Some(dir) = (&*root as &dyn core::any::Any).downcast_ref::<AutofsDir>()
            && let Some(fs) = dir.fs()
            && !fs.strictexpire.load(Ordering::Acquire)
            && !fs.is_daemon_pgrp()
        {
            fs.touch();
            if let Some(name) = abs_path
                .strip_prefix(m.mount_point.trim_end_matches('/'))
                .and_then(|s| s.strip_prefix('/'))
                .and_then(|s| s.split('/').next())
            {
                let child = dir.entries.lock().get(name).cloned();
                if let Some(child) = child
                    && let Some(dir) = (&*child as &dyn core::any::Any).downcast_ref::<AutofsDir>()
                {
                    dir.last_used_us
                        .store(crate::time::uptime_micros(), Ordering::Release);
                }
            }
        }
    }
}

fn validate_dev_ioctl_version(ver_major: u32, ver_minor: u32) -> Result<(), VfsError> {
    if ver_major != AUTOFS_DEV_IOCTL_VERSION_MAJOR || ver_minor > AUTOFS_DEV_IOCTL_VERSION_MINOR {
        Err(VfsError::InvalidArgument)
    } else {
        Ok(())
    }
}

fn parse_dev_ioctl_path(bytes: &[u8]) -> Result<String, VfsError> {
    if bytes.is_empty() || bytes.len() > 4096 {
        return Err(VfsError::InvalidArgument);
    }
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .ok_or(VfsError::InvalidArgument)?;
    if end == 0 {
        return Err(VfsError::InvalidArgument);
    }
    core::str::from_utf8(&bytes[..end])
        .map(String::from)
        .map_err(|_| VfsError::InvalidArgument)
}

fn read_dev_ioctl_path(arg: u64, size: usize) -> Result<String, VfsError> {
    if size <= AUTOFS_DEV_IOCTL_SIZE {
        return Err(VfsError::InvalidArgument);
    }
    let path_len = size - AUTOFS_DEV_IOCTL_SIZE;
    if path_len > 4096 {
        return Err(VfsError::InvalidArgument);
    }
    let bytes = uaccess::read_vec(arg + AUTOFS_DEV_IOCTL_SIZE as u64, path_len, 4096)?;
    parse_dev_ioctl_path(&bytes)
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
        if ioc_type != AUTOFS_IOCTL_TYPE
            || !(AUTOFS_DEV_IOCTL_VERSION_CMD..=AUTOFS_DEV_IOCTL_ISMOUNTPOINT_CMD).contains(&ioc_nr)
        {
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
        validate_dev_ioctl_version(r32(0), r32(4))?;
        let path = if size > AUTOFS_DEV_IOCTL_SIZE {
            let path = read_dev_ioctl_path(arg, size)?;
            if path.contains('/') == (ioc_nr == AUTOFS_DEV_IOCTL_TIMEOUT_CMD) {
                return Err(VfsError::InvalidArgument);
            }
            Some(path)
        } else {
            None
        };
        let ioctlfd = r32(12) as i32;
        if ioc_nr != AUTOFS_DEV_IOCTL_VERSION_CMD
            && ioc_nr != AUTOFS_DEV_IOCTL_ISMOUNTPOINT_CMD
            && !sched::cap::current_capable(sched::cap::CAP_SYS_ADMIN)
        {
            return Err(VfsError::NotPermitted);
        }
        if !matches!(
            ioc_nr,
            AUTOFS_DEV_IOCTL_VERSION_CMD
                | AUTOFS_DEV_IOCTL_OPENMOUNT_CMD
                | AUTOFS_DEV_IOCTL_CLOSEMOUNT_CMD
                | AUTOFS_DEV_IOCTL_ISMOUNTPOINT_CMD
        ) {
            let fs = autofs_fs_from_fd(ioctlfd)?;
            if !fs.is_daemon_pgrp()
                && !fs.catatonic.load(Ordering::Acquire)
                && ioc_nr != AUTOFS_DEV_IOCTL_CATATONIC_CMD
            {
                return Err(VfsError::PermissionDenied);
            }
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
                let path = path.ok_or(VfsError::InvalidArgument)?;
                let (mount, fs) = autofs_mount_at(&path)?;
                if r32(16) == 0 {
                    return Err(VfsError::InvalidArgument);
                }
                if r32(16) != super::mount_dev_id(&mount) as u32 {
                    return Err(VfsError::NotFound);
                }
                let file = Arc::new(OpenFile::new(fs.root.clone(), path, abi::O_RDONLY));
                let fd = super::current_fd_table().lock().alloc_fd(
                    0,
                    super::FdEntry {
                        file,
                        cloexec: true,
                    },
                )?;
                w32(&mut hdr, 12, fd as u32);
                if let Err(err) = uaccess::write(arg, &hdr) {
                    let _ = super::current_fd_table().lock().close(fd);
                    return Err(err);
                }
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
                let prev = if let Some(name) = path {
                    if fs.is_direct_like() {
                        return Err(VfsError::InvalidArgument);
                    }
                    if !fs.root.entries.lock().contains_key(&name) {
                        return Err(VfsError::NotFound);
                    }
                    let mut map = fs.timeouts.lock();
                    let old = if next == u64::MAX {
                        map.remove(&name)
                    } else {
                        map.insert(name, next)
                    };
                    old.unwrap_or_else(|| fs.timeout_secs.load(Ordering::Acquire))
                } else {
                    fs.timeout_secs.swap(next, Ordering::AcqRel)
                };
                w64(&mut hdr, 16, prev);
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_REQUESTER_CMD => {
                let path = path.ok_or(VfsError::InvalidArgument)?;
                let (_mount, fs) = autofs_mount_at(&path)?;
                w32(&mut hdr, 16, fs.last_uid.load(Ordering::Acquire));
                w32(&mut hdr, 20, fs.last_gid.load(Ordering::Acquire));
                uaccess::write(arg, &hdr)?;
                Ok(0)
            }
            AUTOFS_DEV_IOCTL_EXPIRE_CMD => {
                let fs = autofs_fs_from_fd(ioctlfd)?;
                let entry = super::current_fd_table()
                    .lock()
                    .get(ioctlfd as usize)
                    .ok_or(VfsError::BadFileDescriptor)?;
                let how = r32(16);
                let _ = fs.expire(&entry.file.abs_path, how)?;
                Ok(0)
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
                let path = path.ok_or(VfsError::InvalidArgument)?;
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
                w32(&mut hdr, 16, super::mount_dev_id(&mount) as u32);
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

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    struct ReplyPipe {
        fs: SpinLock<Option<Arc<AutofsFs>>>,
        last_pkt: SpinLock<Vec<u8>>,
        fail_broken: AtomicBool,
        reply_status: SpinLock<i32>,
    }

    impl Inode for ReplyPipe {
        fn metadata(&self) -> Result<Stat, VfsError> {
            Ok(Stat::simple(777, InodeKind::Fifo, 0o600, 0))
        }

        fn write_at(&self, _offset: u64, data: &[u8]) -> Result<usize, VfsError> {
            if self.fail_broken.load(Ordering::Acquire) {
                return Err(VfsError::BrokenPipe);
            }
            *self.last_pkt.lock() = data.to_vec();
            let token = u32::from_le_bytes(data[8..12].try_into().unwrap());
            let status = *self.reply_status.lock();
            if let Some(fs) = self.fs.lock().as_ref() {
                fs.finish_wait(token, status).unwrap();
            }
            Ok(data.len())
        }
    }

    // Option checks and super_options formatting.
    assert_eq!(
        mount_from_options("minproto=5,maxproto=3").err(),
        Some(VfsError::InvalidArgument)
    );
    assert!(validate_dev_ioctl_version(1, 1).is_ok());
    assert!(validate_dev_ioctl_version(2, 0).is_err());
    assert!(validate_dev_ioctl_version(1, 9).is_err());
    assert!(parse_dev_ioctl_path(b"/mnt/auto\0").is_ok());
    assert_eq!(
        parse_dev_ioctl_path(b"/mnt/auto").err(),
        Some(VfsError::InvalidArgument)
    );
    assert_eq!(
        parse_dev_ioctl_path(b"\0").err(),
        Some(VfsError::InvalidArgument)
    );

    let pipe_node = Arc::new(ReplyPipe {
        fs: SpinLock::new(None),
        last_pkt: SpinLock::new(Vec::new()),
        fail_broken: AtomicBool::new(false),
        reply_status: SpinLock::new(0),
    });
    let pipe_file = Arc::new(OpenFile::new(
        pipe_node.clone(),
        String::from("pipe"),
        abi::O_WRONLY,
    ));

    // Indirect missing + expire.
    let ind = AutofsFs::new(
        Some(pipe_file.clone()),
        777,
        42,
        AUTOFS_TYPE_INDIRECT,
        true,
        true,
        1000,
        1000,
        0o700,
    );
    *pipe_node.fs.lock() = Some(ind.clone());
    let opts = ind.super_options();
    for expected in [
        "pgrp=42",
        "indirect",
        "pipe_ino=777",
        "uid=1000",
        "gid=1000",
        "mode=700",
        "strictexpire",
        "ignore",
    ] {
        assert!(opts.contains(expected), "missing {expected} in {opts}");
    }
    ind.notify_missing("share").unwrap();
    {
        let pkt = pipe_node.last_pkt.lock();
        assert_eq!(pkt.len(), AUTOFS_V5_PACKET_SIZE);
        assert_eq!(
            i32::from_le_bytes(pkt[4..8].try_into().unwrap()),
            AUTOFS_PTYPE_MISSING_INDIRECT
        );
        assert_eq!(u32::from_le_bytes(pkt[40..44].try_into().unwrap()), 5);
        assert_eq!(&pkt[44..49], b"share");
    }
    let child = ind.root.mkdir("share", 0o755).unwrap();
    assert!(child.metadata().is_ok());
    assert_eq!(
        ind.expire("/mnt/auto", AUTOFS_EXP_NORMAL).err(),
        Some(VfsError::WouldBlock)
    );
    assert_eq!(
        ind.expire("/mnt/auto", AUTOFS_EXP_IMMEDIATE).err(),
        Some(VfsError::WouldBlock)
    );
    ind.root.rmdir("share").unwrap();
    ind.root.symlink("share", "/tmp").unwrap();
    assert_eq!(
        ind.expire("/mnt/auto", AUTOFS_EXP_IMMEDIATE).unwrap(),
        "share"
    );
    {
        let pkt = pipe_node.last_pkt.lock();
        assert_eq!(
            i32::from_le_bytes(pkt[4..8].try_into().unwrap()),
            AUTOFS_PTYPE_EXPIRE_INDIRECT
        );
        assert_eq!(&pkt[44..49], b"share");
    }
    *pipe_node.reply_status.lock() = -(abi::ENOENT as i32);
    assert_eq!(ind.notify_missing("nope").err(), Some(VfsError::NotFound));

    // Direct missing packet layout.
    let dir_fs = AutofsFs::new(
        Some(pipe_file),
        777,
        42,
        AUTOFS_TYPE_DIRECT,
        false,
        false,
        0,
        0,
        0o755,
    );
    *pipe_node.fs.lock() = Some(dir_fs.clone());
    *pipe_node.reply_status.lock() = 0;
    dir_fs.notify_missing_direct().unwrap();
    {
        let pkt = pipe_node.last_pkt.lock();
        assert_eq!(
            i32::from_le_bytes(pkt[4..8].try_into().unwrap()),
            AUTOFS_PTYPE_MISSING_DIRECT
        );
        assert_eq!(u32::from_le_bytes(pkt[40..44].try_into().unwrap()), 0);
    }

    // BrokenPipe flips autofs into catatonic mode.
    pipe_node.fail_broken.store(true, Ordering::Release);
    assert_eq!(
        dir_fs.notify_missing_direct().err(),
        Some(VfsError::BrokenPipe)
    );
    assert!(dir_fs.catatonic.load(Ordering::Acquire));
    assert_eq!(
        dir_fs.notify_missing_direct().err(),
        Some(VfsError::NotFound)
    );
    crate::kinfo!("autofs: self-test passed (options, indirect/direct missing, expire, catatonic)");
}

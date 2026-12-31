//! Linux quotactl and quotactl_fd. Backends use kernel IDs and byte units.

pub mod tree;
mod xqm;

use super::{FileSystem, InodeKind, LocatedInode, OpenFile, Superblock, VfsError, abi};
use crate::sched::{self, cap, ns};
use crate::user::uaccess::{UserPath, UserPod, read_value, write_value};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;
use tree::Usage;
use xqm::{Q_XGETNEXTQUOTA, Q_XGETQSTAT, Q_XGETQSTATV, Q_XGETQUOTA, Q_XQUOTASYNC};

#[derive(Clone, Copy, Debug)]
pub enum Op {
    Sync,
    On {
        format: u32,
        inode: Option<u64>,
    },
    Off,
    Info,
    SetInfo {
        space_grace: Option<u32>,
        inode_grace: Option<u32>,
    },
    Get(u32),
    Next(u32),
    /// `valid` uses the six Linux QIF bits, not the XQM field mask.
    Set {
        id: u32,
        usage: Usage,
        valid: u32,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Reply {
    Done,
    Info {
        format: u32,
        space_grace: u32,
        inode_grace: u32,
        system: bool,
        enforced: bool,
        ino: u64,
        blocks: u64,
    },
    Record(u32, Usage),
}

impl From<tree::Corrupt> for VfsError {
    fn from(_: tree::Corrupt) -> Self {
        Self::IoError
    }
}

const Q_SYNC: u32 = 0x800001;
const Q_QUOTAON: u32 = 0x800002;
const Q_QUOTAOFF: u32 = 0x800003;
const Q_GETFMT: u32 = 0x800004;
const Q_GETINFO: u32 = 0x800005;
const Q_SETINFO: u32 = 0x800006;
const Q_GETQUOTA: u32 = 0x800007;
const Q_SETQUOTA: u32 = 0x800008;
const Q_GETNEXTQUOTA: u32 = 0x800009;
const IIF_ALL: u32 = 7;
const QIF_ALL: u32 = 63;
const DQF_SYS_FILE: u32 = 1 << 16;

#[repr(C)]
#[derive(Clone, Copy)]
struct DqInfo {
    space_grace: u64,
    inode_grace: u64,
    flags: u32,
    valid: u32,
}

/// if_nextdqblk uses the final four padding bytes of if_dqblk for the ID.
#[repr(C)]
#[derive(Clone, Copy)]
struct DqBlk {
    bhard: u64,
    bsoft: u64,
    space: u64,
    ihard: u64,
    isoft: u64,
    inodes: u64,
    btime: i64,
    itime: i64,
    valid: u32,
    id: u32,
}

// SAFETY: integer-only layouts with no implicit padding.
unsafe impl UserPod for DqInfo {}
unsafe impl UserPod for DqBlk {}
const _: () = {
    assert!(core::mem::size_of::<DqInfo>() == 24);
    assert!(core::mem::size_of::<DqBlk>() == 72);
};

fn map_id(kind: usize, id: u32) -> Result<u32, VfsError> {
    match kind {
        0 => ns::uid_from_user(id),
        1 => ns::gid_from_user(id),
        // There are no project-ID extents in child namespaces yet.
        _ => (id != u32::MAX && ns::current_ns_proxy().user.level == 0).then_some(id),
    }
    .ok_or(VfsError::InvalidArgument)
}

fn unmap_id(kind: usize, id: u32) -> u32 {
    let user = match kind {
        0 => ns::uid_to_user(id),
        1 => ns::gid_to_user(id),
        _ => id,
    };
    // from_kqid, not from_kqid_munged: don't return the overflow UID/GID.
    if map_id(kind, user) == Ok(id) {
        user
    } else {
        u32::MAX
    }
}

fn permitted(cmd: u32, kind: usize, id: u32) -> bool {
    match cmd {
        Q_GETFMT | Q_SYNC | Q_GETINFO | Q_XGETQSTAT | Q_XGETQSTATV | Q_XQUOTASYNC => return true,
        Q_GETQUOTA | Q_XGETQUOTA => {
            if let (Some(task), Ok(id)) = (sched::current(), map_id(kind, id)) {
                if (kind == 0 && task.euid() == id)
                    || (kind == 1 && (task.egid() == id || task.groups().contains(&id)))
                {
                    return true;
                }
            }
        }
        _ => {}
    }
    cap::current_capable(cap::CAP_SYS_ADMIN)
}

fn decode(raw: u32) -> Result<(u32, usize), VfsError> {
    let kind = (raw & 255) as usize;
    if kind >= 3 {
        return Err(VfsError::InvalidArgument);
    }
    Ok((raw >> 8, kind))
}

fn user_lookup(addr: u64) -> Result<LocatedInode, VfsError> {
    let mut path = UserPath::new();
    let at = super::resolve_at_path(abi::AT_FDCWD, path.read(addr)?)?;
    super::lookup_with_mount(
        (&at).into(),
        &super::LookupOptions {
            root: super::current_root(),
            ..Default::default()
        },
    )
}

fn superblocks() -> Vec<(Arc<dyn FileSystem>, Arc<Superblock>)> {
    // Pin one entry per backing filesystem; never call into it under the table lock.
    super::SUPERBLOCKS
        .lock()
        .iter()
        .filter_map(|(fs, sb)| Some((fs.upgrade()?, sb.upgrade()?)))
        .collect()
}

pub fn quotactl(raw: u32, special: u64, id: u32, addr: u64) -> Result<(), VfsError> {
    let (cmd, kind) = decode(raw)?;
    if special == 0 {
        if cmd != Q_SYNC {
            return Err(VfsError::NoDevice);
        }
        for (fs, sb) in superblocks() {
            if fs.quota_types() & (1 << kind) != 0 {
                let _guard = sb.quota_lock.lock();
                let _ = fs.quota(kind, Op::Sync);
            }
        }
        return Ok(());
    }
    // Resolve before taking the superblock lock, but defer any error until
    // after the device, command permissions and system-file case are known.
    let path = (cmd == Q_QUOTAON).then(|| user_lookup(addr));
    let (node, _, mount) = user_lookup(special)?;
    let meta = node.metadata()?;
    if meta.kind != InodeKind::BlockDevice {
        return Err(VfsError::NotBlockDevice);
    }
    if mount.flags & abi::MS_NODEV != 0 {
        return Err(VfsError::PermissionDenied);
    }
    let (fs, sb) = superblocks()
        .into_iter()
        .find(|(_, sb)| sb.block_dev == Some(meta.rdev))
        .ok_or(VfsError::NoDevice)?;
    dispatch(&*fs, &sb, cmd, kind, id, addr, path)
}

pub fn quotactl_fd(file: &OpenFile, raw: u32, id: u32, addr: u64) -> Result<(), VfsError> {
    let (cmd, kind) = decode(raw)?;
    let saved = file.mount.as_ref().ok_or(VfsError::NoSys)?;
    // Remount replaces the namespace entry. A detached descriptor still pins its mount.
    let mount = super::current_mount_namespace()
        .read()
        .mounts
        .iter()
        .find(|m| m.id == saved.id && m.sb.id == saved.sb.id)
        .cloned()
        .unwrap_or_else(|| saved.clone());
    // Ordinary GETQUOTA and GETNEXTQUOTA can allocate dquots, unlike XGET*.
    let write = !matches!(
        cmd,
        Q_GETFMT
            | Q_GETINFO
            | Q_SYNC
            | Q_XGETQSTAT
            | Q_XGETQSTATV
            | Q_XGETQUOTA
            | Q_XGETNEXTQUOTA
            | Q_XQUOTASYNC
    );
    if write && (mount.flags & abi::MS_RDONLY != 0 || mount.sb.read_only.load(Ordering::Acquire)) {
        return Err(VfsError::ReadOnlyFs);
    }
    dispatch(&*mount.fs, &mount.sb, cmd, kind, id, addr, None)
}

// Linux selects quota_enable/disable rather than quota_on/off for an
// entire sysfile superblock, even if the requested class is inactive.
fn system_files(fs: &dyn FileSystem, types: u8, kind: usize) -> Result<bool, VfsError> {
    for index in [kind, (kind + 1) % 3, (kind + 2) % 3] {
        if types & (1 << index) == 0 {
            continue;
        }
        match fs.quota(index, Op::Info) {
            Ok(Reply::Info { system, .. }) => return Ok(system),
            Err(VfsError::NoSuchProcess) => continue,
            Err(e) => return Err(e),
            _ => return Err(VfsError::IoError),
        }
    }
    Ok(false)
}

fn dispatch(
    fs: &dyn FileSystem,
    sb: &Superblock,
    cmd: u32,
    kind: usize,
    id: u32,
    addr: u64,
    path: Option<Result<LocatedInode, VfsError>>,
) -> Result<(), VfsError> {
    let types = fs.quota_types();
    if types == 0 {
        return Err(VfsError::NoSys);
    }
    if types & (1 << kind) == 0 {
        return Err(VfsError::InvalidArgument);
    }
    if !permitted(cmd, kind, id) {
        return Err(VfsError::NotPermitted);
    }
    // Includes XQM's partial limit read-modify-write and multi-type changes.
    let _guard = sb.quota_lock.lock();
    let op = match cmd {
        Q_SYNC => Op::Sync,
        Q_QUOTAON | Q_QUOTAOFF if system_files(fs, types, kind)? => {
            return xqm::enforcement(fs, types, cmd == Q_QUOTAON, 2 << (2 * kind));
        }
        Q_QUOTAON => {
            let inode = match path.as_ref() {
                None => None,
                Some(Ok((node, _, mount))) if mount.sb.id == sb.id => Some(node.metadata()?.ino),
                Some(Ok(_)) => return Err(VfsError::CrossDevice),
                Some(Err(e)) => return Err(*e),
            };
            Op::On { format: id, inode }
        }
        Q_QUOTAOFF => Op::Off,
        Q_GETFMT | Q_GETINFO => {
            let Reply::Info {
                format,
                space_grace,
                inode_grace,
                system,
                ..
            } = fs.quota(kind, Op::Info)?
            else {
                return Err(VfsError::IoError);
            };
            if cmd == Q_GETFMT {
                return write_value(addr, &format);
            }
            return write_value(
                addr,
                &DqInfo {
                    space_grace: space_grace.into(),
                    inode_grace: inode_grace.into(),
                    flags: if system { DQF_SYS_FILE } else { 0 },
                    valid: IIF_ALL,
                },
            );
        }
        Q_SETINFO => {
            let info = read_value::<DqInfo>(addr)?;
            if info.valid & !IIF_ALL != 0 || (info.valid & 4 != 0 && info.flags & !1 != 0) {
                return Err(VfsError::InvalidArgument);
            }
            if info.valid & 4 != 0 && info.flags & 1 != 0 {
                // ROOT_SQUASH is exclusive to vfsold; check activity first.
                fs.quota(kind, Op::Info)?;
                return Err(VfsError::InvalidArgument);
            }
            Op::SetInfo {
                space_grace: (info.valid & 1 != 0).then_some(info.space_grace as u32),
                inode_grace: (info.valid & 2 != 0).then_some(info.inode_grace as u32),
            }
        }
        Q_GETQUOTA | Q_GETNEXTQUOTA => {
            let id = map_id(kind, id)?;
            let next = cmd == Q_GETNEXTQUOTA;
            let Reply::Record(found, u) =
                fs.quota(kind, if next { Op::Next(id) } else { Op::Get(id) })?
            else {
                return Err(VfsError::IoError);
            };
            let kib = |n: u64| n.wrapping_add(1023) >> 10;
            return write_value(
                addr,
                &DqBlk {
                    bhard: kib(u.space_hard),
                    bsoft: kib(u.space_soft),
                    space: u.space,
                    ihard: u.inode_hard,
                    isoft: u.inode_soft,
                    inodes: u.inodes,
                    btime: u.space_time,
                    itime: u.inode_time,
                    valid: QIF_ALL,
                    id: if next { unmap_id(kind, found) } else { 0 },
                },
            );
        }
        Q_SETQUOTA => {
            let d = read_value::<DqBlk>(addr)?;
            Op::Set {
                id: map_id(kind, id)?,
                valid: d.valid & QIF_ALL,
                usage: Usage {
                    space_hard: d.bhard << 10,
                    space_soft: d.bsoft << 10,
                    space: d.space,
                    inode_hard: d.ihard,
                    inode_soft: d.isoft,
                    inodes: d.inodes,
                    space_time: d.btime,
                    inode_time: d.itime,
                },
            }
        }
        Q_XQUOTASYNC if sb.read_only.load(Ordering::Acquire) => return Err(VfsError::ReadOnlyFs),
        _ => return xqm::dispatch(fs, types, kind, cmd, id, addr),
    };
    match fs.quota(kind, op) {
        // quotactl_fd supplies ERR_PTR(-EINVAL), not a NULL user pointer.
        Err(VfsError::Fault) if matches!(op, Op::On { inode: None, .. }) => {
            Err(VfsError::InvalidArgument)
        }
        Err(e) => Err(e),
        Ok(Reply::Done) => Ok(()),
        _ => Err(VfsError::IoError),
    }
}

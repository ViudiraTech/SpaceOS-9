//! Linux Q_X* quotactl commands, using ext4's generic dquot operations.

use super::{Op, Reply, map_id, tree::Usage, unmap_id};
use crate::user::uaccess::{UserPod, read_value, write_value};
use crate::vfs::{FileSystem, VfsError};

const Q_XQUOTAON: u32 = 0x5801;
const Q_XQUOTAOFF: u32 = 0x5802;
pub(super) const Q_XGETQUOTA: u32 = 0x5803;
const Q_XSETQLIM: u32 = 0x5804;
pub(super) const Q_XGETQSTAT: u32 = 0x5805;
const Q_XQUOTARM: u32 = 0x5806;
pub(super) const Q_XQUOTASYNC: u32 = 0x5807;
pub(super) const Q_XGETQSTATV: u32 = 0x5808;
pub(super) const Q_XGETNEXTQUOTA: u32 = 0x5809;

const ISOFT: u16 = 1 << 0;
const IHARD: u16 = 1 << 1;
const BSOFT: u16 = 1 << 2;
const BHARD: u16 = 1 << 3;
const RT_LIMITS: u16 = (1 << 4) | (1 << 5);
const BTIMER: u16 = 1 << 6;
const ITIMER: u16 = 1 << 7;
const RTBTIMER: u16 = 1 << 8;
const WARNS: u16 = 7 << 9;
const BCOUNT: u16 = 1 << 12;
const ICOUNT: u16 = 1 << 13;
const RTBCOUNT: u16 = 1 << 14;
const BIGTIME: u16 = 1 << 15;

/// fs_disk_quota. The realtime fields and trailing padding are unused by ext4.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DiskQuota {
    version: u8,
    flags: u8,
    mask: u16,
    id: u32,
    block_hard: u64,
    block_soft: u64,
    inode_hard: u64,
    inode_soft: u64,
    blocks: u64,
    inodes: u64,
    itimer: i32,
    btimer: i32,
    iwarns: u16,
    bwarns: u16,
    itimer_hi: i8,
    btimer_hi: i8,
    rtbtimer_hi: i8,
    pad: u8,
    realtime_and_pad: [u64; 5],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileStat {
    ino: u64,
    blocks: u64,
    nextents: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Stat {
    version: u8,
    pad1: u8,
    flags: u16,
    pad2: u32,
    files: [FileStat; 2],
    incoredqs: u32,
    btime: u32,
    itime: u32,
    rtbtime: u32,
    warn_limits: [u16; 2],
    pad3: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct StatV {
    version: u8,
    pad1: u8,
    flags: u16,
    incoredqs: u32,
    files: [FileStat; 3],
    btime: u32,
    itime: u32,
    rtbtime: u32,
    warn_limits: [u16; 3],
    pad3: u16,
    pad4: u32,
    pad2: [u64; 7],
}

// SAFETY: all fields are integers or arrays thereof, with explicit ABI padding.
unsafe impl UserPod for DiskQuota {}
unsafe impl UserPod for Stat {}
unsafe impl UserPod for StatV {}
const _: () = {
    assert!(core::mem::size_of::<DiskQuota>() == 112);
    assert!(core::mem::size_of::<Stat>() == 80);
    assert!(core::mem::size_of::<StatV>() == 160);
};

fn disk_quota(kind: usize, id: u32, usage: Usage) -> DiskQuota {
    let blocks = |bytes: u64| bytes.wrapping_add(511) >> 9;
    let mut disk = DiskQuota {
        version: 1,
        flags: [1, 4, 2][kind], // FS_USER_QUOTA, FS_GROUP_QUOTA, FS_PROJ_QUOTA
        id,
        block_hard: blocks(usage.space_hard),
        block_soft: blocks(usage.space_soft),
        inode_hard: usage.inode_hard,
        inode_soft: usage.inode_soft,
        blocks: blocks(usage.space),
        inodes: usage.inodes,
        itimer: usage.inode_time as i32,
        btimer: usage.space_time as i32,
        ..DiskQuota::default()
    };
    if disk.itimer as i64 != usage.inode_time || disk.btimer as i64 != usage.space_time {
        disk.mask = BIGTIME;
        disk.itimer_hi = (usage.inode_time >> 32) as i8;
        disk.btimer_hi = (usage.space_time >> 32) as i8;
    }
    disk
}

fn set_limit(fs: &dyn FileSystem, kind: usize, id: u32, addr: u64) -> Result<(), VfsError> {
    // Linux takes type and ID from the syscall, not the input record.
    let disk = read_value::<DiskQuota>(addr)?;
    let id = map_id(kind, id)?;
    let mut mask = disk.mask;
    if id == 0 && mask & (BTIMER | ITIMER | RTBTIMER | WARNS) != 0 {
        // dquot_set_dqinfo validates these before checking quota activity.
        if mask & (RTBTIMER | WARNS) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        fs.quota(
            kind,
            Op::SetInfo {
                space_grace: (mask & BTIMER != 0).then_some(disk.btimer as u32),
                inode_grace: (mask & ITIMER != 0).then_some(disk.itimer as u32),
            },
        )?;
        mask &= !(BTIMER | ITIMER);
    }

    // dquot_set_dqblk acquires the dquot before validating the field mask.
    // QIF groups soft and hard limits; preserve the unselected half.
    let unsupported = mask & (RT_LIMITS | RTBTIMER | WARNS | RTBCOUNT) != 0;
    let partial = |pair| mask & pair != 0 && mask & pair != pair;
    let mut usage = if unsupported || partial(BSOFT | BHARD) || partial(ISOFT | IHARD) {
        let Reply::Record(_, current) = fs.quota(kind, Op::Get(id))? else {
            return Err(VfsError::IoError);
        };
        if unsupported {
            return Err(VfsError::InvalidArgument);
        }
        current
    } else {
        Usage::default()
    };
    let timer = |lo: i32, hi: i8| {
        if mask & BIGTIME != 0 {
            ((hi as i64) << 32) | lo as u32 as i64
        } else {
            lo as i64
        }
    };
    if mask & BSOFT != 0 {
        usage.space_soft = disk.block_soft << 9;
    }
    if mask & BHARD != 0 {
        usage.space_hard = disk.block_hard << 9;
    }
    if mask & ISOFT != 0 {
        usage.inode_soft = disk.inode_soft;
    }
    if mask & IHARD != 0 {
        usage.inode_hard = disk.inode_hard;
    }
    usage.space = disk.blocks << 9;
    usage.inodes = disk.inodes;
    usage.space_time = timer(disk.btimer, disk.btimer_hi);
    usage.inode_time = timer(disk.itimer, disk.itimer_hi);

    // Linux QIF_BLIMITS, SPACE, ILIMITS, INODES, BTIME, ITIME in bit order.
    let mut valid = 0;
    for (bit, fields) in [BSOFT | BHARD, BCOUNT, ISOFT | IHARD, ICOUNT, BTIMER, ITIMER]
        .into_iter()
        .enumerate()
    {
        if mask & fields != 0 {
            valid |= 1 << bit;
        }
    }
    // Even a grace-only update proceeds to set_dqblk with an empty mask.
    fs.quota(kind, Op::Set { id, usage, valid })?;
    Ok(())
}

fn status(
    fs: &dyn FileSystem,
    types: u8,
    kind: usize,
    versioned: bool,
    addr: u64,
) -> Result<(), VfsError> {
    if versioned && read_value::<u8>(addr)? != 1 {
        return Err(VfsError::InvalidArgument);
    }
    let mut state = StatV {
        version: 1,
        ..StatV::default()
    };
    for (index, file) in state.files.iter_mut().enumerate() {
        if types & (1 << index) == 0 {
            continue;
        }
        let reply = match fs.quota(index, Op::Info) {
            Err(VfsError::NoSuchProcess) => continue,
            result => result?,
        };
        let Reply::Info {
            space_grace,
            inode_grace,
            enforced,
            ino,
            blocks,
            ..
        } = reply
        else {
            return Err(VfsError::IoError);
        };
        state.flags |= (1 | (u16::from(enforced) << 1)) << (2 * index);
        if index == kind {
            state.btime = space_grace;
            state.itime = inode_grace;
        }
        if ino != 0 {
            file.ino = ino;
            file.blocks = blocks;
            file.nextents = 1; // dquot_get_state doesn't know the real count.
        }
    }
    if state.flags == 0 {
        return Err(VfsError::NoSys);
    }
    if versioned {
        return write_value(addr, &state);
    }
    // The old layout shares the group slot with project quotas.
    let [user, group, project] = state.files;
    let second = if state.flags & (1 << 2) == 0 {
        project
    } else {
        group
    };
    let old = Stat {
        version: 1,
        flags: state.flags,
        files: [user, second],
        btime: state.btime,
        itime: state.itime,
        ..Stat::default()
    };
    write_value(addr, &old)
}

// dquot_quota_enable/disable only exist for system quota files. Accounting
// stays on for the lifetime of the mount; only enforcement may change.
pub(super) fn enforcement(
    fs: &dyn FileSystem,
    types: u8,
    enable: bool,
    mut flags: u32,
) -> Result<(), VfsError> {
    const ACCOUNTING: u32 = 0x15;
    let mut active = 0u32;
    let mut enforced = 0u32;
    for kind in 0..3 {
        if types & (1 << kind) == 0 {
            continue;
        }
        match fs.quota(kind, Op::Info) {
            Ok(Reply::Info {
                system: true,
                enforced: on,
                ..
            }) => {
                let bit = 2 << (kind * 2);
                active |= bit;
                if on {
                    enforced |= bit;
                }
            }
            Ok(Reply::Info { .. }) => return Err(VfsError::NoSys),
            Err(VfsError::NoSuchProcess) => continue,
            Err(e) => return Err(e),
            _ => return Err(VfsError::IoError),
        }
    }
    if active == 0 {
        return Err(VfsError::NoSys);
    }
    if enable {
        flags &= !ACCOUNTING;
        if flags == 0 {
            return Err(VfsError::InvalidArgument);
        }
        for kind in 0..3 {
            let bit = 2 << (kind * 2);
            if flags & bit == 0 {
                continue;
            }
            if active & bit == 0 {
                return Err(VfsError::InvalidArgument);
            }
            if enforced & bit != 0 {
                return Err(VfsError::AlreadyExists);
            }
        }
    } else {
        if flags & ACCOUNTING != 0 {
            return Err(VfsError::NotSupported);
        }
        flags &= !(ACCOUNTING << 1) | enforced;
        if flags == 0 {
            return Err(VfsError::AlreadyExists);
        }
    }
    let on = Op::On {
        format: 0,
        inode: None,
    };
    let (op, undo) = if enable { (on, Op::Off) } else { (Op::Off, on) };
    for kind in 0..3 {
        if flags & (2 << (2 * kind)) == 0 {
            continue;
        }
        if let Err(e) = fs.quota(kind, op) {
            for prior in (0..kind).rev() {
                if flags & (2 << (2 * prior)) != 0 {
                    let _ = fs.quota(prior, undo);
                }
            }
            return Err(e);
        }
    }
    Ok(())
}

pub(super) fn dispatch(
    fs: &dyn FileSystem,
    types: u8,
    kind: usize,
    cmd: u32,
    id: u32,
    addr: u64,
) -> Result<(), VfsError> {
    match cmd {
        Q_XQUOTAON | Q_XQUOTAOFF => {
            enforcement(fs, types, cmd == Q_XQUOTAON, read_value::<u32>(addr)?)
        }
        Q_XQUOTARM => {
            // Linux copies flags before checking for rm_xquota.
            read_value::<u32>(addr)?;
            Err(VfsError::NoSys)
        }
        Q_XQUOTASYNC => Ok(()), // Outer layer has already checked read-only.
        Q_XGETQSTAT | Q_XGETQSTATV => status(fs, types, kind, cmd == Q_XGETQSTATV, addr),
        Q_XSETQLIM => set_limit(fs, kind, id, addr),
        Q_XGETQUOTA | Q_XGETNEXTQUOTA => {
            let mapped = map_id(kind, id)?;
            let next = cmd == Q_XGETNEXTQUOTA;
            let op = if next {
                Op::Next(mapped)
            } else {
                Op::Get(mapped)
            };
            let Reply::Record(found, usage) = fs.quota(kind, op)? else {
                return Err(VfsError::IoError);
            };
            let output = if next { unmap_id(kind, found) } else { id };
            write_value(addr, &disk_quota(kind, output, usage))
        }
        _ => Err(VfsError::InvalidArgument),
    }
}

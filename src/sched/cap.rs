/*
 *
 *       src/sched/cap.rs
 *       Linux POSIX capabilities (capabilities(7), security/commoncap.c)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Full Linux POSIX capability model: `CapSet`, `FileCaps` (`security.capability`
//! v1/v2/v3 xattr), UID-change emulation (`cap_emulate_setxuid`), `execve`
//! capability transitions, `capget(2)`/`capset(2)`, and `prctl(2)` controls.

use alloc::{format, string::String};

use super::{self as sched, TaskRef};
use crate::{
    user::uaccess,
    vfs::{VfsError, abi},
};

// ------------------------------------------------------------------ Linux CAP_* constants (0..=40)

pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_DAC_READ_SEARCH: u32 = 2;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_LINUX_IMMUTABLE: u32 = 9;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_BROADCAST: u32 = 11;
pub const CAP_NET_ADMIN: u32 = 12;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_IPC_LOCK: u32 = 14;
pub const CAP_IPC_OWNER: u32 = 15;
pub const CAP_SYS_MODULE: u32 = 16;
pub const CAP_SYS_RAWIO: u32 = 17;
pub const CAP_SYS_CHROOT: u32 = 18;
pub const CAP_SYS_PTRACE: u32 = 19;
pub const CAP_SYS_PACCT: u32 = 20;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_SYS_BOOT: u32 = 22;
pub const CAP_SYS_NICE: u32 = 23;
pub const CAP_SYS_RESOURCE: u32 = 24;
pub const CAP_SYS_TIME: u32 = 25;
pub const CAP_SYS_TTY_CONFIG: u32 = 26;
pub const CAP_MKNOD: u32 = 27;
pub const CAP_LEASE: u32 = 28;
pub const CAP_AUDIT_WRITE: u32 = 29;
pub const CAP_AUDIT_CONTROL: u32 = 30;
pub const CAP_SETFCAP: u32 = 31;
pub const CAP_MAC_OVERRIDE: u32 = 32;
pub const CAP_MAC_ADMIN: u32 = 33;
pub const CAP_SYSLOG: u32 = 34;
pub const CAP_WAKE_ALARM: u32 = 35;
pub const CAP_BLOCK_SUSPEND: u32 = 36;
pub const CAP_AUDIT_READ: u32 = 37;
pub const CAP_PERFMON: u32 = 38;
pub const CAP_BPF: u32 = 39;
pub const CAP_CHECKPOINT_RESTORE: u32 = 40;

pub const CAP_LAST_CAP: u32 = 40;
pub const CAP_FULL_SET: u64 = (1u64 << (CAP_LAST_CAP + 1)) - 1;

/// Filesystem capabilities affected by `setfsuid(2)` transitions (Linux `CAP_FS_MASK`).
pub const CAP_FS_MASK: u64 = cap_bit(CAP_CHOWN)
    | cap_bit(CAP_DAC_OVERRIDE)
    | cap_bit(CAP_DAC_READ_SEARCH)
    | cap_bit(CAP_FOWNER)
    | cap_bit(CAP_FSETID)
    | cap_bit(CAP_MAC_OVERRIDE);

/// Return the single-bit mask for `cap`, or `0` if out of range.
pub const fn cap_bit(cap: u32) -> u64 {
    if cap <= CAP_LAST_CAP { 1u64 << cap } else { 0 }
}

// ------------------------------------------------------------------ Securebits & prctl constants

pub const SECBIT_NOROOT: u32 = 1 << 0;
pub const SECBIT_NOROOT_LOCKED: u32 = 1 << 1;
pub const SECBIT_NO_SETUID_FIXUP: u32 = 1 << 2;
pub const SECBIT_NO_SETUID_FIXUP_LOCKED: u32 = 1 << 3;
pub const SECBIT_KEEP_CAPS: u32 = 1 << 4;
pub const SECBIT_KEEP_CAPS_LOCKED: u32 = 1 << 5;
pub const SECBIT_NO_CAP_AMBIENT_RAISE: u32 = 1 << 6;
pub const SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED: u32 = 1 << 7;

pub const SECURE_ALL_BITS: u32 =
    SECBIT_NOROOT | SECBIT_NO_SETUID_FIXUP | SECBIT_KEEP_CAPS | SECBIT_NO_CAP_AMBIENT_RAISE;
pub const SECURE_ALL_LOCKS: u32 = SECURE_ALL_BITS << 1;
pub const SECURE_VALID_MASK: u32 = SECURE_ALL_BITS | SECURE_ALL_LOCKS;

pub const PR_GET_KEEPCAPS: u64 = 7;
pub const PR_SET_KEEPCAPS: u64 = 8;
pub const PR_CAPBSET_READ: u64 = 23;
pub const PR_CAPBSET_DROP: u64 = 24;
pub const PR_GET_SECUREBITS: u64 = 27;
pub const PR_SET_SECUREBITS: u64 = 28;
pub const PR_CAP_AMBIENT: u64 = 47;

pub const PR_CAP_AMBIENT_IS_SET: u64 = 1;
pub const PR_CAP_AMBIENT_RAISE: u64 = 2;
pub const PR_CAP_AMBIENT_LOWER: u64 = 3;
pub const PR_CAP_AMBIENT_CLEAR_ALL: u64 = 4;

// Linux capget(2)/capset(2) ABI versions (include/uapi/linux/capability.h).
pub const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
pub const LINUX_CAPABILITY_VERSION_2: u32 = 0x2007_1026;
pub const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

// Linux VFS file capability xattr constants (`security.capability`).
pub const XATTR_NAME_CAPS: &str = "security.capability";
pub const VFS_CAP_FLAGS_EFFECTIVE: u32 = 0x0000_0001;
pub const VFS_CAP_REVISION_MASK: u32 = 0xFF00_0000;
pub const VFS_CAP_REVISION_1: u32 = 0x0100_0000;
pub const VFS_CAP_REVISION_2: u32 = 0x0200_0000;
pub const VFS_CAP_REVISION_3: u32 = 0x0300_0000;

// ------------------------------------------------------------------ CapSet

/// Per-task POSIX capability sets and securebits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapSet {
    pub effective: u64,
    pub permitted: u64,
    pub inheritable: u64,
    pub bounding: u64,
    pub ambient: u64,
    pub securebits: u32,
}

impl Default for CapSet {
    fn default() -> Self {
        Self::root()
    }
}

impl CapSet {
    /// Initial capability set for root (UID 0): full effective/permitted/bounding,
    /// empty inheritable and ambient.
    pub const fn root() -> Self {
        Self {
            effective: CAP_FULL_SET,
            permitted: CAP_FULL_SET,
            inheritable: 0,
            bounding: CAP_FULL_SET,
            ambient: 0,
            securebits: 0,
        }
    }

    /// Unprivileged capability set: zero eff/perm/inh/amb, full bounding set.
    pub const fn empty() -> Self {
        Self {
            effective: 0,
            permitted: 0,
            inheritable: 0,
            bounding: CAP_FULL_SET,
            ambient: 0,
            securebits: 0,
        }
    }

    /// Test whether capability `cap` is active in the effective set.
    pub const fn has(&self, cap: u32) -> bool {
        cap <= CAP_LAST_CAP && (self.effective & (1u64 << cap)) != 0
    }

    pub const fn has_permitted(&self, cap: u32) -> bool {
        cap <= CAP_LAST_CAP && (self.permitted & (1u64 << cap)) != 0
    }

    pub const fn has_bounding(&self, cap: u32) -> bool {
        cap <= CAP_LAST_CAP && (self.bounding & (1u64 << cap)) != 0
    }

    pub const fn keepcaps(&self) -> bool {
        (self.securebits & SECBIT_KEEP_CAPS) != 0
    }

    /// Format Linux `/proc/<pid>/status` capability lines.
    pub fn format_proc_status(&self) -> String {
        format!(
            "CapInh:\t{:016x}\nCapPrm:\t{:016x}\nCapEff:\t{:016x}\nCapBnd:\t{:016x}\nCapAmb:\t{:016x}\n",
            self.inheritable & CAP_FULL_SET,
            self.permitted & CAP_FULL_SET,
            self.effective & CAP_FULL_SET,
            self.bounding & CAP_FULL_SET,
            self.ambient & CAP_FULL_SET,
        )
    }
}

// ------------------------------------------------------------------ FileCaps (security.capability)

/// Decoded Linux `security.capability` extended attribute (v1, v2, or v3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileCaps {
    pub permitted: u64,
    pub inheritable: u64,
    pub effective: bool,
    pub rootid: u32,
}

impl FileCaps {
    /// Parse raw bytes from a `security.capability` xattr (v1: 12B, v2: 20B, v3: 24B).
    pub fn from_xattr(bytes: &[u8]) -> Result<Self, VfsError> {
        if bytes.len() < 12 {
            return Err(VfsError::InvalidArgument);
        }
        let read_le32 = |offset: usize| -> u32 {
            u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ])
        };
        let magic_etc = read_le32(0);
        let revision = magic_etc & VFS_CAP_REVISION_MASK;
        let effective = (magic_etc & VFS_CAP_FLAGS_EFFECTIVE) != 0;
        let perm_lo = u64::from(read_le32(4));
        let inh_lo = u64::from(read_le32(8));

        match revision {
            VFS_CAP_REVISION_1 => {
                if bytes.len() != 12 {
                    return Err(VfsError::InvalidArgument);
                }
                Ok(Self {
                    permitted: perm_lo & CAP_FULL_SET,
                    inheritable: inh_lo & CAP_FULL_SET,
                    effective,
                    rootid: 0,
                })
            }
            VFS_CAP_REVISION_2 => {
                if bytes.len() != 20 {
                    return Err(VfsError::InvalidArgument);
                }
                let perm_hi = u64::from(read_le32(12));
                let inh_hi = u64::from(read_le32(16));
                Ok(Self {
                    permitted: (perm_lo | (perm_hi << 32)) & CAP_FULL_SET,
                    inheritable: (inh_lo | (inh_hi << 32)) & CAP_FULL_SET,
                    effective,
                    rootid: 0,
                })
            }
            VFS_CAP_REVISION_3 => {
                if bytes.len() != 24 {
                    return Err(VfsError::InvalidArgument);
                }
                let perm_hi = u64::from(read_le32(12));
                let inh_hi = u64::from(read_le32(16));
                let rootid = read_le32(20);
                Ok(Self {
                    permitted: (perm_lo | (perm_hi << 32)) & CAP_FULL_SET,
                    inheritable: (inh_lo | (inh_hi << 32)) & CAP_FULL_SET,
                    effective,
                    rootid,
                })
            }
            _ => Err(VfsError::InvalidArgument),
        }
    }

    /// Encode as Linux `security.capability` v2 xattr (20 bytes).
    pub fn to_xattr_v2(&self) -> [u8; 20] {
        let mut out = [0u8; 20];
        let magic = VFS_CAP_REVISION_2
            | if self.effective {
                VFS_CAP_FLAGS_EFFECTIVE
            } else {
                0
            };
        out[0..4].copy_from_slice(&magic.to_le_bytes());
        out[4..8].copy_from_slice(&(self.permitted as u32).to_le_bytes());
        out[8..12].copy_from_slice(&(self.inheritable as u32).to_le_bytes());
        out[12..16].copy_from_slice(&((self.permitted >> 32) as u32).to_le_bytes());
        out[16..20].copy_from_slice(&((self.inheritable >> 32) as u32).to_le_bytes());
        out
    }

    /// Encode as Linux `security.capability` v3 xattr (24 bytes, namespace-aware).
    pub fn to_xattr_v3(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        let magic = VFS_CAP_REVISION_3
            | if self.effective {
                VFS_CAP_FLAGS_EFFECTIVE
            } else {
                0
            };
        out[0..4].copy_from_slice(&magic.to_le_bytes());
        out[4..8].copy_from_slice(&(self.permitted as u32).to_le_bytes());
        out[8..12].copy_from_slice(&(self.inheritable as u32).to_le_bytes());
        out[12..16].copy_from_slice(&((self.permitted >> 32) as u32).to_le_bytes());
        out[16..20].copy_from_slice(&((self.inheritable >> 32) as u32).to_le_bytes());
        out[20..24].copy_from_slice(&self.rootid.to_le_bytes());
        out
    }

    pub const fn is_empty(&self) -> bool {
        self.permitted == 0 && self.inheritable == 0 && !self.effective
    }
}

// ------------------------------------------------------------------ Linux transition rules

/// Exact Linux `cap_emulate_setxuid` (`security/commoncap.c`).
///
/// Adjusts `effective`, `permitted`, and `ambient` when real/effective/saved
/// UIDs cross between 0 (root) and non-zero, respecting `SECBIT_NO_SETUID_FIXUP`
/// and `keepcaps` / `SECBIT_KEEP_CAPS`.
#[allow(clippy::too_many_arguments)]
pub fn apply_uid_change(
    caps: &mut CapSet,
    old_euid: u32,
    old_uid: u32,
    old_suid: u32,
    new_euid: u32,
    new_uid: u32,
    new_suid: u32,
    keepcaps: bool,
) {
    if (caps.securebits & SECBIT_NO_SETUID_FIXUP) != 0 {
        return;
    }

    let had_root = old_uid == 0 || old_euid == 0 || old_suid == 0;
    let has_root = new_uid == 0 || new_euid == 0 || new_suid == 0;

    if had_root && !has_root {
        let keep = keepcaps || (caps.securebits & SECBIT_KEEP_CAPS) != 0;
        if !keep {
            caps.permitted = 0;
            caps.effective = 0;
        }
        // Always clear ambient when dropping all root UIDs.
        caps.ambient = 0;
    }

    if old_euid == 0 && new_euid != 0 {
        caps.effective = 0;
    } else if old_euid != 0 && new_euid == 0 {
        caps.effective = caps.permitted;
    }
}

/// Linux `setfsuid(2)` capability fixup (`cap_task_fix_setuid` fsuid path).
pub fn apply_fsuid_change(caps: &mut CapSet, old_fsuid: u32, new_fsuid: u32) {
    if (caps.securebits & SECBIT_NO_SETUID_FIXUP) != 0 {
        return;
    }
    if old_fsuid == 0 && new_fsuid != 0 {
        caps.effective &= !CAP_FS_MASK;
    } else if old_fsuid != 0 && new_fsuid == 0 {
        caps.effective |= caps.permitted & CAP_FS_MASK;
    }
}

/// Exact Linux `capabilities(7)` `execve(2)` transition (`cap_bprm_creds_from_file`).
///
/// Equations:
/// - `pA' = (file is privileged) ? 0 : pA`
/// - `pP' = (X & fP) | (pI & fI) | pA'`   (where `X = pB`)
/// - `pE' = fE ? pP' : pA'`
/// - `pI' = pI`, `pB' = pB`
/// - When `no_new_privs` is set, `pP'` is clamped to `old_pP`.
pub fn apply_exec(
    caps: &mut CapSet,
    new_euid: u32,
    new_uid: u32,
    file_caps: Option<FileCaps>,
    no_new_privs: bool,
) {
    let old_p = caps.permitted & CAP_FULL_SET;
    let old_i = caps.inheritable & CAP_FULL_SET;
    let old_b = caps.bounding & CAP_FULL_SET;
    let old_a = caps.ambient & old_p & old_i & CAP_FULL_SET;

    let has_fcaps = file_caps.is_some_and(|fc| !fc.is_empty());
    let privileged_file = has_fcaps || new_euid != new_uid;

    let mut new_a = if privileged_file { 0 } else { old_a };

    let (mut new_p, mut new_e) = if let Some(fc) = file_caps.filter(|fc| !fc.is_empty()) {
        let f_p = fc.permitted & CAP_FULL_SET;
        let f_i = fc.inheritable & CAP_FULL_SET;
        let p = ((old_i & f_i) | (f_p & old_b) | new_a) & CAP_FULL_SET;
        let e = if fc.effective { p } else { new_a };
        (p, e)
    } else {
        let noroot = (caps.securebits & SECBIT_NOROOT) != 0;
        if !noroot && (new_euid == 0 || new_uid == 0) {
            let p = (old_i | old_b) & CAP_FULL_SET;
            let e = if new_euid == 0 { p } else { new_a };
            (p, e)
        } else {
            (new_a, new_a)
        }
    };

    if no_new_privs {
        new_p &= old_p;
        new_e &= new_p;
        new_a &= new_p;
    }

    caps.permitted = new_p & CAP_FULL_SET;
    caps.effective = new_e & caps.permitted;
    caps.inheritable = old_i;
    caps.bounding = old_b;
    caps.ambient = new_a & caps.permitted & caps.inheritable;
    if (caps.securebits & SECBIT_KEEP_CAPS_LOCKED) == 0 {
        caps.securebits &= !SECBIT_KEEP_CAPS;
    }
}

// ------------------------------------------------------------------ Pure validators (syscall + self_test)

/// Validate and compute the new `CapSet` for `capset(2)` per Linux
/// `security/commoncap.c` `cap_capset`.
pub fn validate_and_apply_capset(
    old: &CapSet,
    new_effective: u64,
    new_permitted: u64,
    new_inheritable: u64,
) -> Result<CapSet, VfsError> {
    // Reject any capability bits outside the valid Linux set if trying to add them.
    if (new_permitted & !old.permitted) != 0 {
        return Err(VfsError::NotPermitted);
    }
    if (new_effective & !new_permitted) != 0 {
        return Err(VfsError::NotPermitted);
    }
    if (new_inheritable & !(old.inheritable | old.permitted)) != 0 && !old.has(CAP_SETPCAP) {
        return Err(VfsError::NotPermitted);
    }
    if (new_inheritable & !(old.inheritable | old.bounding)) != 0 {
        return Err(VfsError::NotPermitted);
    }

    let permitted = new_permitted & CAP_FULL_SET;
    let effective = new_effective & CAP_FULL_SET;
    let inheritable = new_inheritable & CAP_FULL_SET;
    let ambient = old.ambient & permitted & inheritable;

    Ok(CapSet {
        effective,
        permitted,
        inheritable,
        bounding: old.bounding,
        ambient,
        securebits: old.securebits,
    })
}

/// Pure bounding-set drop helper (`PR_CAPBSET_DROP`).
pub fn drop_bounding(caps: &mut CapSet, cap: u32) -> Result<(), VfsError> {
    if cap > CAP_LAST_CAP {
        return Err(VfsError::InvalidArgument);
    }
    if !caps.has(CAP_SETPCAP) {
        return Err(VfsError::NotPermitted);
    }
    caps.bounding &= !cap_bit(cap);
    Ok(())
}

/// Pure ambient capability mutation helper (`PR_CAP_AMBIENT`).
pub fn apply_ambient(caps: &mut CapSet, op: u64, cap: u64) -> Result<i64, VfsError> {
    match op {
        PR_CAP_AMBIENT_IS_SET => {
            if cap > u64::from(CAP_LAST_CAP) {
                return Err(VfsError::InvalidArgument);
            }
            Ok(i64::from((caps.ambient & (1u64 << cap)) != 0))
        }
        PR_CAP_AMBIENT_RAISE => {
            if cap > u64::from(CAP_LAST_CAP) {
                return Err(VfsError::InvalidArgument);
            }
            if (caps.securebits & SECBIT_NO_CAP_AMBIENT_RAISE) != 0 {
                return Err(VfsError::NotPermitted);
            }
            let bit = 1u64 << cap;
            if (caps.permitted & bit) == 0 || (caps.inheritable & bit) == 0 {
                return Err(VfsError::NotPermitted);
            }
            caps.ambient |= bit;
            Ok(0)
        }
        PR_CAP_AMBIENT_LOWER => {
            if cap > u64::from(CAP_LAST_CAP) {
                return Err(VfsError::InvalidArgument);
            }
            caps.ambient &= !(1u64 << cap);
            Ok(0)
        }
        PR_CAP_AMBIENT_CLEAR_ALL => {
            if cap != 0 {
                return Err(VfsError::InvalidArgument);
            }
            caps.ambient = 0;
            Ok(0)
        }
        _ => Err(VfsError::InvalidArgument),
    }
}

/// Pure securebits validator (`PR_SET_SECUREBITS`).
pub fn apply_securebits(caps: &mut CapSet, bits: u64) -> Result<(), VfsError> {
    if !caps.has(CAP_SETPCAP) {
        return Err(VfsError::NotPermitted);
    }
    if (bits & !u64::from(SECURE_VALID_MASK)) != 0 {
        return Err(VfsError::NotPermitted);
    }
    let new_bits = bits as u32;
    let old_bits = caps.securebits;
    // Existing lock bits cannot be cleared.
    if ((old_bits & SECURE_ALL_LOCKS) & !new_bits) != 0 {
        return Err(VfsError::NotPermitted);
    }
    // Any bit whose lock is already set in old_bits cannot be toggled.
    let locked_value_bits = (old_bits & SECURE_ALL_LOCKS) >> 1;
    if ((old_bits ^ new_bits) & locked_value_bits) != 0 {
        return Err(VfsError::NotPermitted);
    }
    caps.securebits = new_bits;
    Ok(())
}

// ------------------------------------------------------------------ Task & syscall entry points

fn current_task() -> Result<TaskRef, i64> {
    sched::current().ok_or(-abi::ESRCH)
}

/// Linux `capable`: whether the current task holds capability `cap` over the
/// whole system, which takes the initial user namespace. Kernel boot context
/// without a scheduled user task defaults to `true`.
pub fn current_capable(cap: u32) -> bool {
    ns_capable(&super::ns::init_user_ns(), cap)
}

/// Linux `ns_capable` for the namespace that the current task is in.
pub fn current_ns_capable(cap: u32) -> bool {
    cap <= CAP_LAST_CAP && sched::current().is_none_or(|task| task.caps().has(cap))
}

/// Linux `ns_capable`: whether the current task holds `cap` over what belongs to
/// the user namespace `target`. Anyone can create a user namespace and has all
/// capabilities there, which must not reach any further.
pub fn ns_capable(target: &super::ns::UserNamespace, cap: u32) -> bool {
    sched::current().is_none_or(|task| task_ns_capable(&task, target, cap))
        && cap <= CAP_LAST_CAP
}

pub(crate) fn task_ns_capable(
    task: &sched::TaskRef,
    target: &super::ns::UserNamespace,
    cap: u32,
) -> bool {
    if cap > CAP_LAST_CAP {
        return false;
    }
    let (caps, euid, own) = {
        let task = task.lock();
        (task.caps, task.creds.euid, task.ns_proxy.user.clone())
    };
    let mut namespace = target;
    loop {
        if namespace.id == own.id {
            return caps.has(cap);
        }
        if namespace.level <= own.level {
            return false;
        }
        let Some(parent) = &namespace.parent else {
            return false;
        };
        // The creator of a namespace has every capability in it.
        if parent.id == own.id && namespace.owner_uid == euid {
            return true;
        }
        namespace = parent;
    }
}

fn cap_version_words(version: u32) -> Option<usize> {
    match version {
        LINUX_CAPABILITY_VERSION_1 => Some(1),
        LINUX_CAPABILITY_VERSION_2 | LINUX_CAPABILITY_VERSION_3 => Some(2),
        _ => None,
    }
}

/// Linux `capget(2)` implementing `_LINUX_CAPABILITY_VERSION_1/2/3`.
pub fn sys_capget(header_ptr: u64, data_ptr: u64) -> i64 {
    let head: [u32; 2] = match uaccess::read_value(header_ptr) {
        Ok(h) => h,
        Err(err) => return err.to_errno(),
    };
    let Some(words) = cap_version_words(head[0]) else {
        if let Err(err) = uaccess::write_value(header_ptr, &[LINUX_CAPABILITY_VERSION_3, head[1]]) {
            return err.to_errno();
        }
        return if data_ptr == 0 { 0 } else { -abi::EINVAL };
    };
    if data_ptr == 0 {
        return 0;
    }

    let pid = head[1] as i32;
    if pid < 0 {
        return -abi::EINVAL;
    }
    let target = if pid == 0 {
        match sched::current() {
            Some(task) => task,
            None => return -abi::ESRCH,
        }
    } else {
        let pid_u64 = pid as u64;
        match sched::find_by_ltid(pid_u64) {
            Some(task) => task,
            None => return -abi::ESRCH,
        }
    };

    let caps = target.caps();
    let word_data: [[u32; 3]; 2] = [
        [
            caps.effective as u32,
            caps.permitted as u32,
            caps.inheritable as u32,
        ],
        [
            (caps.effective >> 32) as u32,
            (caps.permitted >> 32) as u32,
            (caps.inheritable >> 32) as u32,
        ],
    ];
    for (idx, triple) in word_data.iter().take(words).enumerate() {
        if let Err(err) = uaccess::write_value(data_ptr + (idx as u64) * 12, triple) {
            return err.to_errno();
        }
    }
    0
}

/// Linux `capset(2)` implementing `_LINUX_CAPABILITY_VERSION_1/2/3`.
pub fn sys_capset(header_ptr: u64, data_ptr: u64) -> i64 {
    let head: [u32; 2] = match uaccess::read_value(header_ptr) {
        Ok(h) => h,
        Err(err) => return err.to_errno(),
    };
    let Some(words) = cap_version_words(head[0]) else {
        let _ = uaccess::write_value(header_ptr, &[LINUX_CAPABILITY_VERSION_3, head[1]]);
        return -abi::EINVAL;
    };
    if data_ptr == 0 {
        return -abi::EFAULT;
    }

    let task = match current_task() {
        Ok(t) => t,
        Err(err) => return err,
    };
    let pid = head[1] as i32;
    if pid < 0 {
        return -abi::EPERM;
    }
    if pid != 0 {
        let stats = task.stats();
        let pid_u64 = pid as u64;
        if pid_u64 != stats.ltid && pid_u64 != stats.tid {
            return -abi::EPERM;
        }
    }

    let w0: [u32; 3] = match uaccess::read_value(data_ptr) {
        Ok(v) => v,
        Err(err) => return err.to_errno(),
    };
    let w1: [u32; 3] = if words == 2 {
        match uaccess::read_value(data_ptr + 12) {
            Ok(v) => v,
            Err(err) => return err.to_errno(),
        }
    } else {
        [0, 0, 0]
    };

    let new_eff = u64::from(w0[0]) | (u64::from(w1[0]) << 32);
    let new_perm = u64::from(w0[1]) | (u64::from(w1[1]) << 32);
    let new_inh = u64::from(w0[2]) | (u64::from(w1[2]) << 32);

    let old = task.caps();
    match validate_and_apply_capset(&old, new_eff, new_perm, new_inh) {
        Ok(updated) => {
            task.set_caps(updated);
            0
        }
        Err(err) => err.to_errno(),
    }
}

/// `prctl(PR_CAPBSET_READ, cap)`.
pub fn prctl_capbset_read(cap: u64) -> i64 {
    if cap > u64::from(CAP_LAST_CAP) {
        return -abi::EINVAL;
    }
    let caps = sched::current()
        .map(|task| task.caps())
        .unwrap_or_else(CapSet::root);
    i64::from(caps.has_bounding(cap as u32))
}

/// `prctl(PR_CAPBSET_DROP, cap)`.
pub fn prctl_capbset_drop(cap: u64) -> i64 {
    if cap > u64::from(CAP_LAST_CAP) {
        return -abi::EINVAL;
    }
    let task = match current_task() {
        Ok(t) => t,
        Err(err) => return err,
    };
    let mut caps = task.caps();
    match drop_bounding(&mut caps, cap as u32) {
        Ok(()) => {
            task.set_caps(caps);
            0
        }
        Err(err) => err.to_errno(),
    }
}

/// `prctl(PR_CAP_AMBIENT, op, cap, 0, 0)`.
pub fn prctl_cap_ambient(op: u64, cap: u64) -> i64 {
    let task = match current_task() {
        Ok(t) => t,
        Err(err) => return err,
    };
    let mut caps = task.caps();
    match apply_ambient(&mut caps, op, cap) {
        Ok(ret) => {
            task.set_caps(caps);
            ret
        }
        Err(err) => err.to_errno(),
    }
}

/// `prctl(PR_GET_SECUREBITS)`.
pub fn prctl_get_securebits() -> i64 {
    let caps = sched::current()
        .map(|task| task.caps())
        .unwrap_or_else(CapSet::root);
    i64::from(caps.securebits)
}

/// `prctl(PR_SET_SECUREBITS, bits)`.
pub fn prctl_set_securebits(bits: u64) -> i64 {
    let task = match current_task() {
        Ok(t) => t,
        Err(err) => return err,
    };
    let mut caps = task.caps();
    match apply_securebits(&mut caps, bits) {
        Ok(()) => {
            task.set_caps(caps);
            0
        }
        Err(err) => err.to_errno(),
    }
}

/// `prctl(PR_GET_KEEPCAPS)`.
pub fn prctl_get_keepcaps() -> i64 {
    let caps = sched::current()
        .map(|task| task.caps())
        .unwrap_or_else(CapSet::root);
    i64::from(caps.keepcaps())
}

/// `prctl(PR_SET_KEEPCAPS, val)`.
pub fn prctl_set_keepcaps(val: u64) -> i64 {
    if val > 1 {
        return -abi::EINVAL;
    }
    let task = match current_task() {
        Ok(t) => t,
        Err(err) => return err,
    };
    let mut caps = task.caps();
    if (caps.securebits & SECBIT_KEEP_CAPS_LOCKED) != 0 {
        return -abi::EPERM;
    }
    if val == 1 {
        caps.securebits |= SECBIT_KEEP_CAPS;
    } else {
        caps.securebits &= !SECBIT_KEEP_CAPS;
    }
    task.set_caps(caps);
    0
}

// ------------------------------------------------------------------ Self-test

pub fn self_test() {
    // 1. CapSet::root() and CapSet::empty().
    let root = CapSet::root();
    assert!(root.has(CAP_CHOWN));
    assert!(root.has(CAP_SYS_ADMIN));
    assert!(root.has(CAP_NET_BIND_SERVICE));
    assert!(root.has(CAP_BPF));
    assert!(root.has(CAP_CHECKPOINT_RESTORE));
    assert!(!root.has(CAP_LAST_CAP + 1));
    assert_eq!(root.inheritable, 0);
    assert_eq!(root.ambient, 0);

    let empty = CapSet::empty();
    assert!(!empty.has(CAP_SYS_ADMIN));
    assert_eq!(empty.permitted, 0);
    assert_eq!(empty.bounding, CAP_FULL_SET);

    // 2. apply_uid_change (setuid drop, keepcaps, seteuid toggle).
    let mut c = CapSet::root();
    apply_uid_change(&mut c, 0, 0, 0, 1000, 1000, 1000, false);
    assert_eq!(c.effective, 0);
    assert_eq!(c.permitted, 0);
    assert_eq!(c.ambient, 0);

    let mut c_keep = CapSet::root();
    apply_uid_change(&mut c_keep, 0, 0, 0, 1000, 1000, 1000, true);
    assert_eq!(c_keep.effective, 0);
    assert_eq!(c_keep.permitted, CAP_FULL_SET);

    let mut c_euid = CapSet::root();
    apply_uid_change(&mut c_euid, 0, 0, 0, 1000, 0, 0, false);
    assert_eq!(c_euid.effective, 0);
    assert_eq!(c_euid.permitted, CAP_FULL_SET);
    apply_uid_change(&mut c_euid, 1000, 0, 0, 0, 0, 0, false);
    assert_eq!(c_euid.effective, CAP_FULL_SET);

    // 3. FileCaps security.capability v2 & v3 xattr roundtrip.
    let fcaps = FileCaps {
        permitted: cap_bit(CAP_NET_BIND_SERVICE) | cap_bit(CAP_NET_RAW),
        inheritable: cap_bit(CAP_NET_BIND_SERVICE),
        effective: true,
        rootid: 1000,
    };
    let v2_bytes = fcaps.to_xattr_v2();
    let parsed_v2 = FileCaps::from_xattr(&v2_bytes).expect("parse v2 fcaps");
    assert_eq!(parsed_v2.permitted, fcaps.permitted);
    assert_eq!(parsed_v2.inheritable, fcaps.inheritable);
    assert!(parsed_v2.effective);
    assert_eq!(parsed_v2.rootid, 0);

    let v3_bytes = fcaps.to_xattr_v3();
    let parsed_v3 = FileCaps::from_xattr(&v3_bytes).expect("parse v3 fcaps");
    assert_eq!(parsed_v3, fcaps);
    assert_eq!(
        FileCaps::from_xattr(&[0u8; 8]),
        Err(VfsError::InvalidArgument)
    );

    // 4. apply_exec: root, non-root, file caps, bounding limit, ambient, no_new_privs.
    let mut exec_root = CapSet::empty();
    apply_exec(&mut exec_root, 0, 0, None, false);
    assert_eq!(exec_root.permitted, CAP_FULL_SET);
    assert_eq!(exec_root.effective, CAP_FULL_SET);

    let mut exec_user = CapSet::root();
    apply_exec(&mut exec_user, 1000, 1000, None, false);
    assert_eq!(exec_user.permitted, 0);
    assert_eq!(exec_user.effective, 0);

    // File caps grant CAP_NET_BIND_SERVICE | CAP_NET_RAW to non-root.
    let mut exec_fcaps = CapSet::empty();
    apply_exec(&mut exec_fcaps, 1000, 1000, Some(parsed_v2), false);
    assert!(exec_fcaps.has(CAP_NET_BIND_SERVICE));
    assert!(exec_fcaps.has(CAP_NET_RAW));
    assert!(!exec_fcaps.has(CAP_SYS_ADMIN));

    // Bounding drop blocks file capability acquisition.
    let mut exec_bnd = CapSet::root();
    drop_bounding(&mut exec_bnd, CAP_NET_RAW).expect("drop CAP_NET_RAW from bset");
    assert!(!exec_bnd.has_bounding(CAP_NET_RAW));
    apply_exec(&mut exec_bnd, 1000, 1000, Some(parsed_v2), false);
    assert!(exec_bnd.has(CAP_NET_BIND_SERVICE));
    assert!(!exec_bnd.has(CAP_NET_RAW));

    // no_new_privs prevents gaining capabilities not in old permitted.
    let mut exec_nnp = CapSet::empty();
    apply_exec(&mut exec_nnp, 1000, 1000, Some(parsed_v2), true);
    assert_eq!(exec_nnp.permitted, 0);
    assert_eq!(exec_nnp.effective, 0);

    // Ambient capability survives non-privileged exec.
    let mut exec_amb = CapSet {
        effective: 0,
        permitted: cap_bit(CAP_NET_BIND_SERVICE),
        inheritable: cap_bit(CAP_NET_BIND_SERVICE),
        bounding: CAP_FULL_SET,
        ambient: 0,
        securebits: 0,
    };
    assert_eq!(
        apply_ambient(
            &mut exec_amb,
            PR_CAP_AMBIENT_RAISE,
            u64::from(CAP_NET_BIND_SERVICE)
        ),
        Ok(0)
    );
    assert_eq!(
        apply_ambient(
            &mut exec_amb,
            PR_CAP_AMBIENT_RAISE,
            u64::from(CAP_SYS_ADMIN)
        ),
        Err(VfsError::NotPermitted)
    );
    apply_exec(&mut exec_amb, 1000, 1000, None, false);
    assert!(exec_amb.has(CAP_NET_BIND_SERVICE));
    assert_eq!(exec_amb.ambient, cap_bit(CAP_NET_BIND_SERVICE));

    // 5. capset privilege escalation rejection (-EPERM).
    let unpriv = CapSet::empty();
    assert_eq!(
        validate_and_apply_capset(&unpriv, cap_bit(CAP_SYS_ADMIN), cap_bit(CAP_SYS_ADMIN), 0),
        Err(VfsError::NotPermitted)
    );
    let partial = CapSet {
        effective: cap_bit(CAP_NET_BIND_SERVICE),
        permitted: cap_bit(CAP_NET_BIND_SERVICE),
        inheritable: 0,
        bounding: CAP_FULL_SET,
        ambient: 0,
        securebits: 0,
    };
    // Cannot raise effective beyond new permitted.
    assert_eq!(
        validate_and_apply_capset(&partial, cap_bit(CAP_NET_BIND_SERVICE), 0, 0),
        Err(VfsError::NotPermitted)
    );
    // Dropping effective while keeping permitted succeeds.
    let lowered = validate_and_apply_capset(&partial, 0, cap_bit(CAP_NET_BIND_SERVICE), 0)
        .expect("lower effective cap");
    assert_eq!(lowered.effective, 0);
    assert_eq!(lowered.permitted, cap_bit(CAP_NET_BIND_SERVICE));

    // 6. Securebits locking.
    let mut sb = CapSet::root();
    apply_securebits(&mut sb, u64::from(SECBIT_NOROOT | SECBIT_NOROOT_LOCKED))
        .expect("lock noroot");
    assert_eq!(apply_securebits(&mut sb, 0), Err(VfsError::NotPermitted));

    // 7. Live current_capable check (save & restore if scheduled).
    if let Some(task) = sched::current() {
        let saved = task.caps();
        task.set_caps(CapSet::empty());
        assert!(!current_capable(CAP_SYS_ADMIN));
        task.set_caps(saved);
        assert!(current_capable(CAP_SYS_ADMIN));
    }
}

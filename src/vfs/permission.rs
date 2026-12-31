/*
 *
 *       src/vfs/permission.rs
 *       Who may do what with a file
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Discretionary access control, by the rules of Linux `fs/namei.c`,
//! `fs/attr.c` and `fs/xattr.c`.
//!
//! The functions here apply to the current task. The kernel itself, before
//! there are tasks, may do anything.

use super::{Inode, InodeKind, Stat, VfsError, acl, acl::Acl};
use crate::{
    sched::{
        self, TaskRef,
        cap::{self, CapSet},
        ns::{UserNamespace, gid_from_user, gid_to_user, uid_from_user, uid_to_user},
    },
    sync::SpinLock,
};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

pub const MAY_EXEC: u32 = 1;
pub const MAY_WRITE: u32 = 2;
pub const MAY_READ: u32 = 4;

const S_ISUID: u32 = 0o4000;
const S_ISGID: u32 = 0o2000;
const S_ISVTX: u32 = 0o1000;

/// Whose rights count.
pub struct Subject {
    task: TaskRef,
    uid: u32,
    gid: u32,
    caps: CapSet,
    /// `None` in the initial user namespace.
    user_ns: Option<Arc<UserNamespace>>,
}

impl Subject {
    /// The current task by its filesystem IDs. `None` is the kernel itself.
    pub fn current() -> Option<Self> {
        let task = sched::current()?;
        let locked = task.lock();
        let creds = locked.creds;
        let caps = locked.caps;
        let user_ns = (locked.ns_proxy.user.level != 0).then(|| locked.ns_proxy.user.clone());
        drop(locked);
        Some(Self {
            task,
            uid: creds.fsuid,
            gid: creds.fsgid,
            caps,
            user_ns,
        })
    }

    /// The current task by its real IDs, for access(2) (Linux
    /// `access_override_creds`).
    pub fn real() -> Option<Self> {
        let mut subject = Self::current()?;
        let creds = subject.task.credentials();
        subject.uid = creds.uid;
        subject.gid = creds.gid;
        if subject.caps.securebits & cap::SECBIT_NO_SETUID_FIXUP == 0 {
            subject.caps.effective = if creds.uid == 0 {
                subject.caps.permitted
            } else {
                0
            };
        }
        Some(subject)
    }

    fn may_read(&self, target: &TaskRef) -> bool {
        let group = self.task.stats().tgid;
        let target = target.lock();
        if target.tgid == group {
            return true;
        }
        let capable = self.caps.has(cap::CAP_SYS_PTRACE)
            && self
                .user_ns
                .as_ref()
                .is_none_or(|ns| target.ns_proxy.user.is_within(ns));
        let creds = &target.creds;
        capable
            || ([creds.uid, creds.euid, creds.suid] == [self.uid; 3]
                && [creds.gid, creds.egid, creds.sgid] == [self.gid; 3]
                && target.dumpable == 1
                && target.caps.permitted & !self.caps.permitted == 0)
    }

    fn in_group(&self, gid: u32) -> bool {
        gid == self.gid || self.task.lock().groups.contains(&gid)
    }

    /// `capable`: over the whole system.
    pub fn capable(&self, cap: u32) -> bool {
        self.user_ns.is_none() && self.caps.has(cap)
    }

    /// `capable_wrt_inode_uidgid`: over this file. Capabilities in a user
    /// namespace only reach files of the users and groups that exist in it.
    fn capable_over(&self, meta: &Stat, cap: u32) -> bool {
        self.caps.has(cap)
            && self
                .user_ns
                .as_ref()
                .is_none_or(|ns| ns.has_ids(meta.uid, meta.gid))
    }

    /// `inode_owner_or_capable`.
    fn owns(&self, meta: &Stat) -> bool {
        self.uid == meta.uid || self.capable_over(meta, cap::CAP_FOWNER)
    }

    /// `in_group_or_capable`.
    fn may_set_gid_bit(&self, meta: &Stat, gid: u32) -> bool {
        self.in_group(gid) || self.capable_over(meta, cap::CAP_FSETID)
    }

    /// Whether every directory may be searched, whatever its mode.
    pub fn searches_all(&self) -> bool {
        self.user_ns.is_none()
            && (self.caps.has(cap::CAP_DAC_READ_SEARCH) || self.caps.has(cap::CAP_DAC_OVERRIDE))
    }

    /// `acl_permission_check`: by owner, access control list, group and others.
    fn permitted(&self, inode: &dyn Inode, meta: &Stat, want: u32) -> Result<bool, VfsError> {
        if self.uid == meta.uid {
            return Ok(want & !(meta.mode >> 6) == 0);
        }
        // Without group bits, which are the mask, an ACL grants nothing.
        if meta.mode & 0o070 != 0
            && let Some(acl) = access_acl(inode)?
        {
            return Ok(acl.permits(self.uid, meta.gid, |gid| self.in_group(gid), want));
        }
        let differ = want & (meta.mode ^ meta.mode >> 3) != 0;
        let granted = if differ && self.in_group(meta.gid) {
            meta.mode >> 3
        } else {
            meta.mode
        };
        Ok(want & !granted == 0)
    }

    /// `generic_permission` for `want`, which is a set of `MAY_*`.
    pub fn check(&self, inode: &dyn Inode, meta: &Stat, want: u32) -> Result<(), VfsError> {
        if let Some(result) = inode.check_permission(want) {
            return result;
        }
        if self.permitted(inode, meta, want)? || inode.permits_anyway() {
            return Ok(());
        }
        let reads = match meta.kind {
            InodeKind::Directory => want & MAY_WRITE == 0,
            _ => want == MAY_READ,
        };
        // Nobody runs a file that is not executable for anyone.
        let overridable =
            meta.kind == InodeKind::Directory || want & MAY_EXEC == 0 || meta.mode & 0o111 != 0;
        if (reads && self.capable_over(meta, cap::CAP_DAC_READ_SEARCH))
            || (overridable && self.capable_over(meta, cap::CAP_DAC_OVERRIDE))
        {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }
}

fn read_acl(inode: &dyn Inode, name: &str) -> Result<Option<Acl>, VfsError> {
    match inode.getxattr(name) {
        Ok(value) => Acl::from_xattr(&value),
        Err(VfsError::NoData | VfsError::NotSupported) => Ok(None),
        Err(error) => Err(error),
    }
}

fn access_acl(inode: &dyn Inode) -> Result<Option<Acl>, VfsError> {
    read_acl(inode, acl::ACCESS)
}

/// Whether the current task may access the file in every way in `want`.
pub fn permission(inode: &dyn Inode, want: u32) -> Result<(), VfsError> {
    match Subject::current() {
        Some(subject) => subject.check(inode, &inode.metadata()?, want),
        None => Ok(()),
    }
}

/// access(2) for a file whose path is `path`, by the real or the effective IDs.
pub fn access(inode: &dyn Inode, path: &str, mode: u32, real_ids: bool) -> Result<(), VfsError> {
    let want = mode & 7;
    let meta = inode.metadata()?;
    let on = |flag| super::find_mount(path).is_ok_and(|(mount, _)| mount.flags & flag != 0);
    if want & MAY_EXEC != 0 && meta.kind == InodeKind::Regular && on(super::abi::MS_NOEXEC) {
        return Err(VfsError::PermissionDenied);
    }
    let subject = if real_ids {
        Subject::real()
    } else {
        Subject::current()
    };
    if want != 0
        && let Some(subject) = subject
    {
        subject.check(inode, &meta, want)?;
    }
    // Devices, pipes and sockets can be written to on a read-only filesystem.
    let stored = matches!(meta.kind, InodeKind::Regular | InodeKind::Directory);
    if want & MAY_WRITE != 0 && stored && on(super::abi::MS_RDONLY) {
        return Err(VfsError::ReadOnlyFs);
    }
    Ok(())
}

/// Whether the current task owns the file or acts for its owner.
pub fn owner_or_capable(meta: &Stat) -> bool {
    Subject::current().is_none_or(|subject| subject.owns(meta))
}

/// `ptrace_may_access` with `PTRACE_MODE_READ_FSCREDS`: whether the current task
/// may look into another process through a file.
pub fn may_inspect(target: &TaskRef) -> bool {
    Subject::current().is_none_or(|subject| subject.may_read(target))
}

/// `ptrace_may_access` with `PTRACE_MODE_READ_REALCREDS`: the same for a system
/// call that names the process.
pub fn may_trace(target: &TaskRef) -> bool {
    Subject::current().is_none_or(|mut subject| {
        let creds = subject.task.credentials();
        (subject.uid, subject.gid) = (creds.uid, creds.gid);
        subject.may_read(target)
    })
}
/// `may_create_dentry`: adding a name to a directory.
pub fn may_create(directory: &dyn Inode) -> Result<(), VfsError> {
    permission(directory, MAY_WRITE | MAY_EXEC)
}

/// `may_delete_dentry`: taking the name of `victim` out of `directory`. In a
/// sticky directory only the owners of either can.
pub fn may_delete(directory: &dyn Inode, victim: &Stat) -> Result<(), VfsError> {
    let Some(subject) = Subject::current() else {
        return Ok(());
    };
    let meta = directory.metadata()?;
    subject.check(directory, &meta, MAY_WRITE | MAY_EXEC)?;
    if meta.mode & S_ISVTX != 0
        && subject.uid != victim.uid
        && subject.uid != meta.uid
        && !subject.capable_over(victim, cap::CAP_FOWNER)
    {
        return Err(VfsError::NotPermitted);
    }
    Ok(())
}

/// The mode that something created in `directory` gets, along with the group
/// and access control lists it inherits (`vfs_prepare_mode`, `inode_init_owner`
/// and `posix_acl_create`).
pub struct Birth {
    pub mode: u32,
    gid: Option<u32>,
    access: Option<Acl>,
    default: Option<Vec<u8>>,
}

impl Birth {
    pub fn new(directory: &dyn Inode, kind: InodeKind, mode: u32) -> Result<Self, VfsError> {
        let parent = directory.metadata()?;
        let mut mode = mode & 0o7777;
        let gid = (parent.mode & S_ISGID != 0).then_some(parent.gid);
        if gid.is_some() {
            if kind == InodeKind::Directory {
                mode |= S_ISGID;
            } else if mode & (S_ISGID | 0o010) == S_ISGID | 0o010
                && let Some(subject) = Subject::current()
                && !subject.may_set_gid_bit(&parent, parent.gid)
            {
                mode &= !S_ISGID;
            }
        }
        let inherited = match kind {
            InodeKind::Symlink => None,
            _ => read_acl(directory, acl::DEFAULT)?,
        };
        let Some(mut acl) = inherited else {
            // Without a default ACL the umask counts.
            return Ok(Self {
                mode: mode & !super::current_umask(),
                gid,
                access: None,
                default: None,
            });
        };
        let default = (kind == InodeKind::Directory).then(|| acl.to_xattr());
        let (mode, complete) = acl.inherit(mode);
        Ok(Self {
            mode,
            gid,
            access: (!complete).then_some(acl),
            default,
        })
    }

    /// Give a new inode, created with `self.mode`, what else it inherits.
    pub fn settle(self, created: &dyn Inode) -> Result<(), VfsError> {
        if let Some(gid) = self.gid {
            let meta = created.metadata()?;
            if meta.gid != gid {
                created.chown(meta.uid, gid)?;
            }
            // Filesystems may clear the bit along with the change of group, or
            // may not have been told about it.
            if meta.kind != InodeKind::Symlink && created.metadata()?.mode != self.mode {
                created.chmod(self.mode)?;
            }
        }
        if let Some(access) = self.access {
            created.setxattr(acl::ACCESS, &access.to_xattr(), 0)?;
        }
        if let Some(default) = self.default {
            created.setxattr(acl::DEFAULT, &default, 0)?;
        }
        Ok(())
    }
}

/// Set the permission bits, which the access control list has to follow.
fn set_mode(inode: &dyn Inode, mode: u32) -> Result<(), VfsError> {
    inode.chmod(mode)?;
    if mode & (S_ISUID | S_ISGID) != 0 {
        PRIVILEGES.fetch_add(1, Ordering::AcqRel);
    }
    if let Some(mut acl) = access_acl(inode)? {
        acl.set_mode(mode);
        inode.setxattr(acl::ACCESS, &acl.to_xattr(), 0)?;
    }
    Ok(())
}

pub fn chmod(inode: &dyn Inode, mode: u32) -> Result<(), VfsError> {
    let mut mode = mode & 0o7777;
    if let Some(subject) = Subject::current() {
        let meta = inode.metadata()?;
        if !subject.owns(&meta) {
            return Err(VfsError::NotPermitted);
        }
        if mode & S_ISGID != 0 && !subject.may_set_gid_bit(&meta, meta.gid) {
            mode &= !S_ISGID;
        }
    }
    set_mode(inode, mode)
}

/// Change the owner, the group or both. A file loses its set-ID bits and
/// capabilities with that, even when root does it.
pub fn chown(inode: &dyn Inode, uid: Option<u32>, gid: Option<u32>) -> Result<(), VfsError> {
    let meta = inode.metadata()?;
    let subject = Subject::current();
    if let Some(subject) = &subject {
        let owner = subject.uid == meta.uid;
        let capable = || subject.capable_over(&meta, cap::CAP_CHOWN);
        let user_fits = |uid| (owner && uid == meta.uid) || capable();
        let group_fits = |gid| (owner && (gid == meta.gid || subject.in_group(gid))) || capable();
        if !uid.is_none_or(user_fits) || !gid.is_none_or(group_fits) {
            return Err(VfsError::NotPermitted);
        }
    }
    if uid.is_some() || gid.is_some() {
        inode.chown(uid.unwrap_or(meta.uid), gid.unwrap_or(meta.gid))?;
    }
    if meta.kind != InodeKind::Directory {
        let mut mode = meta.mode & !S_ISUID;
        if drops_gid_bit(subject.as_ref(), &meta) {
            mode &= !S_ISGID;
        }
        drop_privileges(inode, &meta, mode)?;
    }
    Ok(())
}

/// `setattr_should_drop_sgid`. Without group execution the bit means something
/// else: mandatory locking.
fn drops_gid_bit(subject: Option<&Subject>, meta: &Stat) -> bool {
    meta.mode & S_ISGID != 0
        && (meta.mode & 0o010 != 0
            || subject.is_some_and(|subject| !subject.may_set_gid_bit(meta, meta.gid)))
}

fn drop_privileges(inode: &dyn Inode, meta: &Stat, mode: u32) -> Result<(), VfsError> {
    if mode != meta.mode {
        inode.chmod(mode)?;
    }
    match inode.removexattr(cap::XATTR_NAME_CAPS) {
        Ok(()) | Err(VfsError::NoData | VfsError::NotSupported) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Counts events after which a file may have set-ID bits or capabilities, so
/// that writers need not look for them every time (Linux `S_NOSEC`).
static PRIVILEGES: AtomicU64 = AtomicU64::new(1);

/// `file_remove_privs`: whoever changes the contents of a program must not
/// inherit its privileges. `seen` belongs to the open file and remembers when
/// it had none.
pub fn remove_privileges(inode: &dyn Inode, seen: &AtomicU64) -> Result<(), VfsError> {
    let now = PRIVILEGES.load(Ordering::Acquire);
    if seen.load(Ordering::Relaxed) == now {
        return Ok(());
    }
    let meta = inode.metadata()?;
    if meta.kind == InodeKind::Regular {
        let subject = Subject::current();
        let mut mode = meta.mode;
        if !subject
            .as_ref()
            .is_none_or(|subject| subject.capable(cap::CAP_FSETID))
        {
            mode &= !S_ISUID;
            if drops_gid_bit(subject.as_ref(), &meta) {
                mode &= !S_ISGID;
            }
        }
        drop_privileges(inode, &meta, mode)?;
        if mode & (S_ISUID | S_ISGID) != 0 {
            // Root keeps them, but the next writer may be someone else.
            return Ok(());
        }
    }
    seen.store(now, Ordering::Relaxed);
    Ok(())
}

/// `None` leaves a timestamp alone.
type Time = Option<(i64, i64)>;

/// `touch` sets both to the current time, for which being able to write is
/// enough.
pub fn set_times(inode: &dyn Inode, atime: Time, mtime: Time, touch: bool) -> Result<(), VfsError> {
    let meta = inode.metadata()?;
    if !owner_or_capable(&meta) {
        if !touch {
            return Err(VfsError::NotPermitted);
        }
        permission(inode, MAY_WRITE)?;
    }
    inode.set_times(atime, mtime)
}

/// `xattr_permission`, along with what the ACL and capability handlers ask for.
fn xattr_permission(inode: &dyn Inode, name: &str, want: u32) -> Result<(), VfsError> {
    let Some(subject) = Subject::current() else {
        return Ok(());
    };
    let writes = want & MAY_WRITE != 0;
    let refused = if writes {
        Err(VfsError::NotPermitted)
    } else {
        Err(VfsError::NoData)
    };
    let meta = inode.metadata()?;
    if matches!(name, acl::ACCESS | acl::DEFAULT) {
        return if !writes || subject.owns(&meta) {
            Ok(())
        } else {
            refused
        };
    }
    if name.starts_with("system.") {
        return Ok(());
    }
    if name == cap::XATTR_NAME_CAPS {
        return if !writes || subject.capable_over(&meta, cap::CAP_SETFCAP) {
            Ok(())
        } else {
            refused
        };
    }
    if name.starts_with("security.") {
        return if !writes || subject.capable(cap::CAP_SYS_ADMIN) {
            Ok(())
        } else {
            refused
        };
    }
    if name.starts_with("trusted.") {
        return if subject.capable(cap::CAP_SYS_ADMIN) {
            Ok(())
        } else {
            refused
        };
    }
    if name.starts_with("user.") {
        match meta.kind {
            InodeKind::Regular | InodeKind::Socket => {}
            InodeKind::Directory => {
                if writes && meta.mode & S_ISVTX != 0 && !subject.owns(&meta) {
                    return refused;
                }
            }
            _ => return refused,
        }
    }
    subject.check(inode, &meta, want)
}

pub fn getxattr(inode: &dyn Inode, name: &str) -> Result<Vec<u8>, VfsError> {
    xattr_permission(inode, name, MAY_READ)?;
    let value = inode.getxattr(name)?;
    if matches!(name, acl::ACCESS | acl::DEFAULT) {
        // `posix_acl_to_xattr`: named by the IDs that the caller knows.
        return Acl::from_xattr(&value)?
            .and_then(|acl| acl.map_ids(|id| Some(uid_to_user(id)), |id| Some(gid_to_user(id))))
            .map(|acl| acl.to_xattr())
            .ok_or(VfsError::NoData);
    }
    Ok(value)
}

/// Names the caller may know about: `trusted.*` is hidden from others.
pub fn listxattr(inode: &dyn Inode) -> Result<Vec<alloc::string::String>, VfsError> {
    let mut names = inode.listxattr()?;
    if Subject::current().is_some_and(|subject| !subject.capable(cap::CAP_SYS_ADMIN)) {
        names.retain(|name| !name.starts_with("trusted."));
    }
    Ok(names)
}

pub fn setxattr(inode: &dyn Inode, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
    xattr_permission(inode, name, MAY_WRITE)?;
    if matches!(name, acl::ACCESS | acl::DEFAULT) {
        // An empty list takes the attribute away.
        let Some(acl) = Acl::from_xattr(value)? else {
            return remove_acl(inode, name);
        };
        let acl = acl
            .map_ids(uid_from_user, gid_from_user)
            .ok_or(VfsError::InvalidArgument)?;
        let meta = inode.metadata()?;
        if meta.kind == InodeKind::Symlink {
            return Err(VfsError::NotSupported);
        }
        if name == acl::DEFAULT {
            if meta.kind != InodeKind::Directory {
                return Err(VfsError::PermissionDenied);
            }
            return inode.setxattr(name, &acl.to_xattr(), flags);
        }
        // `posix_acl_update_mode`: the mode shows what the ACL grants, and
        // replaces one that says no more than that.
        let (permissions, complete) = acl.mode();
        let mut mode = meta.mode & !0o777 | permissions;
        if Subject::current().is_some_and(|subject| !subject.may_set_gid_bit(&meta, meta.gid)) {
            mode &= !S_ISGID;
        }
        if complete {
            remove_acl(inode, name)?;
        } else {
            inode.setxattr(name, &acl.to_xattr(), flags)?;
        }
        return inode.chmod(mode);
    }
    inode.setxattr(name, value, flags)?;
    if name == cap::XATTR_NAME_CAPS {
        PRIVILEGES.fetch_add(1, Ordering::AcqRel);
    }
    Ok(())
}

fn remove_acl(inode: &dyn Inode, name: &str) -> Result<(), VfsError> {
    match inode.removexattr(name) {
        Err(VfsError::NoData) => Ok(()),
        result => result,
    }
}

pub fn removexattr(inode: &dyn Inode, name: &str) -> Result<(), VfsError> {
    xattr_permission(inode, name, MAY_WRITE)?;
    if matches!(name, acl::ACCESS | acl::DEFAULT) {
        remove_acl(inode, name)
    } else {
        inode.removexattr(name)
    }
}

/// Regular files that are open for writing, by the number of writers, or that
/// must not be written to, as a negative number (Linux `i_writecount`).
static WRITERS: SpinLock<BTreeMap<usize, isize>> = SpinLock::new(BTreeMap::new());

/// The address of an inode, which stays unique as long as it is referenced.
fn identity(inode: &Arc<dyn Inode>) -> usize {
    Arc::as_ptr(inode).cast::<()>() as usize
}

fn count(inode: &Arc<dyn Inode>, step: isize) -> Result<(), VfsError> {
    let mut writers = WRITERS.lock();
    let count = writers.entry(identity(inode)).or_insert(0);
    if *count * step < 0 {
        return Err(VfsError::TextBusy);
    }
    *count += step;
    Ok(())
}

fn uncount(inode: &Arc<dyn Inode>, step: isize) {
    let mut writers = WRITERS.lock();
    let key = identity(inode);
    if let Some(count) = writers.get_mut(&key) {
        *count -= step;
        if *count == 0 {
            writers.remove(&key);
        }
    }
}

/// Held while a regular file may be written to (Linux `get_write_access`).
pub struct WriteAccess(Arc<dyn Inode>);

impl WriteAccess {
    /// Fails while the file is being executed.
    pub fn new(inode: &Arc<dyn Inode>) -> Result<Self, VfsError> {
        count(inode, 1).map(|()| Self(inode.clone()))
    }
}

impl Drop for WriteAccess {
    fn drop(&mut self) {
        uncount(&self.0, 1);
    }
}

/// Held while a file is executed (Linux `exe_file_deny_write_access`).
pub struct DenyWrite(Arc<dyn Inode>);

impl DenyWrite {
    /// Fails while the file is open for writing.
    pub fn new(inode: &Arc<dyn Inode>) -> Result<Self, VfsError> {
        count(inode, -1).map(|()| Self(inode.clone()))
    }

    pub fn inode(&self) -> &Arc<dyn Inode> {
        &self.0
    }
}

impl Drop for DenyWrite {
    fn drop(&mut self) {
        uncount(&self.0, -1);
    }
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    use super::{abi, lookup_abs, mkdir_abs, open_abs, unlink_abs};
    use VfsError::{NotPermitted, PermissionDenied};

    let task = sched::current().expect("self-test runs in a task");
    let (creds, caps, groups) = (task.credentials(), task.caps(), task.groups());
    let become_user = |uid: u32, groups: &[u32]| {
        let creds = sched::Credentials {
            uid,
            gid: uid,
            euid: uid,
            egid: uid,
            suid: uid,
            sgid: uid,
            fsuid: uid,
            fsgid: uid,
        };
        task.set_credentials(creds);
        task.set_groups(groups.to_vec());
        task.set_caps(CapSet::empty());
    };
    let become_root = || {
        task.set_credentials(creds);
        task.set_groups(groups.clone());
        task.set_caps(caps);
    };
    let inode = |path: &str| lookup_abs(path, true).unwrap().0;
    let open = |path: &str, flags| open_abs(path, flags, 0o666).map(drop);
    let create = |path: &str| open(path, abi::O_CREAT | abi::O_WRONLY);

    // Root's: a private file, one for group 50, and a private directory.
    mkdir_abs("/tmp/dac", 0o755).unwrap();
    mkdir_abs("/tmp/dac/closed", 0o700).unwrap();
    for path in ["/tmp/dac/secret", "/tmp/dac/shared", "/tmp/dac/closed/open"] {
        create(path).unwrap();
    }
    chmod(&*inode("/tmp/dac/secret"), 0o600).unwrap();
    chown(&*inode("/tmp/dac/shared"), None, Some(50)).unwrap();
    chmod(&*inode("/tmp/dac/shared"), 0o640).unwrap();
    chmod(&*inode("/tmp/dac/closed/open"), 0o666).unwrap();
    mkdir_abs("/tmp/dac/sticky", 0o1777).unwrap();
    chmod(&*inode("/tmp/dac/sticky"), 0o1777).unwrap();

    become_user(1000, &[]);
    assert_eq!(
        open("/tmp/dac/secret", abi::O_RDONLY),
        Err(PermissionDenied)
    );
    assert_eq!(
        open("/tmp/dac/shared", abi::O_RDONLY),
        Err(PermissionDenied)
    );
    assert_eq!(
        open("/tmp/dac/closed/open", abi::O_RDONLY),
        Err(PermissionDenied)
    );
    assert_eq!(create("/tmp/dac/new"), Err(PermissionDenied));
    assert_eq!(unlink_abs("/tmp/dac/secret", false), Err(PermissionDenied));
    let secret = inode("/tmp/dac/secret");
    assert_eq!(chmod(&*secret, 0o666), Err(NotPermitted));
    assert_eq!(chown(&*secret, Some(1000), None), Err(NotPermitted));
    assert_eq!(
        set_times(&*secret, Some((1, 0)), None, false),
        Err(NotPermitted)
    );
    assert_eq!(
        setxattr(&*secret, "user.note", b"x", 0),
        Err(PermissionDenied)
    );
    assert_eq!(
        setxattr(&*secret, "trusted.note", b"x", 0),
        Err(NotPermitted)
    );
    become_user(1000, &[50]);
    assert_eq!(open("/tmp/dac/shared", abi::O_RDONLY), Ok(()));
    assert_eq!(open("/tmp/dac/shared", abi::O_RDWR), Err(PermissionDenied));

    // One's own files, among those of others in a sticky directory.
    create("/tmp/dac/sticky/mine").unwrap();
    let mine = inode("/tmp/dac/sticky/mine");
    assert_eq!(mine.metadata().unwrap().uid, 1000);
    chown(&*mine, None, Some(50)).unwrap();
    assert_eq!(chown(&*mine, None, Some(51)), Err(NotPermitted));
    assert_eq!(chown(&*mine, Some(0), None), Err(NotPermitted));
    // The owner's bits count for the owner, even if others may do more.
    chmod(&*mine, 0o066).unwrap();
    assert_eq!(
        open("/tmp/dac/sticky/mine", abi::O_RDONLY),
        Err(PermissionDenied)
    );
    chmod(&*mine, 0o6755).unwrap();
    become_user(1001, &[]);
    assert_eq!(unlink_abs("/tmp/dac/sticky/mine", false), Err(NotPermitted));
    become_user(1000, &[50]);
    // Writing to it takes the set-ID bits away.
    assert_eq!(mine.metadata().unwrap().mode, 0o6755);
    let file = open_abs("/tmp/dac/sticky/mine", abi::O_WRONLY, 0).unwrap();
    file.write(b"x").unwrap();
    assert_eq!(mine.metadata().unwrap().mode, 0o755);
    drop(file);

    // An access control list lets one more user in, up to its mask.
    become_root();
    let mut list = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (0x01u16, 6u16, u32::MAX),
        (0x02, 7, 1000),
        (0x04, 0, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ] {
        list.extend_from_slice(&tag.to_le_bytes());
        list.extend_from_slice(&perm.to_le_bytes());
        list.extend_from_slice(&id.to_le_bytes());
    }
    setxattr(&*secret, acl::ACCESS, &list, 0).unwrap();
    assert_eq!(secret.metadata().unwrap().mode, 0o640);
    become_user(1000, &[]);
    assert_eq!(open("/tmp/dac/secret", abi::O_RDONLY), Ok(()));
    assert_eq!(
        open("/tmp/dac/secret", abi::O_WRONLY),
        Err(PermissionDenied)
    );
    become_user(1001, &[]);
    assert_eq!(
        open("/tmp/dac/secret", abi::O_RDONLY),
        Err(PermissionDenied)
    );
    become_root();
    chmod(&*secret, 0o600).unwrap();
    become_user(1000, &[]);
    assert_eq!(
        open("/tmp/dac/secret", abi::O_RDONLY),
        Err(PermissionDenied)
    );

    // A directory that was entered earlier can still be used from inside.
    let inside = super::AtPath {
        path: "/tmp/dac/closed/open".into(),
        origin: Some("/tmp/dac/closed".into()),
        detached: None,
    };
    assert_eq!(lookup_abs(&inside, true).map(drop), Err(PermissionDenied));
    become_root();
    chmod(&*inode("/tmp/dac/closed"), 0o711).unwrap();
    chmod(&*inode("/tmp/dac"), 0o700).unwrap();
    become_user(1000, &[]);
    assert_eq!(lookup_abs(&inside, true).map(drop), Ok(()));
    assert_eq!(
        lookup_abs("/tmp/dac/closed/open", true).map(drop),
        Err(PermissionDenied)
    );

    become_root();
    for (path, directory) in [
        ("/tmp/dac/sticky/mine", false),
        ("/tmp/dac/sticky", true),
        ("/tmp/dac/closed/open", false),
        ("/tmp/dac/closed", true),
        ("/tmp/dac/shared", false),
        ("/tmp/dac/secret", false),
        ("/tmp/dac", true),
    ] {
        unlink_abs(path, directory).unwrap();
    }
    crate::verbose::log(format_args!("vfs: permission self-test passed"));
}

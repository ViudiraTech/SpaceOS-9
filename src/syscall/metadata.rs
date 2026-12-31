/*
 *       src/syscall/metadata.rs
 *       Device-node creation and inode ownership syscalls
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
use crate::{
    sched::ns::{gid_from_user, uid_from_user},
    user::uaccess,
    vfs::{self, InodeKind, VfsError},
};
fn path_at(dirfd: i32, pointer: u64) -> Result<vfs::AtPath, VfsError> {
    let mut name = uaccess::UserPath::new();
    let path = name.read(pointer)?;
    vfs::resolve_at_path(dirfd, path)
}
fn result(value: Result<(), VfsError>) -> i64 {
    match value {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}
pub fn mknodat(dirfd: i32, pointer: u64, mode: u32, rdev: u64) -> i64 {
    result((|| {
        let path = path_at(dirfd, pointer)?;
        let (parent, name) = vfs::split_parent_name(&path).ok_or(VfsError::InvalidArgument)?;
        let (parent, parent_path) = vfs::lookup_abs(path.with(&parent), true)?;
        if parent.lookup(&name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        if vfs::path_read_only(&path) {
            return Err(VfsError::ReadOnlyFs);
        }
        vfs::permission::may_create(&*parent)?;
        let kind = match mode & vfs::abi::S_IFMT {
            0 | vfs::abi::S_IFREG => InodeKind::Regular,
            vfs::abi::S_IFCHR => InodeKind::CharDevice,
            vfs::abi::S_IFBLK => InodeKind::BlockDevice,
            vfs::abi::S_IFIFO => InodeKind::Fifo,
            vfs::abi::S_IFSOCK => InodeKind::Socket,
            _ => return Err(VfsError::InvalidArgument),
        };
        super::landlock::check(
            &parent_path,
            parent.metadata()?.ino,
            super::landlock::make(kind),
        )?;
        let birth = vfs::permission::Birth::new(&*parent, kind, mode)?;
        let perm = birth.mode;
        let created = match kind {
            InodeKind::CharDevice | InodeKind::BlockDevice => {
                // The dev argument to Linux mknodat is unsigned int.
                let rdev = rdev as u32 as u64;
                // vfs_mknod exempts character 0:0 (WHITEOUT_DEV) from
                // both the capability check and devcgroup_inode_mknod.
                if kind != InodeKind::CharDevice || rdev != 0 {
                    if !crate::sched::cap::current_capable(crate::sched::cap::CAP_MKNOD) {
                        return Err(VfsError::NotPermitted);
                    }
                    vfs::device_permission(kind, rdev, crate::bpf::cgroup::BPF_DEVCG_ACC_MKNOD)?;
                }
                // The filesystem stores type + rdev; opening the node is
                // routed to the owning driver by the VFS.
                parent.mknod_device(&name, kind, perm, rdev)?
            }
            _ => parent.create(&name, kind, perm)?,
        };
        // Not every filesystem knows by itself whose the new inode is.
        let (uid, gid) = super::identity::fs_ids();
        let owner = created.metadata()?;
        if (owner.uid, owner.gid) != (uid, gid) {
            let _ = created.chown(uid, gid);
        }
        birth.settle(&*created)?;
        vfs::entry_created(&parent_path, &parent, &name, &created)?;
        // vfs_mknod(): fsnotify_create().
        crate::ipc::inotify::created(&path, false);
        Ok(())
    })())
}
/// `notify_change()` with `ATTR_MODE`, `ATTR_UID` or `ATTR_GID` reports
/// `IN_ATTRIB` (`fsnotify_change()`).
fn attrib(inode: &alloc::sync::Arc<dyn vfs::Inode>, path: &str) {
    crate::ipc::inotify::notify_inode(path, crate::ipc::inotify::IN_ATTRIB, &**inode);
}
pub fn fchmod(fd: i32, mode: u32) -> i64 {
    result(super::get_open_file(fd).and_then(|f| {
        vfs::permission::chmod(&*f.file.inode, mode)?;
        attrib(&f.file.inode, &f.file.abs_path);
        Ok(())
    }))
}
pub fn fchmodat(dirfd: i32, pointer: u64, mode: u32, flags: u32) -> i64 {
    result((|| {
        if flags & !(vfs::abi::AT_SYMLINK_NOFOLLOW | vfs::abi::AT_EMPTY_PATH) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, path) = super::fsops::resolve(
            dirfd,
            pointer,
            flags & vfs::abi::AT_EMPTY_PATH != 0,
            flags & vfs::abi::AT_SYMLINK_NOFOLLOW == 0,
        )?;
        vfs::permission::chmod(&*inode, mode)?;
        attrib(&inode, &path);
        Ok(())
    })())
}
/// -1 leaves an ID alone.
/// The user and group to change to, `None` for one given as -1. `chown_common`:
/// `EINVAL` for one that the caller's user namespace does not have.
fn owner(uid: u32, gid: u32) -> Result<(Option<u32>, Option<u32>), VfsError> {
    let map = |id: u32, map: fn(u32) -> Option<u32>| match id {
        u32::MAX => Ok(None),
        id => map(id).map(Some).ok_or(VfsError::InvalidArgument),
    };
    Ok((map(uid, uid_from_user)?, map(gid, gid_from_user)?))
}
pub fn fchown(fd: i32, uid: u32, gid: u32) -> i64 {
    result(super::get_open_file(fd).and_then(|f| {
        let (user, group) = owner(uid, gid)?;
        vfs::permission::chown(&*f.file.inode, user, group)?;
        // chown_common(): with neither id given only ATTR_CTIME is set.
        if uid != u32::MAX || gid != u32::MAX {
            attrib(&f.file.inode, &f.file.abs_path);
        }
        Ok(())
    }))
}
pub fn fchownat(dirfd: i32, pointer: u64, uid: u32, gid: u32, flags: u32) -> i64 {
    result((|| {
        if flags & !(vfs::abi::AT_SYMLINK_NOFOLLOW | vfs::abi::AT_EMPTY_PATH) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, path) = super::fsops::resolve(
            dirfd,
            pointer,
            flags & vfs::abi::AT_EMPTY_PATH != 0,
            flags & vfs::abi::AT_SYMLINK_NOFOLLOW == 0,
        )?;
        let (user, group) = owner(uid, gid)?;
        vfs::permission::chown(&*inode, user, group)?;
        if uid != u32::MAX || gid != u32::MAX {
            attrib(&inode, &path);
        }
        Ok(())
    })())
}

/*
 *       src/syscall/metadata.rs
 *       Device-node creation and inode ownership syscalls
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
use crate::{
    user::uaccess,
    vfs::{self, InodeKind, VfsError},
};
fn path_at(dirfd: i32, pointer: u64) -> Result<alloc::string::String, VfsError> {
    let path = uaccess::string(pointer, 4096)?;
    vfs::resolve_at_path(&vfs::current_fd_table().lock(), dirfd, &path)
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
        let (parent, _) = vfs::lookup_abs(&parent, true)?;
        if parent.lookup(&name).is_ok() {
            return Err(VfsError::AlreadyExists);
        }
        if vfs::path_read_only(&path) {
            return Err(VfsError::ReadOnlyFs);
        }
        let perm = mode & 0o7777 & !vfs::current_umask();
        let created = match mode & vfs::abi::S_IFMT {
            vfs::abi::S_IFCHR | vfs::abi::S_IFBLK => {
                // The dev argument to Linux mknodat is unsigned int.
                let rdev = rdev as u32 as u64;
                let kind = if mode & vfs::abi::S_IFMT == vfs::abi::S_IFCHR {
                    InodeKind::CharDevice
                } else {
                    InodeKind::BlockDevice
                };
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
            0 | vfs::abi::S_IFREG => parent.create(&name, InodeKind::Regular, perm)?,
            vfs::abi::S_IFIFO => parent.create(&name, InodeKind::Fifo, perm)?,
            vfs::abi::S_IFSOCK => parent.create(&name, InodeKind::Socket, perm)?,
            _ => return Err(VfsError::InvalidArgument),
        };
        if let Some(task) = crate::sched::current() {
            let cred = task.credentials();
            let _ = created.chown(cred.fsuid, cred.fsgid);
        }
        Ok(())
    })())
}
pub fn fchmod(fd: i32, mode: u32) -> i64 {
    result(super::get_open_file(fd).and_then(|f| f.file.inode.chmod(mode)))
}
pub fn fchmodat(dirfd: i32, pointer: u64, mode: u32, flags: u32) -> i64 {
    result((|| {
        if flags & !(vfs::abi::AT_SYMLINK_NOFOLLOW | vfs::abi::AT_EMPTY_PATH) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        super::fsops::resolve(
            dirfd,
            pointer,
            flags & vfs::abi::AT_EMPTY_PATH != 0,
            flags & vfs::abi::AT_SYMLINK_NOFOLLOW == 0,
        )?
        .0
        .chmod(mode)
    })())
}
pub fn fchown(fd: i32, uid: u32, gid: u32) -> i64 {
    result(super::get_open_file(fd).and_then(|f| {
        let stat = f.file.inode.metadata()?;
        f.file.inode.chown(
            if uid == u32::MAX { stat.uid } else { uid },
            if gid == u32::MAX { stat.gid } else { gid },
        )
    }))
}
pub fn fchownat(dirfd: i32, pointer: u64, uid: u32, gid: u32, flags: u32) -> i64 {
    result((|| {
        if flags & !(vfs::abi::AT_SYMLINK_NOFOLLOW | vfs::abi::AT_EMPTY_PATH) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, _) = super::fsops::resolve(
            dirfd,
            pointer,
            flags & vfs::abi::AT_EMPTY_PATH != 0,
            flags & vfs::abi::AT_SYMLINK_NOFOLLOW == 0,
        )?;
        let stat = inode.metadata()?;
        inode.chown(
            if uid == u32::MAX { stat.uid } else { uid },
            if gid == u32::MAX { stat.gid } else { gid },
        )
    })())
}

/*
 *       src/syscall/fsops.rs
 *       copy_file_range(2) and name_to_handle_at(2)
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

use crate::{
    user::uaccess,
    vfs::{self, InodeKind, VfsError, abi},
};
use alloc::{string::String, sync::Arc};

fn status(value: Result<i64, VfsError>) -> i64 {
    match value {
        Ok(v) => v,
        Err(e) => e.to_errno(),
    }
}

/// Resolve `(dirfd, path)` with `AT_EMPTY_PATH` / symlink policy into the
/// inode and its resolved absolute path.
pub(super) fn resolve(
    dirfd: i32,
    pointer: u64,
    empty_path: bool,
    follow: bool,
) -> Result<(Arc<dyn vfs::Inode>, String), VfsError> {
    let path = uaccess::string(pointer, 4096)?;
    if path.is_empty() {
        if !empty_path {
            return Err(VfsError::NotFound);
        }
        if dirfd == abi::AT_FDCWD {
            let cwd = vfs::current_cwd();
            return vfs::lookup_abs(&cwd, true);
        }
        let entry = super::get_open_file(dirfd)?;
        return Ok((entry.file.inode.clone(), entry.file.abs_path.clone()));
    }
    let full = vfs::resolve_at_path(&vfs::current_fd_table().lock(), dirfd, &path)?;
    vfs::lookup_abs(&full, follow)
}

/// Linux `copy_file_range(2)`: copy between two regular files inside the
/// kernel, using and advancing either the given offsets or the file positions.
pub fn copy_file_range(
    fd_in: i32,
    off_in: u64,
    fd_out: i32,
    off_out: u64,
    len: usize,
    flags: u32,
) -> i64 {
    status((|| {
        if flags != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let input = super::get_open_file(fd_in)?;
        let output = super::get_open_file(fd_out)?;
        if !input.file.can_read() || !output.file.can_write() {
            return Err(VfsError::BadFileDescriptor);
        }
        if output.file.flags() & abi::O_APPEND != 0 {
            return Err(VfsError::BadFileDescriptor);
        }
        let in_meta = input.file.inode.metadata()?;
        let out_meta = output.file.inode.metadata()?;
        if in_meta.kind == InodeKind::Directory || out_meta.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        if in_meta.kind != InodeKind::Regular || out_meta.kind != InodeKind::Regular {
            return Err(VfsError::InvalidArgument);
        }
        let mut pos_in = if off_in != 0 {
            let value: i64 = uaccess::read_value(off_in)?;
            if value < 0 {
                return Err(VfsError::InvalidArgument);
            }
            Some(value as u64)
        } else {
            None
        };
        let mut pos_out = if off_out != 0 {
            let value: i64 = uaccess::read_value(off_out)?;
            if value < 0 {
                return Err(VfsError::InvalidArgument);
            }
            Some(value as u64)
        } else {
            None
        };
        // Same file: overlapping source and destination ranges are invalid.
        let same = Arc::ptr_eq(&input.file, &output.file)
            || (in_meta.ino == out_meta.ino
                && in_meta.dev == out_meta.dev
                && input.file.abs_path == output.file.abs_path);
        if same && len > 0 {
            let a = pos_in.unwrap_or_else(|| input.file.offset());
            let b = pos_out.unwrap_or_else(|| output.file.offset());
            let len64 = len as u64;
            if a < b.saturating_add(len64) && b < a.saturating_add(len64) {
                return Err(VfsError::InvalidArgument);
            }
        }
        let mut buffer = alloc::vec![0u8; 64 * 1024];
        let mut total = 0usize;
        while total < len {
            let want = (len - total).min(buffer.len());
            let read = match pos_in {
                Some(pos) => input.file.pread(pos, &mut buffer[..want]),
                None => input.file.read(&mut buffer[..want]),
            };
            let read = match read {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if total == 0 => return Err(e),
                Err(_) => break,
            };
            let mut written = 0usize;
            while written < read {
                let chunk = &buffer[written..read];
                let result = match pos_out {
                    Some(pos) => output.file.pwrite(pos + written as u64, chunk),
                    None => output.file.write(chunk),
                };
                match result {
                    Ok(0) => break,
                    Ok(n) => written += n,
                    Err(VfsError::Interrupted) => continue,
                    Err(e) if total == 0 && written == 0 => return Err(e),
                    Err(_) => break,
                }
            }
            if let Some(pos) = pos_in.as_mut() {
                *pos += written as u64;
            } else if written < read {
                // Return the unconsumed input to the file position.
                let back = (read - written) as i64;
                input.file.seek(-back, abi::SEEK_CUR)?;
            }
            if let Some(pos) = pos_out.as_mut() {
                *pos += written as u64;
            }
            total += written;
            if written < read {
                break;
            }
        }
        if let Some(pos) = pos_in {
            uaccess::write_value(off_in, &(pos as i64))?;
        }
        if let Some(pos) = pos_out {
            uaccess::write_value(off_out, &(pos as i64))?;
        }
        Ok(total as i64)
    })())
}

const MAX_HANDLE_SZ: u32 = 128;
const AT_HANDLE_MNT_ID_UNIQUE: u32 = 0x001;
const AT_HANDLE_CONNECTABLE: u32 = 0x002;
const AT_HANDLE_FID: u32 = 0x200;
const AT_SYMLINK_FOLLOW: u32 = 0x400;
/// `FILEID_INO64_GEN`: 64-bit inode number followed by a 32-bit generation.
const FILEID_INO64_GEN: i32 = 0x81;
const HANDLE_BYTES: u32 = 12;
const FILEID_KERNFS: i32 = 0xfe;

/// Linux `name_to_handle_at(2)`. Handles encode the inode number and a zero
/// generation. procfs has no export operations, so like Linux it only
/// produces comparison-only handles (`AT_HANDLE_FID`) there.
pub fn name_to_handle_at(dirfd: i32, pointer: u64, handle: u64, mount_id: u64, flags: u32) -> i64 {
    status((|| {
        if flags
            & !(abi::AT_EMPTY_PATH
                | AT_SYMLINK_FOLLOW
                | AT_HANDLE_FID
                | AT_HANDLE_MNT_ID_UNIQUE
                | AT_HANDLE_CONNECTABLE)
            != 0
            || (flags & AT_HANDLE_FID != 0 && flags & AT_HANDLE_CONNECTABLE != 0)
        {
            return Err(VfsError::InvalidArgument);
        }
        let (inode, path) = resolve(
            dirfd,
            pointer,
            flags & abi::AT_EMPTY_PATH != 0,
            flags & AT_SYMLINK_FOLLOW != 0,
        )?;
        let meta = inode.metadata()?;
        let (mount, _) = vfs::find_mount(&path)?;
        if flags & AT_HANDLE_FID == 0 && mount.fs_type == "proc" {
            return Err(VfsError::NotSupported);
        }
        let requested: u32 = uaccess::read_value(handle)?;
        if requested > MAX_HANDLE_SZ {
            return Err(VfsError::InvalidArgument);
        }
        // Linux kernfs_encode_fh exports the node id as two u32 words.
        let (size, kind) = if matches!(mount.fs_type, "cgroup2" | "sysfs") {
            (8u32, FILEID_KERNFS)
        } else {
            (HANDLE_BYTES, FILEID_INO64_GEN)
        };
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&size.to_ne_bytes());
        header[4..8].copy_from_slice(&kind.to_ne_bytes());
        if requested < size {
            // Report the size needed, as Linux does with EOVERFLOW.
            uaccess::write_value(handle, &size)?;
            return Err(VfsError::Overflow);
        }
        let mut body = [0u8; HANDLE_BYTES as usize];
        body[0..8].copy_from_slice(&meta.ino.to_ne_bytes());
        uaccess::write(handle, &header)?;
        uaccess::write(handle + 8, &body[..size as usize])?;
        if flags & AT_HANDLE_MNT_ID_UNIQUE != 0 {
            uaccess::write_value(mount_id, &mount.id)?;
        } else {
            uaccess::write_value(mount_id, &(mount.id as i32))?;
        }
        Ok(0)
    })())
}

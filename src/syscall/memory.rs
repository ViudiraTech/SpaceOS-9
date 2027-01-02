/*
 *       src/syscall/memory.rs
 *       Linux memory syscalls with per-process page ownership
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

use crate::{
    user::{
        address_space::{PAGE_SIZE, UserAddressSpace, align_up},
        uaccess,
    },
    vfs::{VfsError, abi},
};
const MAP_SHARED: u32 = 1;
const MAP_PRIVATE: u32 = 2;
const MAP_SHARED_VALIDATE: u32 = 3;
const MAP_FIXED: u32 = 0x10;
const MAP_ANONYMOUS: u32 = 0x20;
const MAP_GROWSDOWN: u32 = 0x100;
const MAP_DENYWRITE: u32 = 0x800;
const MAP_EXECUTABLE: u32 = 0x1000;
const MAP_LOCKED: u32 = 0x2000;
const MAP_NORESERVE: u32 = 0x4000;
const MAP_POPULATE: u32 = 0x8000;
const MAP_NONBLOCK: u32 = 0x10000;
const MAP_STACK: u32 = 0x20000;
const MAP_HUGETLB: u32 = 0x40000;
const MAP_FIXED_NOREPLACE: u32 = 0x100000;
const KNOWN_FLAGS: u32 = MAP_SHARED
    | MAP_PRIVATE
    | MAP_FIXED
    | MAP_ANONYMOUS
    | MAP_GROWSDOWN
    | MAP_DENYWRITE
    | MAP_EXECUTABLE
    | MAP_LOCKED
    | MAP_NORESERVE
    | MAP_POPULATE
    | MAP_NONBLOCK
    | MAP_STACK
    | MAP_FIXED_NOREPLACE;

pub fn mmap(hint: u64, length: u64, prot: u32, flags: u32, fd: i32, offset: u64) -> i64 {
    let mut populate = false;
    let result = (|| -> Result<u64, VfsError> {
        let length = align_up(length)
            .filter(|&n| n != 0)
            .ok_or(VfsError::InvalidArgument)?;
        let kind = flags & 3;
        if prot & !7 != 0 || offset & 4095 != 0 || kind == 0 {
            return Err(VfsError::InvalidArgument);
        }
        if flags & MAP_HUGETLB != 0 {
            return Err(VfsError::NoMemory);
        }
        if kind == MAP_SHARED_VALIDATE && flags & !(KNOWN_FLAGS | MAP_SHARED_VALIDATE) != 0 {
            return Err(VfsError::MessageNotSupported);
        }
        let shared = kind != MAP_PRIVATE;
        let file = if flags & MAP_ANONYMOUS == 0 {
            let f = super::get_open_file(fd)?.file;
            if !f.can_read() {
                return Err(VfsError::PermissionDenied);
            }
            if shared && prot & 2 != 0 && !f.can_write() {
                return Err(VfsError::PermissionDenied);
            }
            offset
                .checked_add(length)
                .ok_or(VfsError::InvalidArgument)?;
            // A filesystem may sleep here, so ask before taking the space lock.
            if !shared {
                // Device nodes without file contents have nothing to copy.
                let meta = f.inode.metadata()?;
                if !matches!(
                    meta.kind,
                    crate::vfs::InodeKind::Regular
                        | crate::vfs::InodeKind::CharDevice
                        | crate::vfs::InodeKind::BlockDevice
                ) {
                    return Err(VfsError::NoDevice);
                }
            }
            Some(f)
        } else {
            None
        };
        // Shared anonymous memory is an unnamed memfd that fork keeps shared.
        let anonymous_shared = if file.is_none() && shared {
            let (memfd, _) =
                crate::ipc::memfd::MemFd::create(alloc::string::String::from("dev/zero"), 0)?;
            memfd.setup_shared(length, flags & MAP_NORESERVE != 0)?;
            Some(memfd)
        } else {
            None
        };
        let shared_prot = if shared {
            file.as_ref()
                .and_then(|f| {
                    f.inode.prepare_shared_mmap().map(|result| {
                        result.map(|prot| if f.can_write() { prot } else { prot & !2 })
                    })
                })
                .transpose()?
        } else {
            None
        };
        if shared_prot.is_some_and(|max| prot & !max != 0) {
            return Err(VfsError::PermissionDenied);
        }
        let space = uaccess::current_space()?;
        let limit = super::linux::memlock_limit();
        let mut space = space.lock();
        if flags & MAP_LOCKED != 0 || space.future_lock != 0 {
            if limit == 0 && flags & MAP_LOCKED != 0 {
                return Err(VfsError::NotPermitted);
            }
            if space.locked_bytes().saturating_add(length) > limit {
                return Err(VfsError::WouldBlock);
            }
            populate = flags & MAP_LOCKED != 0 || space.future_lock & 4 == 0;
        }
        let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
        let address = if fixed {
            if hint & 4095 != 0 || !UserAddressSpace::valid_range(hint, length as usize) {
                return Err(VfsError::InvalidArgument);
            }
            if flags & MAP_FIXED_NOREPLACE != 0 && space.range_in_use(hint, hint + length) {
                return Err(VfsError::AlreadyExists);
            }
            space.unmap(hint, length)?;
            hint
        } else {
            let hint = align_up(hint).unwrap_or(0);
            space
                .find_free(hint, length)
                .map_err(|_| VfsError::NoMemory)?
        };
        if let Some(memfd) = anonymous_shared {
            crate::vfs::Inode::mmap(memfd.as_ref(), &mut space, address, length, 0, prot)?;
        } else if let Some(file) = file {
            if let Some(max_prot) = shared_prot {
                space.map_lazy(
                    address,
                    length,
                    prot,
                    max_prot,
                    Some(file.inode.clone()),
                    offset,
                    true,
                )?;
            } else if shared
                && (&*file.inode as &dyn core::any::Any).is::<crate::ipc::memfd::MemFd>()
            {
                let max_prot = if file.can_write() { 7 } else { 5 };
                space.map_lazy(
                    address,
                    length,
                    prot,
                    max_prot,
                    Some(file.inode.clone()),
                    offset,
                    true,
                )?;
            } else if shared {
                file.inode.mmap(&mut space, address, length, offset, prot)?;
                if !file.can_write() {
                    space.restrict_permissions(address, length, 5)?;
                }
            } else {
                space.map_with_reservation(
                    address,
                    length,
                    prot,
                    7,
                    Some(file.inode.clone()),
                    offset,
                    false,
                    flags & MAP_NORESERVE != 0,
                )?;
            }
        } else {
            space.map_with_reservation(
                address,
                length,
                prot,
                7,
                None,
                0,
                false,
                flags & MAP_NORESERVE != 0,
            )?;
        }
        if flags & MAP_LOCKED != 0 {
            space.set_lock(address, address + length, true, limit)?
        }
        Ok(address)
    })();
    match result {
        Ok(address) => {
            if populate || flags & MAP_POPULATE != 0 {
                let _ = uaccess::prefault(address, length as usize, false);
            }
            address as i64
        }
        Err(e) => e.to_errno(),
    }
}

pub fn mseal(address: u64, length: u64, flags: u64) -> i64 {
    if flags != 0 || address & 4095 != 0 {
        return -abi::EINVAL;
    }
    let Some(end) = align_up(length).and_then(|len| address.checked_add(len)) else {
        return -abi::EINVAL;
    };
    if end == address {
        return 0;
    }
    match uaccess::current_space().and_then(|s| s.lock().seal(address, end)) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn munmap(address: u64, length: u64) -> i64 {
    if length == 0 {
        return -abi::EINVAL;
    }
    match uaccess::current_space().and_then(|s| s.lock().unmap(address, length)) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn mprotect(address: u64, length: u64, prot: u32) -> i64 {
    if length == 0 {
        return 0;
    }
    match uaccess::current_space().and_then(|s| s.lock().protect(address, length, prot)) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

const MREMAP_MAYMOVE: u32 = 1;
const MREMAP_FIXED: u32 = 2;
const MREMAP_DONTUNMAP: u32 = 4;

pub fn mremap(old: u64, old_size: u64, new_size: u64, flags: u32, new_address: u64) -> i64 {
    let result = (|| -> Result<u64, VfsError> {
        if old & 4095 != 0 || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        if flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 && flags & MREMAP_MAYMOVE == 0 {
            return Err(VfsError::InvalidArgument);
        }
        // userfaultfd-style source preservation has no consumer in this kernel.
        if flags & MREMAP_DONTUNMAP != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let new_size = align_up(new_size)
            .filter(|&n| n != 0)
            .ok_or(VfsError::InvalidArgument)?;
        let old_size = align_up(old_size).ok_or(VfsError::InvalidArgument)?;
        let fixed = (flags & MREMAP_FIXED != 0).then_some(new_address);
        let space = uaccess::current_space()?;
        let mut space = space.lock();
        if old_size == 0 {
            if flags & MREMAP_MAYMOVE == 0 {
                return Err(VfsError::InvalidArgument);
            }
            return space.duplicate_shared(old, new_size, fixed);
        }
        space
            .remap(old, old_size, new_size, flags & MREMAP_MAYMOVE != 0, fixed)
            .map_err(|error| match error {
                VfsError::Fault => VfsError::Fault,
                other => other,
            })
    })();
    match result {
        Ok(address) => address as i64,
        Err(e) => e.to_errno(),
    }
}

const MADV_DONTNEED: u32 = 4;
const MADV_FREE: u32 = 8;

/// Advisory calls succeed as no-ops; `MADV_DONTNEED` has real effect because
/// allocators depend on it to zero and release pages.
pub fn madvise(address: u64, length: u64, advice: u32) -> i64 {
    if address & 4095 != 0 {
        return -abi::EINVAL;
    }
    let Some(length) = align_up(length) else {
        return -abi::EINVAL;
    };
    if length == 0 {
        return 0;
    }
    let space = match uaccess::current_space() {
        Ok(space) => space,
        Err(e) => return e.to_errno(),
    };
    let mut space = space.lock();
    if !space.range_mapped(address, length) {
        return -abi::ENOMEM;
    }
    if matches!(advice, 4 | 8 | 9 | 10 | 18 | 24 | 102)
        && let Err(e) = space.check_discard(address, address.saturating_add(length))
    {
        return e.to_errno();
    }
    if matches!(advice, 4 | 8) && space.any_locked(address, address + length) {
        return -abi::EINVAL;
    }
    match advice {
        MADV_DONTNEED | MADV_FREE => match space.discard_private(address, length) {
            Ok(()) => 0,
            Err(e) => e.to_errno(),
        },
        10 | 11 | 16..=19 => space
            .advise_inheritance(address, address + length, advice)
            .map_or_else(|e| e.to_errno(), |_| 0),
        // Access and reclaim hints do not mandate an immediate change.
        0..=3 | 12..=15 | 20..=21 => 0,
        9 => -abi::EOPNOTSUPP,
        _ => -abi::EINVAL,
    }
}

/// Writes through shared mappings are already visible; flush is a no-op for
/// memory-backed files and syncs on-disk ones through fsync.
pub fn msync(address: u64, length: u64, flags: u32) -> i64 {
    if address & 4095 != 0 || flags & !7 != 0 || (flags & 1 != 0 && flags & 4 != 0) {
        return -abi::EINVAL;
    }
    let Some(length) = align_up(length) else {
        return -abi::EINVAL;
    };
    let Some(end) = address.checked_add(length) else {
        return -abi::ENOMEM;
    };
    if length == 0 {
        return 0;
    }
    let space = match uaccess::current_space() {
        Ok(space) => space,
        Err(e) => return e.to_errno(),
    };
    // Inode sync can sleep or fault. Never hold the address space across I/O.
    let (mapped, targets) = {
        let guard = space.lock();
        if flags & 2 != 0 && guard.any_locked(address, end) {
            return -abi::EBUSY;
        }
        let mapped = guard.range_mapped(address, length);
        if flags & 4 == 0 {
            return if mapped { 0 } else { -abi::ENOMEM };
        }
        (mapped, guard.sync_targets(address, end))
    };
    for (inode, from, to) in targets {
        if let Err(e) = inode.sync_mapping(from, to) {
            return e.to_errno();
        }
    }
    if mapped { 0 } else { -abi::ENOMEM }
}

/// Query the default task/VMA policy or the node backing a user page.
/// Only a node lookup faults in memory; policy queries also cover PROT_NONE.
pub fn get_mempolicy(mode: u64, mask: u64, maxnode: u64, address: u64, flags: u64) -> i64 {
    const MPOL_DEFAULT: i32 = 0;
    const MPOL_F_NODE: u64 = 1;
    const MPOL_F_ADDR: u64 = 2;
    const MPOL_F_MEMS_ALLOWED: u64 = 4;
    const NODE_AT_ADDR: u64 = MPOL_F_NODE | MPOL_F_ADDR;

    let result = (|| -> Result<(), VfsError> {
        if mask != 0 && maxnode < 1 {
            return Err(VfsError::InvalidArgument);
        }
        // No task or VMA has an explicit policy. NODE without ADDR would
        // require an interleave policy; MEMS_ALLOWED ignores the address.
        let (value, nodes) = match flags {
            0 if address == 0 => (MPOL_DEFAULT, 0u64),
            MPOL_F_MEMS_ALLOWED => (0, 1),
            MPOL_F_ADDR => {
                if !uaccess::current_space()?.lock().contains(address) {
                    return Err(VfsError::Fault);
                }
                (MPOL_DEFAULT, 0)
            }
            NODE_AT_ADDR => {
                let space = uaccess::current_space()?;
                let page = address & !(PAGE_SIZE - 1);
                loop {
                    if let Some(node) = space.lock().page_node(page)? {
                        break (node, 0);
                    }
                    if !uaccess::resolve_fault(&space, page, false, false)? {
                        return Err(VfsError::Fault);
                    }
                }
            }
            _ => return Err(VfsError::InvalidArgument),
        };
        if mode != 0 {
            uaccess::write_value(mode, &value).map_err(|_| VfsError::Fault)?;
        }
        if mask != 0 {
            // Linux copy_nodes_to_user rounds maxnode - 1 to whole words
            // and clears the excess before copying the native bitmap.
            let bytes = (maxnode - 1).wrapping_add(63) / 64 * 8;
            if bytes > PAGE_SIZE {
                return Err(VfsError::InvalidArgument);
            }
            if bytes > 8 {
                let tail = mask.checked_add(8).ok_or(VfsError::Fault)?;
                uaccess::clear_user(tail, (bytes - 8) as usize).map_err(|_| VfsError::Fault)?;
            }
            if bytes != 0 {
                uaccess::write_value(mask, &nodes).map_err(|_| VfsError::Fault)?;
            }
        }
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

/// `mincore`: this kernel has no swap, so a page is resident or reserved.
pub fn mincore(address: u64, length: u64, vector: u64) -> i64 {
    if address & 4095 != 0 {
        return -abi::EINVAL;
    }
    let Some(length) = align_up(length) else {
        return -abi::EINVAL;
    };
    let pages = (length / 4096) as usize;
    let mut output = alloc::vec![0u8; pages];
    {
        let space = match uaccess::current_space() {
            Ok(space) => space,
            Err(e) => return e.to_errno(),
        };
        let space = space.lock();
        if !space.range_mapped(address, length) {
            return -abi::ENOMEM;
        }
        for (index, slot) in output.iter_mut().enumerate() {
            *slot = u8::from(space.page_present(address + index as u64 * 4096));
        }
    }
    match uaccess::write(vector, &output) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

pub fn mlock(address: u64, length: u64, lock: bool, flags: u32) -> i64 {
    if flags & !1 != 0 {
        return -abi::EINVAL;
    }
    let limit = super::linux::memlock_limit();
    if lock && limit == 0 {
        return -abi::EPERM;
    }
    let start = address & !4095;
    let Some(end) = address.checked_add(length).and_then(align_up) else {
        return -abi::EINVAL;
    };
    if start == end {
        return 0;
    }
    let space = match uaccess::current_space() {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    if let Err(e) = space.lock().set_lock(start, end, lock, limit) {
        return e.to_errno();
    }
    if lock && flags == 0 && uaccess::prefault(start, (end - start) as usize, false).is_err() {
        return -abi::EAGAIN;
    }
    0
}

pub fn mlockall(flags: u32, unlock: bool) -> i64 {
    if !unlock && (flags & 3 == 0 || flags & !7 != 0) {
        return -abi::EINVAL;
    }
    let limit = super::linux::memlock_limit();
    if !unlock && limit == 0 {
        return -abi::EPERM;
    }
    let space = match uaccess::current_space() {
        Ok(s) => s,
        Err(e) => return e.to_errno(),
    };
    let ranges = match space.lock().lock_all(flags, limit) {
        Ok(r) => r,
        Err(e) => return e.to_errno(),
    };
    for (start, len) in ranges {
        let _ = uaccess::prefault(start, len as usize, false);
    }
    0
}

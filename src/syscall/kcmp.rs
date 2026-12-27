/*
 *
 *       src/syscall/kcmp.rs
 *       Whether two tasks share a kernel resource
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! `kcmp(2)`, by Linux `kernel/kcmp.c`.
//!
//! Graphics libraries ask it whether two descriptors are the same open device,
//! and checkpoint tools how a group of tasks hangs together.

use crate::{
    ipc::epoll::EpollInstance,
    sched::{self, TaskRef},
    sync::SpinLock,
    user::uaccess,
    vfs::{VfsError, permission},
};
use alloc::sync::Arc;

const KCMP_FILE: u32 = 0;
const KCMP_VM: u32 = 1;
const KCMP_FILES: u32 = 2;
const KCMP_FS: u32 = 3;
const KCMP_SIGHAND: u32 = 4;
const KCMP_IO: u32 = 5;
const KCMP_SYSVSEM: u32 = 6;
const KCMP_EPOLL_TFD: u32 = 7;
const KCMP_TYPES: usize = 8;

/// Two numbers per type that hide the addresses behind a result.
static COOKIES: SpinLock<Option<[[u64; 2]; KCMP_TYPES]>> = SpinLock::new(None);

fn cookies(kind: u32) -> Result<[u64; 2], VfsError> {
    let mut cookies = COOKIES.lock();
    if let Some(cookies) = &*cookies {
        return Ok(cookies[kind as usize]);
    }
    let mut bytes = [0u8; KCMP_TYPES * 16];
    crate::random::fill(&mut bytes)?;
    let word = |at: usize| u64::from_ne_bytes(bytes[at * 8..at * 8 + 8].try_into().unwrap());
    // Multiplying by an odd number maps no two values to the same.
    let fresh = core::array::from_fn(|kind| [word(kind * 2), word(kind * 2 + 1) | 1 << 63 | 1]);
    Ok(cookies.insert(fresh)[kind as usize])
}

/// 0 for the same object, else 1 or 2 by an order that is good for sorting but
/// does not tell which address is lower.
fn compare(first: usize, second: usize, kind: u32) -> Result<i64, VfsError> {
    let [flip, scale] = cookies(kind)?;
    let place = |object: usize| (object as u64 ^ flip).wrapping_mul(scale) as i64;
    Ok(match place(first).cmp(&place(second)) {
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Less => 1,
        core::cmp::Ordering::Greater => 2,
    })
}

fn address<T: ?Sized>(object: &Arc<T>) -> usize {
    Arc::as_ptr(object).cast::<()>() as usize
}

/// The open file behind a descriptor number, which Linux takes as 32 bits.
fn file(task: &TaskRef, fd: u64) -> Result<usize, VfsError> {
    let entry = task.files().read().get(fd as u32 as usize);
    Ok(address(&entry.ok_or(VfsError::BadFileDescriptor)?.file))
}

/// `struct kcmp_epoll_slot`: the `offset`th interest in number `target` that an
/// epoll instance has. A number has several once it was closed and reused while
/// a duplicate kept the old file open.
fn epoll_target(task: &TaskRef, slot: u64) -> Result<usize, VfsError> {
    let [instance, target, offset] = uaccess::read_value::<[u32; 3]>(slot)?;
    let entry = task.files().read().get(instance as usize);
    let inode = entry.ok_or(VfsError::BadFileDescriptor)?.file.inode.clone();
    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    let instance = any
        .downcast::<EpollInstance>()
        .map_err(|_| VfsError::InvalidArgument)?;
    instance
        .target(target as i32, offset as usize)
        .ok_or(VfsError::NotFound)
}

pub fn kcmp(pid1: i32, pid2: i32, kind: u32, idx1: u64, idx2: u64) -> i64 {
    let result = (|| {
        let find = |pid: i32| {
            u64::try_from(pid)
                .ok()
                .and_then(|id| sched::ns::current_ns_proxy().pid.vpid_to_global(id))
                .and_then(sched::find_by_ltid)
                .ok_or(VfsError::NoSuchProcess)
        };
        let (first, second) = (find(pid1)?, find(pid2)?);
        if !permission::may_trace(&first) || !permission::may_trace(&second) {
            return Err(VfsError::NotPermitted);
        }
        let both = |object: fn(&TaskRef) -> usize| compare(object(&first), object(&second), kind);
        match kind {
            KCMP_FILE => compare(file(&first, idx1)?, file(&second, idx2)?, kind),
            KCMP_VM => both(|task| task.address_space().map_or(0, |space| address(&space))),
            KCMP_FILES => both(|task| address(&task.files())),
            KCMP_FS => both(|task| address(&task.fs())),
            KCMP_SIGHAND => both(|task| address(&task.signals())),
            KCMP_IO => both(|task| task.io_context().map_or(0, |context| address(&context))),
            // There are no System V semaphores, and so no lists of what to undo.
            KCMP_SYSVSEM => Err(VfsError::NotSupported),
            KCMP_EPOLL_TFD => compare(file(&first, idx1)?, epoll_target(&second, idx2)?, KCMP_FILE),
            _ => Err(VfsError::InvalidArgument),
        }
    })();
    result.unwrap_or_else(|error| error.to_errno())
}

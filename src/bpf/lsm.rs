/*
 *
 *       src/bpf/lsm.rs
 *       BPF LSM file_open hook and tracing link lifecycle
 *       (kernel/bpf/bpf_lsm.c, security/security.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::{ctx::Ctx, prog::BpfProg};
use crate::{sync::SpinLock, vfs::VfsError};

pub const BPF_LINK_TYPE_TRACING: u32 = 2;

static NEXT_LINK_ID: AtomicU32 = AtomicU32::new(1);
static HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
static FILE_OPEN_PROGS: SpinLock<Vec<(u32, Arc<BpfProg>)>> = SpinLock::new(Vec::new());

/// Fd-backed tracing link for `lsm/file_open`; dropping the last reference
/// detaches the program, matching `bpf_link_release`.
pub struct BpfLink {
    pub id: u32,
    pub link_type: u32,
    pub prog: Arc<BpfProg>,
}

impl Drop for BpfLink {
    fn drop(&mut self) {
        let mut list = FILE_OPEN_PROGS.lock();
        let before = list.len();
        list.retain(|(id, _)| *id != self.id);
        if list.len() != before {
            HOOK_COUNT.store(list.len(), Ordering::Release);
        }
    }
}

pub fn attach_file_open(prog: Arc<BpfProg>) -> Arc<BpfLink> {
    let id = NEXT_LINK_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut list = FILE_OPEN_PROGS.lock();
        list.push((id, prog.clone()));
        HOOK_COUNT.store(list.len(), Ordering::Release);
    }
    Arc::new(BpfLink {
        id,
        link_type: BPF_LINK_TYPE_TRACING,
        prog,
    })
}

#[inline]
pub fn hooks_enabled() -> bool {
    HOOK_COUNT.load(Ordering::Acquire) != 0
}

/// Run every attached `lsm/file_open` program in attachment order, threading
/// the previous program's return value as argument 1 (`ret`), matching
/// Linux `call_int_hook(file_open, ...)`.
pub fn file_open(magic: u64) -> Result<(), VfsError> {
    if !hooks_enabled() {
        return Ok(());
    }
    let progs: Vec<Arc<BpfProg>> = FILE_OPEN_PROGS
        .lock()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    let mut ret: i32 = 0;
    for prog in progs {
        let verdict = prog.run(&Ctx::LsmFileOpen { magic, ret }) as i32;
        if verdict != 0 {
            ret = verdict;
        }
    }
    if ret < 0 {
        match -ret as i64 {
            crate::vfs::abi::EACCES => Err(VfsError::PermissionDenied),
            _ => Err(VfsError::NotPermitted),
        }
    } else {
        Ok(())
    }
}

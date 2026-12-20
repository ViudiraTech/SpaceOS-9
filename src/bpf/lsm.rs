/*
 *
 *       src/bpf/lsm.rs
 *       BPF LSM file_open hook and tracing link lifecycle
 *       (kernel/bpf/bpf_lsm.c, kernel/bpf/syscall.c, security/security.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use super::{
    btf::{BTF_ID_LSM_FILE_OPEN, VMLINUX_BTF_ID},
    ctx::{BPF_LSM_MAC, Ctx},
    map::Errno,
    prog::BpfProg,
};
use crate::{sync::SpinLock, vfs::VfsError, vfs::abi};

pub const BPF_LINK_TYPE_TRACING: u32 = 2;

static NEXT_LINK_ID: AtomicU32 = AtomicU32::new(1);
static HOOK_COUNT: AtomicUsize = AtomicUsize::new(0);
static FILE_OPEN_LINKS: SpinLock<Vec<Arc<LinkEntry>>> = SpinLock::new(Vec::new());
static LINKS: SpinLock<BTreeMap<u32, Weak<BpfLink>>> = SpinLock::new(BTreeMap::new());

struct LinkEntry {
    id: u32,
    prog: SpinLock<Arc<BpfProg>>,
}

/// Fd-backed tracing link. The internal slot supports replacement and
/// teardown; Linux exposes only last-reference release for tracing links.
pub struct BpfLink {
    pub id: u32,
    pub link_type: u32,
    pub attach_type: u32,
    pub target_obj_id: u32,
    pub target_btf_id: u32,
    pub cookie: u64,
    entry: Arc<LinkEntry>,
    detached: AtomicBool,
}

impl BpfLink {
    pub fn prog(&self) -> Arc<BpfProg> {
        self.entry.prog.lock().clone()
    }

    pub fn update(
        &self,
        new_prog: Arc<BpfProg>,
        old_prog: Option<&Arc<BpfProg>>,
    ) -> Result<(), Errno> {
        let mut slot = self.entry.prog.lock();
        if self.detached.load(Ordering::Acquire) {
            return Err(abi::EINVAL);
        }
        if let Some(expected) = old_prog
            && !Arc::ptr_eq(&slot, expected)
        {
            return Err(abi::EPERM);
        }
        *slot = new_prog;
        Ok(())
    }

    pub fn detach(&self) -> Result<(), Errno> {
        if self.detached.swap(true, Ordering::AcqRel) {
            return Err(abi::ENOENT);
        }
        let mut list = FILE_OPEN_LINKS.lock();
        list.retain(|item| item.id != self.id);
        HOOK_COUNT.store(list.len(), Ordering::Release);
        Ok(())
    }
}

impl Drop for BpfLink {
    fn drop(&mut self) {
        let _ = self.detach();
    }
}

pub fn attach_file_open(prog: Arc<BpfProg>) -> Arc<BpfLink> {
    attach_file_open_with_cookie(prog, 0)
}

pub fn attach_file_open_with_cookie(prog: Arc<BpfProg>, cookie: u64) -> Arc<BpfLink> {
    let id = NEXT_LINK_ID.fetch_add(1, Ordering::Relaxed);
    let entry = Arc::new(LinkEntry {
        id,
        prog: SpinLock::new(prog),
    });
    {
        let mut list = FILE_OPEN_LINKS.lock();
        list.push(entry.clone());
        HOOK_COUNT.store(list.len(), Ordering::Release);
    }
    let link = Arc::new(BpfLink {
        id,
        link_type: BPF_LINK_TYPE_TRACING,
        attach_type: BPF_LSM_MAC,
        target_obj_id: VMLINUX_BTF_ID,
        target_btf_id: BTF_ID_LSM_FILE_OPEN,
        cookie,
        entry,
        detached: AtomicBool::new(false),
    });
    let mut table = LINKS.lock();
    table.retain(|_, w| w.strong_count() != 0);
    table.insert(id, Arc::downgrade(&link));
    link
}

pub fn link_by_id(id: u32) -> Option<Arc<BpfLink>> {
    LINKS.lock().get(&id).and_then(Weak::upgrade)
}

pub fn next_link_id(start: u32) -> Option<u32> {
    LINKS
        .lock()
        .range(start.saturating_add(1)..)
        .find(|(_, w)| w.strong_count() != 0)
        .map(|(id, _)| *id)
}

#[inline]
pub fn hooks_enabled() -> bool {
    HOOK_COUNT.load(Ordering::Acquire) != 0
}

/// Run attached `lsm/file_open` programs in attachment order, stopping at the
/// first non-zero verdict. Matches Linux `BPF_TRAMP_MODIFY_RETURN`
/// (`invoke_bpf_mod_ret` in `arch/x86/net/bpf_jit_comp.c`) and
/// `call_int_hook(file_open, ...)` in `security/security.c`.
pub fn file_open(magic: u64) -> Result<(), VfsError> {
    if !hooks_enabled() {
        return Ok(());
    }
    let progs: Vec<Arc<BpfProg>> = FILE_OPEN_LINKS
        .lock()
        .iter()
        .map(|entry| entry.prog.lock().clone())
        .collect();
    let mut ret: i32 = 0;
    for prog in progs {
        ret = prog.run(&Ctx::LsmFileOpen { magic, ret }) as i32;
        if ret != 0 {
            break;
        }
    }
    match -i64::from(ret) {
        0 => Ok(()),
        abi::EACCES => Err(VfsError::PermissionDenied),
        abi::EPERM => Err(VfsError::NotPermitted),
        errno @ 1..=4095 => Err(VfsError::HookErrno(errno as u16)),
        _ => Err(VfsError::NotPermitted),
    }
}

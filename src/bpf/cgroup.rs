/*
 *
 *       src/bpf/cgroup.rs
 *       cgroup BPF attachment and hook execution (kernel/bpf/cgroup.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Each cgroup keeps, per attach type, the list of programs attached to it
//! directly and the attach mode (`0`, `BPF_F_ALLOW_OVERRIDE` or
//! `BPF_F_ALLOW_MULTI`). The programs that run for a cgroup are computed
//! from the cgroup and its ancestors with the rules of Linux's
//! `compute_effective_progs`: the cgroup's own programs first, then each
//! ancestor's, where an ancestor contributes only if nothing was collected
//! yet or it was attached with `BPF_F_ALLOW_MULTI`. Linux caches that list
//! per cgroup and rebuilds it on every change; this kernel computes it when
//! a hook runs, which gives the same list without a propagation step.
//! Every program in the list runs, and the hook denies if any returned 0
//! (`bpf_prog_run_array_cg`).

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{
    ctx::{
        self, BPF_CGROUP_DEVICE, BPF_CGROUP_INET_EGRESS, BPF_CGROUP_INET_INGRESS, Ctx, DevCtx,
        SkbCtx,
    },
    map::Errno,
    prog::BpfProg,
};
use crate::{sync::SpinLock, vfs::abi, vfs::cgroup::CgroupNode};

pub const BPF_F_ALLOW_OVERRIDE: u32 = 1 << 0;
pub const BPF_F_ALLOW_MULTI: u32 = 1 << 1;
pub const BPF_F_REPLACE: u32 = 1 << 2;
/// `BPF_CGROUP_MAX_PROGS`.
const MAX_PROGS: usize = 64;

const ATYPES: usize = 3;

/// Index of `attach_type` in the per-cgroup tables (`to_cgroup_bpf_attach_type`).
pub fn atype(attach_type: u32) -> Option<usize> {
    match attach_type {
        BPF_CGROUP_INET_INGRESS => Some(0),
        BPF_CGROUP_INET_EGRESS => Some(1),
        BPF_CGROUP_DEVICE => Some(2),
        _ => None,
    }
}

/// Attachments in the whole system per attach type, so hooks on the packet
/// path cost one load while nothing is attached (`cgroup_bpf_enabled`).
static ENABLED: [AtomicUsize; ATYPES] = [const { AtomicUsize::new(0) }; ATYPES];
/// Serializes attach and detach across the hierarchy (`cgroup_bpf_lock`).
static HIERARCHY: SpinLock<()> = SpinLock::new(());

#[derive(Clone)]
struct Entry {
    prog: Arc<BpfProg>,
    flags: u32,
}

#[derive(Default)]
struct Slot {
    /// Most recently attached first, as `hlist_add_head` orders them.
    progs: Vec<Entry>,
    flags: u32,
    revision: u64,
}

/// `struct cgroup_bpf`, embedded in every cgroup.
pub struct CgroupBpf {
    slots: SpinLock<[Slot; ATYPES]>,
    dead: AtomicBool,
}

impl Default for CgroupBpf {
    fn default() -> Self {
        Self {
            slots: SpinLock::new(Default::default()),
            dead: AtomicBool::new(false),
        }
    }
}

impl Drop for CgroupBpf {
    fn drop(&mut self) {
        // cgroup_bpf_release(): the last reference to the cgroup is gone.
        for (index, slot) in self.slots.lock().iter().enumerate() {
            ENABLED[index].fetch_sub(slot.progs.len(), Ordering::AcqRel);
        }
    }
}

impl CgroupBpf {
    /// The cgroup was removed: no further attachments
    /// (`cgroup_bpf_offline`). Sockets created in it keep running its
    /// programs until they close, as in Linux.
    pub fn offline(&self) {
        self.dead.store(true, Ordering::Release);
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }
}

fn flags_of(cg: &CgroupNode, index: usize) -> (u32, usize) {
    let slots = cg.bpf.slots.lock();
    (slots[index].flags, slots[index].progs.len())
}

/// `hierarchy_allows_attach`.
fn hierarchy_allows_attach(cg: &Arc<CgroupNode>, index: usize) -> bool {
    let mut cur = cg.parent();
    while let Some(node) = cur {
        let (flags, count) = flags_of(&node, index);
        if flags & BPF_F_ALLOW_MULTI != 0 {
            return true;
        }
        if count == 1 {
            return flags & BPF_F_ALLOW_OVERRIDE != 0;
        }
        cur = node.parent();
    }
    true
}

/// `__cgroup_bpf_attach` for a program (links are not supported).
pub fn attach(
    cg: &Arc<CgroupNode>,
    prog: Arc<BpfProg>,
    replace: Option<Arc<BpfProg>>,
    attach_type: u32,
    flags: u32,
    revision: u64,
) -> Result<(), Errno> {
    let index = atype(attach_type).ok_or(abi::EINVAL)?;
    let saved_flags = flags & (BPF_F_ALLOW_OVERRIDE | BPF_F_ALLOW_MULTI);
    if (flags & BPF_F_ALLOW_OVERRIDE != 0 && flags & BPF_F_ALLOW_MULTI != 0)
        || (flags & BPF_F_REPLACE != 0 && flags & BPF_F_ALLOW_MULTI == 0)
        || replace.is_some() != (flags & BPF_F_REPLACE != 0)
    {
        return Err(abi::EINVAL);
    }
    let _guard = HIERARCHY.lock();
    if cg.bpf.is_dead() {
        return Err(abi::ENOENT);
    }
    let current_revision = cg.bpf.slots.lock()[index].revision;
    if revision != 0 && revision != current_revision {
        return Err(abi::ESTALE);
    }
    if !hierarchy_allows_attach(cg, index) {
        return Err(abi::EPERM);
    }
    let mut slots = cg.bpf.slots.lock();
    let slot = &mut slots[index];
    if !slot.progs.is_empty() && slot.flags != saved_flags {
        return Err(abi::EPERM);
    }
    if slot.progs.len() >= MAX_PROGS {
        return Err(abi::E2BIG);
    }
    // find_attach_entry().
    let existing = if flags & BPF_F_ALLOW_MULTI == 0 {
        if slot.progs.is_empty() { None } else { Some(0) }
    } else {
        let replacing = replace.as_ref();
        if slot.progs.iter().any(|entry| {
            Arc::ptr_eq(&entry.prog, &prog) && !replacing.is_some_and(|r| Arc::ptr_eq(r, &prog))
        }) {
            return Err(abi::EINVAL);
        }
        match replacing {
            Some(old) => Some(
                slot.progs
                    .iter()
                    .position(|entry| Arc::ptr_eq(&entry.prog, old))
                    .ok_or(abi::ENOENT)?,
            ),
            None => None,
        }
    };
    let entry = Entry { prog, flags };
    match existing {
        Some(at) => slot.progs[at] = entry,
        None => {
            slot.progs.insert(0, entry);
            ENABLED[index].fetch_add(1, Ordering::AcqRel);
        }
    }
    slot.flags = saved_flags;
    slot.revision += 1;
    Ok(())
}

/// `__cgroup_bpf_detach`. `prog` is `None` when the fd did not name a
/// program of the right type, which only a non-multi slot accepts.
pub fn detach(
    cg: &Arc<CgroupNode>,
    prog: Option<Arc<BpfProg>>,
    attach_type: u32,
    revision: u64,
) -> Result<(), Errno> {
    let index = atype(attach_type).ok_or(abi::EINVAL)?;
    let _guard = HIERARCHY.lock();
    let mut slots = cg.bpf.slots.lock();
    let slot = &mut slots[index];
    if revision != 0 && revision != slot.revision {
        return Err(abi::ESTALE);
    }
    // find_detach_entry().
    let at = if slot.flags & BPF_F_ALLOW_MULTI == 0 {
        if slot.progs.is_empty() {
            return Err(abi::ENOENT);
        }
        // Legacy mode detaches the single program even without its fd; the
        // caller holds CAP_SYS_ADMIN, which bpf(2) already required.
        0
    } else {
        let prog = prog.ok_or(abi::EINVAL)?;
        slot.progs
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.prog, &prog))
            .ok_or(abi::ENOENT)?
    };
    slot.progs.remove(at);
    slot.revision += 1;
    if slot.progs.is_empty() {
        slot.flags = 0;
    }
    ENABLED[index].fetch_sub(1, Ordering::AcqRel);
    Ok(())
}

/// Result of `__cgroup_bpf_query`.
pub struct Query {
    pub attach_flags: u32,
    pub prog_ids: Vec<u32>,
    pub prog_flags: Vec<u32>,
    pub revision: u64,
}

pub fn query(cg: &Arc<CgroupNode>, attach_type: u32, effective: bool) -> Result<Query, Errno> {
    let index = atype(attach_type).ok_or(abi::EINVAL)?;
    let _guard = HIERARCHY.lock();
    if effective {
        let progs = effective_progs(cg, index);
        return Ok(Query {
            attach_flags: 0,
            prog_ids: progs.iter().map(|prog| prog.id).collect(),
            prog_flags: Vec::new(),
            revision: 0,
        });
    }
    let slots = cg.bpf.slots.lock();
    let slot = &slots[index];
    Ok(Query {
        attach_flags: slot.flags,
        prog_ids: slot.progs.iter().map(|entry| entry.prog.id).collect(),
        prog_flags: slot.progs.iter().map(|_| slot.flags).collect(),
        revision: slot.revision,
    })
}

/// `compute_effective_progs`.
fn effective_progs(cg: &Arc<CgroupNode>, index: usize) -> Vec<Arc<BpfProg>> {
    let mut out = Vec::new();
    let mut cur = Some(cg.clone());
    while let Some(node) = cur {
        {
            let slots = node.bpf.slots.lock();
            let slot = &slots[index];
            if out.is_empty() || slot.flags & BPF_F_ALLOW_MULTI != 0 {
                out.extend(slot.progs.iter().map(|entry| entry.prog.clone()));
            }
        }
        cur = node.parent();
    }
    out
}

/// `bpf_prog_run_array_cg` without a return-value context: run every
/// program, OR together the bits above bit 0 (`ret_flags`), and report
/// whether all of them allowed.
fn run_array(cg: &Arc<CgroupNode>, index: usize, ctx: &Ctx<'_>) -> Option<(bool, u32)> {
    if ENABLED[index].load(Ordering::Acquire) == 0 {
        return None;
    }
    let progs = effective_progs(cg, index);
    if progs.is_empty() {
        return None;
    }
    let mut allowed = true;
    let mut flags = 0u32;
    for prog in &progs {
        let ret = prog.run(ctx) as u32;
        flags |= ret >> 1;
        if ret & 1 == 0 {
            allowed = false;
        }
    }
    Some((allowed, flags))
}

/// Packet metadata for the skb hooks. `data` starts at the network header.
pub struct Packet<'a> {
    pub data: &'a [u8],
    pub ethertype: u16,
    pub pkt_type: u32,
    pub mark: u32,
    pub priority: u32,
    pub ifindex: u32,
    pub ingress_ifindex: u32,
}

fn skb_ctx<'a>(packet: &Packet<'a>) -> Ctx<'a> {
    Ctx::Skb(SkbCtx {
        data: packet.data,
        pkt_type: packet.pkt_type,
        mark: packet.mark,
        protocol_be: packet.ethertype,
        priority: packet.priority,
        ingress_ifindex: packet.ingress_ifindex,
        ifindex: packet.ifindex,
    })
}

/// `BPF_CGROUP_RUN_PROG_INET_INGRESS` from `sk_filter_trim_cap`: `Err(EPERM)`
/// when any program dropped the packet.
pub fn inet_ingress(sk_cgroup: &Arc<CgroupNode>, packet: &Packet<'_>) -> Result<(), Errno> {
    match run_array(sk_cgroup, 0, &skb_ctx(packet)) {
        Some((false, _)) => Err(abi::EPERM),
        _ => Ok(()),
    }
}

/// `BPF_CGROUP_RUN_PROG_INET_EGRESS` as `ip_finish_output` and
/// `ip6_finish_output` interpret it. Bit 1 of a program's return value asks
/// for congestion notification (`NET_XMIT_CN`); this stack has no
/// congestion-window reduction to trigger, so a pass with CN transmits like
/// a pass, and a drop with CN fails like Linux's `NET_XMIT_DROP` does for
/// a datagram sender (`net_xmit_errno`: `ENOBUFS`).
pub fn inet_egress(sk_cgroup: &Arc<CgroupNode>, packet: &Packet<'_>) -> Result<(), Errno> {
    match run_array(sk_cgroup, 1, &skb_ctx(packet)) {
        Some((false, flags)) if flags & 1 != 0 => Err(abi::ENOBUFS),
        Some((false, _)) => Err(abi::EPERM),
        _ => Ok(()),
    }
}

/// Whether any skb program is attached anywhere, so callers can skip
/// building packet metadata.
pub fn skb_hooks_enabled(ingress: bool) -> bool {
    ENABLED[if ingress { 0 } else { 1 }].load(Ordering::Acquire) != 0
}

/// `devcgroup_check_permission` for the current task: `dev_type` is
/// `BPF_DEVCG_DEV_BLOCK`/`CHAR`, `access` a mask of `BPF_DEVCG_ACC_*`.
pub fn check_device(dev_type: u32, major: u32, minor: u32, access: u32) -> Result<(), Errno> {
    if ENABLED[2].load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    let cg = crate::vfs::cgroup::current_cgroup();
    let ctx = Ctx::Dev(DevCtx {
        access_type: (access << 16) | dev_type,
        major,
        minor,
    });
    match run_array(&cg, 2, &ctx) {
        Some((false, _)) => Err(abi::EPERM),
        _ => Ok(()),
    }
}

pub use ctx::{BPF_DEVCG_ACC_MKNOD, BPF_DEVCG_ACC_READ, BPF_DEVCG_ACC_WRITE};
pub use ctx::{BPF_DEVCG_DEV_BLOCK, BPF_DEVCG_DEV_CHAR};

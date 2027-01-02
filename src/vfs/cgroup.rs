/*
 *
 *       src/vfs/cgroup.rs
 *       Linux cgroups v2 unified hierarchy filesystem (/sys/fs/cgroup)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux cgroups v2 unified hierarchy (`cgroup2` filesystem) with `cpu`,
//! `memory`, and `pids` controllers and kernel enforcement hooks.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::{
    inode::{CacheMode, DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
    tree,
};
use crate::{sched, sync::SpinLock};

/// Linux `CGROUP2_SUPER_MAGIC`.
pub const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;

/// Controller bitmask flags for `cgroup.controllers` and `cgroup.subtree_control`.
pub const CTRL_CPU: u32 = 1 << 0;
pub const CTRL_MEMORY: u32 = 1 << 1;
pub const CTRL_PIDS: u32 = 1 << 2;
pub const CTRL_ALL: u32 = CTRL_CPU | CTRL_MEMORY | CTRL_PIDS;

pub const DEFAULT_CPU_WEIGHT: u32 = 100;
pub const MIN_CPU_WEIGHT: u32 = 1;
pub const MAX_CPU_WEIGHT: u32 = 10_000;

pub const DEFAULT_CPU_PERIOD_US: u64 = 100_000;
pub const MIN_CPU_PERIOD_US: u64 = 1_000;
pub const MAX_CPU_PERIOD_US: u64 = 1_000_000;

static NEXT_CGROUP_ID: AtomicU64 = AtomicU64::new(2);
static ROOT_CGROUP: SpinLock<Option<Arc<CgroupNode>>> = SpinLock::new(None);

/// A node in the unified cgroups v2 hierarchy.
pub struct CgroupNode {
    pub id: u64,
    pub name: String,
    parent: Option<Weak<CgroupNode>>,
    children: SpinLock<BTreeMap<String, Arc<CgroupNode>>>,
    subtree_control: SpinLock<u32>,
    // Attributes belong to the cgroup, not the ephemeral lookup inode.
    attrs: SpinLock<BTreeMap<u64, (u32, u32, Option<u32>)>>,
    procs: SpinLock<BTreeSet<u64>>,

    // CPU controller state.
    depth: usize,
    service: AtomicU64,
    direct: AtomicU64,
    floor: AtomicU64,
    wait_us: AtomicU64,
    cpu_weight: AtomicU32,
    cpu_quota_us: SpinLock<Option<u64>>,
    bandwidth_enabled: AtomicBool,
    cpu_period_us: AtomicU64,
    cpu_usage_us: AtomicU64,
    cpu_user_us: AtomicU64,
    cpu_system_us: AtomicU64,
    window_start_us: AtomicU64,
    window_usage_us: AtomicU64,
    nr_periods: AtomicU64,
    nr_throttled: AtomicU64,
    throttled_usec: AtomicU64,
    throttle_start: AtomicU64,

    // Memory controller state.
    memory_max: SpinLock<Option<u64>>,
    memory_current: AtomicU64,
    memory_peak: AtomicU64,
    oom_events: AtomicU64,
    max_events: AtomicU64,

    // PIDs controller state.
    pids_max: SpinLock<Option<u64>>,
    pids_current: AtomicU64,
    pids_max_events: AtomicU64,

    /// Attached BPF programs (`struct cgroup_bpf`).
    pub bpf: crate::bpf::cgroup::CgroupBpf,
}

impl CgroupNode {
    fn apply_attrs(&self, stat: &mut Stat) {
        if let Some(&(uid, gid, mode)) = self.attrs.lock().get(&stat.ino) {
            stat.uid = uid;
            stat.gid = gid;
            if let Some(mode) = mode {
                stat.mode = mode;
            }
        }
    }

    fn change_attrs(
        &self,
        ino: u64,
        owner: Option<(u32, u32)>,
        mode: Option<u32>,
    ) -> Result<(), VfsError> {
        let mut attrs = self.attrs.lock();
        let entry = attrs.entry(ino).or_insert((0, 0, None));
        if let Some((uid, gid)) = owner {
            entry.0 = uid;
            entry.1 = gid;
        }
        if let Some(mode) = mode {
            entry.2 = Some(mode & 0o7777);
        }
        Ok(())
    }

    fn new_node(id: u64, name: String, parent: Option<Weak<CgroupNode>>) -> Arc<Self> {
        Arc::new(Self {
            id,
            name,
            depth: parent
                .as_ref()
                .and_then(Weak::upgrade)
                .map_or(0, |p| p.depth + 1),
            service: AtomicU64::new(0),
            direct: AtomicU64::new(0),
            floor: AtomicU64::new(0),
            wait_us: AtomicU64::new(0),
            parent,
            children: SpinLock::new(BTreeMap::new()),
            subtree_control: SpinLock::new(0),
            attrs: SpinLock::new(BTreeMap::new()),
            procs: SpinLock::new(BTreeSet::new()),
            cpu_weight: AtomicU32::new(DEFAULT_CPU_WEIGHT),
            cpu_quota_us: SpinLock::new(None),
            bandwidth_enabled: AtomicBool::new(false),
            cpu_period_us: AtomicU64::new(DEFAULT_CPU_PERIOD_US),
            cpu_usage_us: AtomicU64::new(0),
            cpu_user_us: AtomicU64::new(0),
            cpu_system_us: AtomicU64::new(0),
            window_start_us: AtomicU64::new(0),
            window_usage_us: AtomicU64::new(0),
            nr_periods: AtomicU64::new(0),
            nr_throttled: AtomicU64::new(0),
            throttled_usec: AtomicU64::new(0),
            throttle_start: AtomicU64::new(0),
            memory_max: SpinLock::new(None),
            memory_current: AtomicU64::new(0),
            memory_peak: AtomicU64::new(0),
            oom_events: AtomicU64::new(0),
            max_events: AtomicU64::new(0),
            pids_max: SpinLock::new(None),
            pids_current: AtomicU64::new(0),
            pids_max_events: AtomicU64::new(0),
            bpf: crate::bpf::cgroup::CgroupBpf::default(),
        })
    }

    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    pub fn parent(&self) -> Option<Arc<CgroupNode>> {
        self.parent.as_ref().and_then(Weak::upgrade)
    }

    /// Unified cgroups v2 path relative to the cgroup root (`"/"` or `"/a/b"`).
    pub fn path(&self) -> String {
        if self.is_root() {
            return String::from("/");
        }
        let mut parts = Vec::new();
        parts.push(self.name.clone());
        let mut cur = self.parent();
        while let Some(node) = cur {
            if node.is_root() {
                break;
            }
            parts.push(node.name.clone());
            cur = node.parent();
        }
        parts.reverse();
        let mut out = String::new();
        for part in parts {
            out.push('/');
            out.push_str(&part);
        }
        out
    }

    /// Controllers available at this cgroup (`CTRL_ALL` on root, parent's
    /// `subtree_control` on non-root nodes).
    pub fn available_controllers(&self) -> u32 {
        match self.parent() {
            None => CTRL_ALL,
            Some(parent) => parent.subtree_control(),
        }
    }

    pub fn subtree_control(&self) -> u32 {
        *self.subtree_control.lock()
    }

    /// Parse and apply `+cpu -memory +pids` mutations to `cgroup.subtree_control`.
    pub fn set_subtree_control(&self, spec: &str) -> Result<(), VfsError> {
        let available = self.available_controllers();
        let mut enable = 0u32;
        let mut disable = 0u32;
        let mut saw_token = false;

        for token in spec.split_ascii_whitespace() {
            saw_token = true;
            let (op, name) = if let Some(rest) = token.strip_prefix('+') {
                ('+', rest)
            } else if let Some(rest) = token.strip_prefix('-') {
                ('-', rest)
            } else {
                return Err(VfsError::InvalidArgument);
            };
            let bit = match name {
                "cpu" => CTRL_CPU,
                "memory" => CTRL_MEMORY,
                "pids" => CTRL_PIDS,
                _ => return Err(VfsError::NotFound),
            };
            if op == '+' {
                if (available & bit) == 0 {
                    return Err(VfsError::NotFound);
                }
                enable |= bit;
                disable &= !bit;
            } else {
                disable |= bit;
                enable &= !bit;
            }
        }

        if !saw_token {
            return Ok(());
        }

        // Disabling a controller currently enabled in a child's subtree_control is EBUSY.
        if disable != 0 {
            let children: Vec<Arc<CgroupNode>> = self.children.lock().values().cloned().collect();
            for child in children {
                if (child.subtree_control() & disable) != 0 {
                    return Err(VfsError::Busy);
                }
            }
        }

        let mut sc = self.subtree_control.lock();
        *sc = (*sc | enable) & !disable;
        Ok(())
    }

    /// Return `true` if this cgroup or any descendant has live attached processes.
    pub fn is_populated(&self) -> bool {
        if !self.procs.lock().is_empty() {
            return true;
        }
        let children: Vec<Arc<CgroupNode>> = self.children.lock().values().cloned().collect();
        children.iter().any(|child| child.is_populated())
    }

    pub fn child(&self, name: &str) -> Option<Arc<CgroupNode>> {
        self.children.lock().get(name).cloned()
    }

    pub fn cpu_weight(&self) -> u32 {
        self.cpu_weight.load(Ordering::Acquire)
    }

    pub fn set_cpu_weight(&self, weight: u32) -> Result<(), VfsError> {
        if !(MIN_CPU_WEIGHT..=MAX_CPU_WEIGHT).contains(&weight) {
            return Err(VfsError::InvalidArgument);
        }
        self.cpu_weight.store(weight, Ordering::Release);
        Ok(())
    }

    pub fn cpu_max(&self) -> (Option<u64>, u64) {
        let quota = self.cpu_quota_us.lock();
        let period = self.cpu_period_us.load(Ordering::Acquire);
        (*quota, period)
    }

    pub fn set_cpu_max(&self, quota: Option<u64>, period: u64) -> Result<(), VfsError> {
        if !(MIN_CPU_PERIOD_US..=MAX_CPU_PERIOD_US).contains(&period) {
            return Err(VfsError::InvalidArgument);
        }
        if let Some(q) = quota
            && !(MIN_CPU_PERIOD_US..(1 << 44)).contains(&q)
        {
            return Err(VfsError::InvalidArgument);
        }
        let mut current = self.cpu_quota_us.lock();
        self.finish_throttle(crate::time::uptime_micros());
        *current = quota;
        self.cpu_period_us.store(period, Ordering::Release);
        self.window_start_us.store(0, Ordering::Relaxed);
        self.window_usage_us.store(0, Ordering::Relaxed);

        self.bandwidth_enabled
            .store(quota.is_some(), Ordering::Release);
        Ok(())
    }

    pub fn memory_max(&self) -> Option<u64> {
        *self.memory_max.lock()
    }

    pub fn set_memory_max(&self, limit: Option<u64>) {
        *self.memory_max.lock() = limit;
    }

    pub fn memory_current(&self) -> u64 {
        self.memory_current.load(Ordering::Acquire)
    }

    pub fn memory_peak(&self) -> u64 {
        self.memory_peak.load(Ordering::Acquire)
    }

    pub fn pids_max(&self) -> Option<u64> {
        *self.pids_max.lock()
    }

    pub fn set_pids_max(&self, limit: Option<u64>) {
        *self.pids_max.lock() = limit;
    }

    pub fn pids_current(&self) -> u64 {
        self.pids_current.load(Ordering::Acquire)
    }

    pub fn nr_throttled(&self) -> u64 {
        self.nr_throttled.load(Ordering::Acquire)
    }

    // All reads and changes of the current interval hold cpu_quota_us.
    fn ongoing_throttle(&self, now: u64) -> u64 {
        let start = self.throttle_start.load(Ordering::Relaxed);
        if start == 0 {
            return 0;
        }
        let end = self
            .window_start_us
            .load(Ordering::Relaxed)
            .saturating_add(self.cpu_period_us.load(Ordering::Relaxed));
        now.min(end).saturating_sub(start)
    }
    fn finish_throttle(&self, now: u64) {
        self.throttled_usec
            .fetch_add(self.ongoing_throttle(now), Ordering::Relaxed);
        self.throttle_start.store(0, Ordering::Relaxed);
    }
    pub fn throttled_usec(&self) -> u64 {
        let _guard = self.cpu_quota_us.lock();
        self.throttled_usec.load(Ordering::Acquire)
            + self.ongoing_throttle(crate::time::uptime_micros())
    }

    pub fn cpu_usage_us(&self) -> u64 {
        self.cpu_usage_us.load(Ordering::Acquire)
    }

    fn collect_subtree_tgids(&self, out: &mut Vec<u64>) {
        for &tgid in self.procs.lock().iter() {
            if !out.contains(&tgid) {
                out.push(tgid);
            }
        }
        let children: Vec<Arc<CgroupNode>> = self.children.lock().values().cloned().collect();
        for child in children {
            child.collect_subtree_tgids(out);
        }
    }

    fn count_descendants(&self) -> usize {
        let children: Vec<Arc<CgroupNode>> = self.children.lock().values().cloned().collect();
        let mut count = children.len();
        for child in children {
            count += child.count_descendants();
        }
        count
    }

    /// Record `tgid` in this cgroup's `cgroup.procs` table (used at task creation).
    pub fn register_tgid(&self, tgid: u64) {
        self.procs.lock().insert(tgid);
    }

    /// Remove `tgid` from this cgroup's `cgroup.procs` table (used at task exit).
    pub fn unregister_tgid(&self, tgid: u64) {
        let was_populated = self.is_populated();
        self.procs.lock().remove(&tgid);
        if was_populated && !self.is_populated() {
            notify_events_chain(self);
        }
    }

    /// Migrate thread group `tgid` (or current task if `tgid == 0`) into `target`.
    pub fn attach_tgid(target: &Arc<CgroupNode>, tgid: u64) -> Result<(), VfsError> {
        let resolved_tgid = if tgid == 0 {
            sched::current().ok_or(VfsError::NotFound)?.stats().tgid
        } else {
            tgid
        };

        let mut threads = sched::tasks_in_group(resolved_tgid);
        if threads.is_empty()
            && let Some(task) = sched::find_tgid(resolved_tgid)
        {
            threads.push(task);
        }
        if threads.is_empty() {
            return Err(VfsError::NotFound);
        }

        let old_cg = threads[0].cgroup();
        let mut old_emptied = false;
        if !Arc::ptr_eq(&old_cg, target) {
            let old_was = old_cg.is_populated();
            let count = threads.len() as u64;
            old_cg.procs.lock().remove(&resolved_tgid);
            for node in ancestors(&old_cg) {
                saturating_sub_atomic(&node.pids_current, count);
            }
            target.procs.lock().insert(resolved_tgid);
            for node in ancestors(target) {
                node.pids_current.fetch_add(count, Ordering::AcqRel);
            }
            for thread in &threads {
                thread.set_cgroup(target.clone());
            }
            old_emptied = old_was && !old_cg.is_populated();
        } else {
            target.procs.lock().insert(resolved_tgid);
        }
        if old_emptied {
            notify_events_chain(&old_cg);
        }
        Ok(())
    }
}

/// Return the unified root cgroup singleton (`/`).
pub fn root_cgroup() -> Arc<CgroupNode> {
    let mut guard = ROOT_CGROUP.lock();
    if let Some(root) = guard.as_ref() {
        return root.clone();
    }
    let root = CgroupNode::new_node(1, String::from("/"), None);
    *guard = Some(root.clone());
    root
}

/// Return the current task's cgroup, falling back to `root_cgroup()`.
pub fn current_cgroup() -> Arc<CgroupNode> {
    sched::current()
        .map(|task| task.cgroup())
        .unwrap_or_else(root_cgroup)
}

/// Format Linux `/proc/<pid>/cgroup` line for `cg`.
pub fn format_proc_cgroup(cg: &Arc<CgroupNode>) -> String {
    format!("0::{}\n", cg.path())
}

/// Construct a new `CgroupFs` handle backed by the unified root cgroup.
pub fn new_fs() -> Arc<CgroupFs> {
    Arc::new(CgroupFs {
        root: root_cgroup(),
    })
}

fn notify_events_chain(start: &CgroupNode) {
    let mut cur = Some(start.path());
    while let Some(path) = cur {
        let events_path = if path == "/" {
            String::from("/sys/fs/cgroup/cgroup.events")
        } else {
            format!("/sys/fs/cgroup{path}/cgroup.events")
        };
        crate::ipc::inotify::notify(&events_path, crate::ipc::inotify::IN_MODIFY);
        if path == "/" {
            break;
        }
        cur = path.rsplit_once('/').map(|(parent, _)| {
            if parent.is_empty() {
                String::from("/")
            } else {
                String::from(parent)
            }
        });
    }
}

fn ancestors(cg: &Arc<CgroupNode>) -> Vec<Arc<CgroupNode>> {
    let mut chain = Vec::new();
    let mut cur = Some(cg.clone());
    while let Some(node) = cur {
        let next = node.parent();
        chain.push(node);
        cur = next;
    }
    chain
}

fn saturating_sub_atomic(atom: &AtomicU64, amount: u64) {
    let _ = atom.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
        Some(cur.saturating_sub(amount))
    });
}

fn format_controllers(mask: u32) -> String {
    let mut names = Vec::new();
    if (mask & CTRL_CPU) != 0 {
        names.push("cpu");
    }
    if (mask & CTRL_MEMORY) != 0 {
        names.push("memory");
    }
    if (mask & CTRL_PIDS) != 0 {
        names.push("pids");
    }
    if names.is_empty() {
        String::from("\n")
    } else {
        let mut out = String::new();
        for (idx, name) in names.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            out.push_str(name);
        }
        out.push('\n');
        out
    }
}

fn parse_limit_u64(text: &str) -> Result<Option<u64>, VfsError> {
    let trimmed = text.trim();
    if trimmed == "max" {
        return Ok(None);
    }
    if trimmed.is_empty() {
        return Err(VfsError::InvalidArgument);
    }
    let (digits, mult) = if let Some(s) = trimmed.strip_suffix(['K', 'k']) {
        (s, 1024u64)
    } else if let Some(s) = trimmed.strip_suffix(['M', 'm']) {
        (s, 1024u64 * 1024)
    } else if let Some(s) = trimmed.strip_suffix(['G', 'g']) {
        (s, 1024u64 * 1024 * 1024)
    } else {
        (trimmed, 1u64)
    };
    let raw = digits
        .parse::<u64>()
        .map_err(|_| VfsError::InvalidArgument)?;
    let val = raw.checked_mul(mult).ok_or(VfsError::InvalidArgument)?;
    Ok(Some(val))
}

fn parse_cpu_max(text: &str, default_period: u64) -> Result<(Option<u64>, u64), VfsError> {
    let mut parts = text.split_ascii_whitespace();
    let quota_str = parts.next().ok_or(VfsError::InvalidArgument)?;
    let period_str = parts.next();
    if parts.next().is_some() {
        return Err(VfsError::InvalidArgument);
    }
    let quota = if quota_str == "max" {
        None
    } else {
        let q = quota_str
            .parse::<u64>()
            .map_err(|_| VfsError::InvalidArgument)?;
        if q == 0 {
            return Err(VfsError::InvalidArgument);
        }
        Some(q)
    };
    let period = match period_str {
        Some(p) => p.parse::<u64>().map_err(|_| VfsError::InvalidArgument)?,
        None => default_period,
    };
    if !(MIN_CPU_PERIOD_US..=MAX_CPU_PERIOD_US).contains(&period) {
        return Err(VfsError::InvalidArgument);
    }
    Ok((quota, period))
}

// ------------------------------------------------------------------ Kernel enforcement hooks

/// Check `pids.max` across the ancestor chain of `cg` and atomically charge 1 PID.
/// Returns `Err(VfsError::WouldBlock)` (`-EAGAIN`) when any ancestor limit is hit.
pub fn check_and_charge_pid(cg: &Arc<CgroupNode>) -> Result<(), VfsError> {
    let chain = ancestors(cg);
    let mut charged: usize = 0;

    for node in &chain {
        let limit = *node.pids_max.lock();
        let res = node
            .pids_current
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if let Some(max) = limit
                    && cur >= max
                {
                    return None;
                }
                cur.checked_add(1)
            });
        if res.is_err() {
            node.pids_max_events.fetch_add(1, Ordering::Relaxed);
            for prev in &chain[..charged] {
                saturating_sub_atomic(&prev.pids_current, 1);
            }
            return Err(VfsError::WouldBlock);
        }
        charged += 1;
    }
    Ok(())
}

/// Release 1 PID charge from `cg` and all its ancestors.
pub fn uncharge_pid(cg: &Arc<CgroupNode>) {
    for node in ancestors(cg) {
        saturating_sub_atomic(&node.pids_current, 1);
    }
}

/// Check `memory.max` across the ancestor chain of `cg` and charge `bytes`.
/// Returns `Err(VfsError::NoMemory)` (`-ENOMEM`) and increments `max_events` when exceeded.
pub fn charge_memory(cg: &Arc<CgroupNode>, bytes: u64) -> Result<(), VfsError> {
    if bytes == 0 {
        return Ok(());
    }
    let chain = ancestors(cg);
    let mut charged: usize = 0;

    for node in &chain {
        let limit = *node.memory_max.lock();
        let res = node
            .memory_current
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let next = cur.checked_add(bytes)?;
                if let Some(max) = limit
                    && next > max
                {
                    return None;
                }
                Some(next)
            });
        match res {
            Ok(prev) => {
                let new_cur = prev + bytes;
                node.memory_peak.fetch_max(new_cur, Ordering::Relaxed);
                charged += 1;
            }
            Err(_) => {
                node.max_events.fetch_add(1, Ordering::Relaxed);
                node.oom_events.fetch_add(1, Ordering::Relaxed);
                for prev in &chain[..charged] {
                    saturating_sub_atomic(&prev.memory_current, bytes);
                }
                return Err(VfsError::NoMemory);
            }
        }
    }
    Ok(())
}

/// Release `bytes` of memory charge from `cg` and all its ancestors.
pub fn uncharge_memory(cg: &Arc<CgroupNode>, bytes: u64) {
    if bytes == 0 {
        return;
    }
    for node in ancestors(cg) {
        saturating_sub_atomic(&node.memory_current, bytes);
    }
}

/// Allocation-free scheduler path. Unlimited groups need only atomic charges.
pub fn account_cpu_usage(cg: &Arc<CgroupNode>, delta_us: u64, now_us: u64, is_user: bool) {
    charge_cpu(cg, delta_us, now_us, is_user, false, false)
}

/// Virtual service is shared across CPUs. Each parent arbitrates between
/// child subtrees and its direct tasks. The floor prevents sleepers and
/// newly created groups from banking service while they are absent.
impl CgroupNode {
    fn charge_service(&self, direct: bool, delta: u64) {
        let (clock, weight) = if direct {
            (&self.direct, DEFAULT_CPU_WEIGHT)
        } else {
            (&self.service, self.cpu_weight())
        };
        clock.fetch_add(
            delta.saturating_mul(102400) / u64::from(weight),
            Ordering::Relaxed,
        );
    }

    pub(crate) fn selected(self: &Arc<Self>) {
        let mut node = self.clone();
        let mut clock = &self.direct;
        let mut floor = &self.floor;
        clock.fetch_max(floor.load(Ordering::Relaxed), Ordering::Relaxed);
        floor.fetch_max(clock.load(Ordering::Relaxed), Ordering::Relaxed);
        while let Some(parent) = node.parent() {
            clock = &node.service;
            floor = &parent.floor;
            clock.fetch_max(floor.load(Ordering::Relaxed), Ordering::Relaxed);
            floor.fetch_max(clock.load(Ordering::Relaxed), Ordering::Relaxed);
            node = parent;
        }
    }

    pub(crate) fn precedes(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        if self.id == other.id {
            return false;
        }
        let (mut a, mut b) = (self.clone(), other.clone());
        let (mut x, mut y) = (
            a.direct.load(Ordering::Relaxed),
            b.direct.load(Ordering::Relaxed),
        );
        while a.id != b.id {
            let (da, db) = (a.depth, b.depth);
            if da >= db {
                x = a.service.load(Ordering::Relaxed);
                let Some(p) = a.parent() else { return false };
                a = p;
            }
            if db >= da {
                y = b.service.load(Ordering::Relaxed);
                let Some(p) = b.parent() else { return true };
                b = p;
            }
        }
        let floor = a.floor.load(Ordering::Relaxed);
        x.max(floor) < y.max(floor)
    }

    pub(crate) fn add_wait(self: &Arc<Self>, delay: u64) {
        let mut cur = Some(self.clone());
        while let Some(node) = cur {
            node.wait_us.fetch_add(delay, Ordering::Relaxed);
            cur = node.parent();
        }
    }
}

pub(crate) fn charge_cpu(
    cg: &Arc<CgroupNode>,
    delta_us: u64,
    now_us: u64,
    is_user: bool,
    groups: bool,
    rt: bool,
) {
    if groups && !rt {
        cg.charge_service(true, delta_us);
    }
    if delta_us == 0 {
        return;
    }
    let mut cur = Some(cg.clone());
    while let Some(node) = cur {
        node.cpu_usage_us.fetch_add(delta_us, Ordering::Relaxed);
        if is_user {
            node.cpu_user_us.fetch_add(delta_us, Ordering::Relaxed);
        } else {
            node.cpu_system_us.fetch_add(delta_us, Ordering::Relaxed);
        }
        if groups && !rt && !node.is_root() {
            node.charge_service(false, delta_us);
        }
        if !rt && node.bandwidth_enabled.load(Ordering::Acquire) {
            account_bandwidth(&node, delta_us, now_us);
        }
        cur = node.parent();
    }
}

/// Charge `delta_us` of CPU execution time at timestamp `now_us` across `cg`
/// and all ancestors, updating quota window accounting and throttle counters.
pub fn account_cpu_time(cg: &Arc<CgroupNode>, delta_us: u64, now_us: u64) {
    account_cpu_usage(cg, delta_us, now_us, true);
}

fn account_bandwidth(node: &CgroupNode, delta_us: u64, now_us: u64) {
    // Serialize rollover with cpu.max and with other CPUs charging the
    // same parent. Never call back into the scheduler under this lock.
    let guard = node.cpu_quota_us.lock();
    let Some(quota) = *guard else {
        return;
    };
    let period = node.cpu_period_us.load(Ordering::Acquire);
    let start = node.window_start_us.load(Ordering::Acquire);
    let elapsed = now_us.saturating_sub(start) / period;
    let used = if start == 0 || elapsed != 0 {
        // As in do_sched_cfs_period_timer, stop after an idle period.
        // Account timer overruns during a long uninterrupted charge.
        let next = if start == 0 {
            now_us.max(1)
        } else {
            let active = elapsed.min(2 + delta_us / period);
            node.nr_periods.fetch_add(active, Ordering::Relaxed);
            if active < elapsed {
                now_us
            } else {
                start + elapsed * period
            }
        };
        node.finish_throttle(now_us);
        node.window_start_us.store(next, Ordering::Release);
        node.window_usage_us.store(delta_us, Ordering::Release);

        delta_us
    } else {
        node.window_usage_us
            .fetch_add(delta_us, Ordering::AcqRel)
            .saturating_add(delta_us)
    };

    if used >= quota && node.throttle_start.load(Ordering::Relaxed) == 0 {
        node.throttle_start.store(now_us.max(1), Ordering::Relaxed);
        node.nr_throttled.fetch_add(1, Ordering::Relaxed);
    }
}

/// Return `true` if `cg` or any ancestor has exhausted its `cpu.max` quota for
/// the current period containing `now_us`.
pub fn is_cpu_throttled(cg: &Arc<CgroupNode>, now_us: u64) -> bool {
    let mut cur = Some(cg.clone());
    while let Some(node) = cur {
        cur = node.parent();
        if !node.bandwidth_enabled.load(Ordering::Acquire) {
            continue;
        }
        if let Some(quota) = *node.cpu_quota_us.lock() {
            let period = node.cpu_period_us.load(Ordering::Acquire).max(1);
            let start = node.window_start_us.load(Ordering::Acquire);
            if start != 0
                && now_us.saturating_sub(start) < period
                && node.window_usage_us.load(Ordering::Acquire) >= quota
            {
                return true;
            }
        }
    }
    false
}

/// Compute the hierarchical effective cgroup `cpu.weight` in `1..=10000`
/// using integer arithmetic only (no floating point).
pub fn effective_cpu_weight(cg: &Arc<CgroupNode>) -> u32 {
    let mut chain = ancestors(cg);
    chain.reverse(); // root -> leaf
    let mut eff: u64 = u64::from(DEFAULT_CPU_WEIGHT);
    for node in chain {
        if node.is_root() {
            eff = u64::from(node.cpu_weight());
        } else {
            let w = u64::from(node.cpu_weight());
            eff = (eff.saturating_mul(w) / u64::from(DEFAULT_CPU_WEIGHT))
                .clamp(u64::from(MIN_CPU_WEIGHT), u64::from(MAX_CPU_WEIGHT));
        }
    }
    eff as u32
}

/// Scale an EEVDF scheduler weight (`nice_to_weight`) by `cg`'s effective CPU weight.
pub fn scale_sched_weight(base_weight: u32, cg: &Arc<CgroupNode>) -> u32 {
    let cw = u64::from(effective_cpu_weight(cg));
    let scaled = (u64::from(base_weight).saturating_mul(cw)) / u64::from(DEFAULT_CPU_WEIGHT);
    scaled.clamp(1, u64::from(u32::MAX)) as u32
}

// ------------------------------------------------------------------ Virtual filesystem inodes

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlFile {
    Controllers,
    SubtreeControl,
    Procs,
    Events,
    CpuWeight,
    CpuMax,
    CpuStat,
    MemoryMax,
    MemoryCurrent,
    MemoryPeak,
    MemoryEvents,
    PidsMax,
    PidsCurrent,
    PidsEvents,
    Threads,
    Type,
    Kill,
    Freeze,
    Stat,
    MemoryOomGroup,
}

impl ControlFile {
    const ALL: &'static [(&'static str, ControlFile, u32)] = &[
        ("cgroup.controllers", ControlFile::Controllers, 0),
        ("cgroup.subtree_control", ControlFile::SubtreeControl, 0),
        ("cgroup.procs", ControlFile::Procs, 0),
        ("cgroup.events", ControlFile::Events, 0),
        ("cgroup.threads", ControlFile::Threads, 0),
        ("cgroup.type", ControlFile::Type, 0),
        ("cgroup.kill", ControlFile::Kill, 0),
        ("cgroup.freeze", ControlFile::Freeze, 0),
        ("cgroup.stat", ControlFile::Stat, 0),
        ("cpu.weight", ControlFile::CpuWeight, CTRL_CPU),
        ("cpu.max", ControlFile::CpuMax, CTRL_CPU),
        // Linux keeps cpu.stat in cgroup_base_files with CFTYPE_NOT_ON_ROOT so
        // usage accounting is readable even when +cpu is not delegated.
        ("cpu.stat", ControlFile::CpuStat, 0),
        ("memory.max", ControlFile::MemoryMax, CTRL_MEMORY),
        ("memory.current", ControlFile::MemoryCurrent, CTRL_MEMORY),
        ("memory.peak", ControlFile::MemoryPeak, CTRL_MEMORY),
        ("memory.events", ControlFile::MemoryEvents, CTRL_MEMORY),
        ("memory.oom.group", ControlFile::MemoryOomGroup, CTRL_MEMORY),
        ("pids.max", ControlFile::PidsMax, CTRL_PIDS),
        ("pids.current", ControlFile::PidsCurrent, CTRL_PIDS),
        ("pids.events", ControlFile::PidsEvents, CTRL_PIDS),
    ];

    fn from_name(name: &str, available_ctrl: u32) -> Option<Self> {
        for &(entry_name, kind, req) in Self::ALL {
            if entry_name == name && (req == 0 || (available_ctrl & req) != 0) {
                return Some(kind);
            }
        }
        None
    }

    fn is_reserved_name(name: &str) -> bool {
        Self::ALL
            .iter()
            .any(|&(entry_name, _, _)| entry_name == name)
    }

    fn writable(self) -> bool {
        matches!(
            self,
            ControlFile::SubtreeControl
                | ControlFile::Procs
                | ControlFile::CpuWeight
                | ControlFile::CpuMax
                | ControlFile::MemoryMax
                | ControlFile::PidsMax
                | ControlFile::Threads
                | ControlFile::Type
                | ControlFile::Kill
                | ControlFile::Freeze
                | ControlFile::MemoryOomGroup
        )
    }

    fn ino_offset(self) -> u64 {
        match self {
            ControlFile::Controllers => 1,
            ControlFile::SubtreeControl => 2,
            ControlFile::Procs => 3,
            ControlFile::Events => 4,
            ControlFile::CpuWeight => 5,
            ControlFile::CpuMax => 6,
            ControlFile::CpuStat => 7,
            ControlFile::MemoryMax => 8,
            ControlFile::MemoryCurrent => 9,
            ControlFile::MemoryPeak => 10,
            ControlFile::MemoryEvents => 11,
            ControlFile::PidsMax => 12,
            ControlFile::PidsCurrent => 13,
            ControlFile::PidsEvents => 14,
            ControlFile::Threads => 15,
            ControlFile::Type => 16,
            ControlFile::Kill => 17,
            ControlFile::Freeze => 18,
            ControlFile::Stat => 19,
            ControlFile::MemoryOomGroup => 20,
        }
    }
}

fn cgroup_dir_ino(cg_id: u64) -> u64 {
    // kernfs_node.id is shared by stat, export handles and BPF helpers.
    cg_id
}

fn control_ino(cg_id: u64, file: ControlFile) -> u64 {
    (1 << 63) | (cg_id << 5) | file.ino_offset()
}

struct CgroupFileInode {
    node: Arc<CgroupNode>,
    file: ControlFile,
}

impl CgroupFileInode {
    fn ino(&self) -> u64 {
        control_ino(self.node.id, self.file)
    }

    fn render(&self) -> String {
        match self.file {
            ControlFile::Controllers => format_controllers(self.node.available_controllers()),
            ControlFile::SubtreeControl => format_controllers(self.node.subtree_control()),
            ControlFile::Procs => {
                let mut out = String::new();
                for &tgid in self.node.procs.lock().iter() {
                    out.push_str(&format!("{}\n", tgid));
                }
                out
            }
            ControlFile::Events => {
                let pop = usize::from(self.node.is_populated());
                format!("populated {}\nfrozen 0\n", pop)
            }
            ControlFile::CpuWeight => format!("{}\n", self.node.cpu_weight()),
            ControlFile::CpuMax => {
                let (quota, period) = self.node.cpu_max();
                match quota {
                    Some(q) => format!("{} {}\n", q, period),
                    None => format!("max {}\n", period),
                }
            }
            ControlFile::CpuStat => {
                let usage = self.node.cpu_usage_us();
                let user = self.node.cpu_user_us.load(Ordering::Acquire);
                let system = self.node.cpu_system_us.load(Ordering::Acquire);
                let mut out = format!(
                    "usage_usec {}\nuser_usec {}\nsystem_usec {}\n",
                    usage, user, system
                );
                if (self.node.available_controllers() & CTRL_CPU) != 0 {
                    let nr = self.node.nr_throttled();
                    let throttled = self.node.throttled_usec();
                    out.push_str(&format!(
                        "nr_periods {}\nnr_throttled {}\nthrottled_usec {}\n",
                        self.node.nr_periods.load(Ordering::Acquire),
                        nr,
                        throttled
                    ));
                }
                if sched::groups_enabled() {
                    out.push_str(&format!(
                        "wait_usec {}\n",
                        self.node.wait_us.load(Ordering::Relaxed)
                    ));
                }
                out
            }
            ControlFile::MemoryMax => match self.node.memory_max() {
                Some(m) => format!("{}\n", m),
                None => String::from("max\n"),
            },
            ControlFile::MemoryCurrent => format!("{}\n", self.node.memory_current()),
            ControlFile::MemoryPeak => format!("{}\n", self.node.memory_peak()),
            ControlFile::MemoryEvents => {
                let max_ev = self.node.max_events.load(Ordering::Acquire);
                let oom_ev = self.node.oom_events.load(Ordering::Acquire);
                format!(
                    "low 0\nhigh 0\nmax {}\noom {}\noom_kill 0\n",
                    max_ev, oom_ev
                )
            }
            ControlFile::PidsMax => match self.node.pids_max() {
                Some(p) => format!("{}\n", p),
                None => String::from("max\n"),
            },
            ControlFile::PidsCurrent => format!("{}\n", self.node.pids_current()),
            ControlFile::PidsEvents => {
                let max_ev = self.node.pids_max_events.load(Ordering::Acquire);
                format!("max {}\n", max_ev)
            }
            ControlFile::Threads => {
                let mut out = String::new();
                for &tgid in self.node.procs.lock().iter() {
                    out.push_str(&format!("{}\n", tgid));
                }
                out
            }
            ControlFile::Type => String::from("domain\n"),
            ControlFile::Kill => String::new(),
            ControlFile::Freeze => String::from("0\n"),
            ControlFile::Stat => format!(
                "nr_descendants {}\nnr_dying_descendants 0\n",
                self.node.count_descendants()
            ),
            ControlFile::MemoryOomGroup => String::from("0\n"),
        }
    }
}

impl Inode for CgroupFileInode {
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.node.change_attrs(self.ino(), None, Some(mode))
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.node.change_attrs(self.ino(), Some((uid, gid)), None)
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let mode = if self.file.writable() { 0o644 } else { 0o444 };
        let len = self.render().len() as u64;
        let mut stat = Stat::simple(self.ino(), InodeKind::Regular, mode, len);
        self.node.apply_attrs(&mut stat);
        Ok(stat)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        let text = self.render();
        Ok(tree::read_slice(text.as_bytes(), offset, buf))
    }

    fn write_at(&self, _offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if !self.file.writable() {
            return Err(VfsError::PermissionDenied);
        }
        if buf.len() > 4096 {
            return Err(VfsError::InvalidArgument);
        }
        let text = core::str::from_utf8(buf).map_err(|_| VfsError::InvalidArgument)?;
        match self.file {
            ControlFile::SubtreeControl => self.node.set_subtree_control(text)?,
            ControlFile::Procs => {
                let tgid = text
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| VfsError::InvalidArgument)?;
                CgroupNode::attach_tgid(&self.node, tgid)?;
            }
            ControlFile::CpuWeight => {
                let weight = text
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| VfsError::InvalidArgument)?;
                self.node.set_cpu_weight(weight)?;
            }
            ControlFile::CpuMax => {
                let cur_period = self.node.cpu_period_us.load(Ordering::Acquire);
                let (quota, period) = parse_cpu_max(text, cur_period)?;
                self.node.set_cpu_max(quota, period)?;
            }
            ControlFile::MemoryMax => {
                let limit = parse_limit_u64(text)?;
                self.node.set_memory_max(limit);
            }
            ControlFile::PidsMax => {
                let limit = parse_limit_u64(text)?;
                self.node.set_pids_max(limit);
            }
            ControlFile::Kill => {
                if text.trim() == "1" {
                    let mut tgids = Vec::new();
                    self.node.collect_subtree_tgids(&mut tgids);
                    let sender = crate::signal::current_pid();
                    for tgid in tgids {
                        let _ = crate::signal::send_to_process(
                            tgid,
                            crate::signal::Signal::user(crate::signal::SIGKILL, sender),
                        );
                    }
                }
            }
            ControlFile::Threads
            | ControlFile::Type
            | ControlFile::Freeze
            | ControlFile::MemoryOomGroup => {}
            _ => return Err(VfsError::PermissionDenied),
        }
        Ok(buf.len())
    }

    fn truncate(&self, _size: u64) -> Result<(), VfsError> {
        if self.file.writable() {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }
}

pub struct CgroupDirInode {
    node: Arc<CgroupNode>,
}

impl CgroupDirInode {
    pub fn new(node: Arc<CgroupNode>) -> Arc<Self> {
        Arc::new(Self { node })
    }

    pub fn node(&self) -> Arc<CgroupNode> {
        self.node.clone()
    }
}

fn valid_cgroup_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains('/')
        && !name.as_bytes().contains(&0)
        && !ControlFile::is_reserved_name(name)
}

impl Inode for CgroupDirInode {
    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        self.node
            .change_attrs(cgroup_dir_ino(self.node.id), None, Some(mode))
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.node
            .change_attrs(cgroup_dir_ino(self.node.id), Some((uid, gid)), None)
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let count = self.node.children.lock().len() as u32;
        let mut stat = Stat::simple(cgroup_dir_ino(self.node.id), InodeKind::Directory, 0o755, 0);
        stat.nlink = 2 + count;
        self.node.apply_attrs(&mut stat);
        Ok(stat)
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if let Some(child) = self.node.children.lock().get(name).cloned() {
            return Ok(CgroupDirInode::new(child));
        }
        let avail = self.node.available_controllers();
        if let Some(file) = ControlFile::from_name(name, avail)
            && !(file == ControlFile::CpuStat && self.node.is_root())
        {
            return Ok(Arc::new(CgroupFileInode {
                node: self.node.clone(),
                file,
            }));
        }
        Err(VfsError::NotFound)
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        let dir_ino = cgroup_dir_ino(self.node.id);
        let parent_ino = self.node.parent().map_or(dir_ino, |p| cgroup_dir_ino(p.id));
        let mut entries = Vec::new();
        entries.push(DirEntry {
            ino: dir_ino,
            name: String::from("."),
            kind: InodeKind::Directory,
        });
        entries.push(DirEntry {
            ino: parent_ino,
            name: String::from(".."),
            kind: InodeKind::Directory,
        });

        let avail = self.node.available_controllers();
        let is_root = self.node.is_root();
        for &(name, file, req) in ControlFile::ALL {
            if file == ControlFile::CpuStat && is_root {
                continue;
            }
            if req == 0 || (avail & req) != 0 {
                entries.push(DirEntry {
                    ino: control_ino(self.node.id, file),
                    name: String::from(name),
                    kind: InodeKind::Regular,
                });
            }
        }

        let children: Vec<(String, u64)> = self
            .node
            .children
            .lock()
            .iter()
            .map(|(name, child)| (name.clone(), child.id))
            .collect();
        for (name, id) in children {
            entries.push(DirEntry {
                ino: cgroup_dir_ino(id),
                name,
                kind: InodeKind::Directory,
            });
        }
        Ok(entries)
    }

    fn mkdir(&self, name: &str, _mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        if !valid_cgroup_name(name) {
            return Err(VfsError::InvalidArgument);
        }
        let mut children = self.node.children.lock();
        if children.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let id = NEXT_CGROUP_ID.fetch_add(1, Ordering::Relaxed);
        let child = CgroupNode::new_node(id, String::from(name), Some(Arc::downgrade(&self.node)));
        children.insert(String::from(name), child.clone());
        Ok(CgroupDirInode::new(child))
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        if ControlFile::is_reserved_name(name) {
            return Err(VfsError::NotADirectory);
        }
        let child = {
            let children = self.node.children.lock();
            children.get(name).cloned().ok_or(VfsError::NotFound)?
        };
        if !child.children.lock().is_empty() {
            return Err(VfsError::NotEmpty);
        }
        if !child.procs.lock().is_empty() {
            return Err(VfsError::Busy);
        }
        let mut children = self.node.children.lock();
        // Re-check under parent lock before removing.
        if let Some(current_child) = children.get(name) {
            if !current_child.children.lock().is_empty() {
                return Err(VfsError::NotEmpty);
            }
            if !current_child.procs.lock().is_empty() {
                return Err(VfsError::Busy);
            }
            if let Some(removed) = children.remove(name) {
                removed.bpf.offline();
            }
            Ok(())
        } else {
            Err(VfsError::NotFound)
        }
    }
}

/// Linux cgroups v2 unified filesystem (`mount -t cgroup2 none /sys/fs/cgroup`).
pub struct CgroupFs {
    root: Arc<CgroupNode>,
}

impl Default for CgroupFs {
    fn default() -> Self {
        Self {
            root: root_cgroup(),
        }
    }
}

impl CgroupFs {
    pub fn new() -> Self {
        Self::default()
    }
}

/// cgroup2 root flags (Linux `cgrp_dfl_root.flags` subset).
pub const CGRP_ROOT_NS_DELEGATE: u32 = 1 << 0;
pub const CGRP_ROOT_FAVOR_DYNMODS: u32 = 1 << 1;
pub const CGRP_ROOT_MEMORY_RECURSIVE_PROT: u32 = 1 << 2;
pub const CGRP_ROOT_MEMORY_HUGETLB_ACCOUNTING: u32 = 1 << 3;

static ROOT_FLAGS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Parse one cgroup2 mount parameter (Linux `cgroup2_parse_param`).
///
/// * `nsdelegate`, `favordynmods`: delegation/locking policy flags.
/// * `memory_recursiveprot`: recursive memory.min/low protection; this
///   kernel exposes no memory.min/low knobs, so no protection is ever set.
/// * `memory_hugetlb_accounting`: charge hugetlb pages to memcg; this kernel
///   has no hugetlb pool, so there is nothing that could be charged.
///
/// `memory_localevents`/`pids_localevents` change event-counter semantics
/// that are not implemented and are therefore rejected with EINVAL, as are
/// unknown keys.
pub fn parse_param(key: &str, value: Option<&str>) -> Result<u32, VfsError> {
    if value.is_some() {
        return Err(VfsError::InvalidArgument);
    }
    match key {
        "nsdelegate" => Ok(CGRP_ROOT_NS_DELEGATE),
        "favordynmods" => Ok(CGRP_ROOT_FAVOR_DYNMODS),
        "memory_recursiveprot" => Ok(CGRP_ROOT_MEMORY_RECURSIVE_PROT),
        "memory_hugetlb_accounting" => Ok(CGRP_ROOT_MEMORY_HUGETLB_ACCOUNTING),
        _ => Err(VfsError::InvalidArgument),
    }
}

/// Parse a comma-separated legacy mount(2) data string.
pub fn parse_options(data: &str) -> Result<u32, VfsError> {
    let mut flags = 0;
    for option in data.split(',').filter(|o| !o.is_empty()) {
        let (key, value) = match option.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (option, None),
        };
        flags |= parse_param(key, value)?;
    }
    Ok(flags)
}

/// cgroup2 has a single default hierarchy: a new mount (or reconfigure)
/// applies its flags to the shared root, as Linux `cgroup_apply_root_flags`.
pub fn apply_root_flags(flags: u32) {
    ROOT_FLAGS.store(flags, core::sync::atomic::Ordering::Release);
}

impl FileSystem for CgroupFs {
    fn fs_type(&self) -> &'static str {
        "cgroup2"
    }

    fn super_options(&self) -> String {
        let flags = ROOT_FLAGS.load(core::sync::atomic::Ordering::Acquire);
        let mut out = String::new();
        for (bit, name) in [
            (CGRP_ROOT_NS_DELEGATE, ",nsdelegate"),
            (CGRP_ROOT_FAVOR_DYNMODS, ",favordynmods"),
            (CGRP_ROOT_MEMORY_RECURSIVE_PROT, ",memory_recursiveprot"),
            (
                CGRP_ROOT_MEMORY_HUGETLB_ACCOUNTING,
                ",memory_hugetlb_accounting",
            ),
        ] {
            if flags & bit != 0 {
                out.push_str(name);
            }
        }
        out
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        CgroupDirInode::new(self.root.clone())
    }

    fn statfs(&self) -> Result<StatFs, VfsError> {
        Ok(StatFs {
            magic: CGROUP2_SUPER_MAGIC,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_files: 0,
            free_files: 0,
            max_name_len: 255,
        })
    }

    fn cache_mode(&self) -> CacheMode {
        CacheMode::Revalidate
    }
}

// ------------------------------------------------------------------ Self-test

fn read_text(inode: &Arc<dyn Inode>) -> String {
    let mut buf = [0u8; 512];
    let n = inode.read_at(0, &mut buf).expect("cgroup file read");
    String::from(core::str::from_utf8(&buf[..n]).expect("utf8"))
}

pub fn self_test() {
    let fs = new_fs();
    assert_eq!(fs.fs_type(), "cgroup2");
    assert_eq!(fs.cache_mode(), CacheMode::Revalidate);
    assert_eq!(fs.statfs().expect("statfs").magic, CGROUP2_SUPER_MAGIC);

    let root_dir = fs.root_inode();
    let saved_root_sc = root_cgroup().subtree_control();

    // 1. Check root cgroup.controllers and enable subtree_control.
    let ctrl_file = root_dir
        .lookup("cgroup.controllers")
        .expect("root cgroup.controllers");
    assert_eq!(read_text(&ctrl_file), "cpu memory pids\n");

    let sc_file = root_dir
        .lookup("cgroup.subtree_control")
        .expect("root subtree_control");
    sc_file
        .write_at(0, b"+cpu +memory +pids\n")
        .expect("enable controllers");
    assert_eq!(read_text(&sc_file), "cpu memory pids\n");

    // 2. Create child and nested grandchild cgroups via VFS mkdir.
    let child_dir = root_dir
        .mkdir("__selftest_cg", 0o755)
        .expect("mkdir child cgroup");
    let child_sc = child_dir
        .lookup("cgroup.subtree_control")
        .expect("child subtree_control");
    child_sc
        .write_at(0, b"+pids +memory +cpu\n")
        .expect("child subtree_control");
    let grand_dir = child_dir
        .mkdir("leaf", 0o755)
        .expect("mkdir grandchild cgroup");

    // Cannot rmdir non-empty parent cgroup.
    assert_eq!(root_dir.rmdir("__selftest_cg"), Err(VfsError::NotEmpty));

    let child_node = root_cgroup().child("__selftest_cg").expect("child node");
    let grand_node = child_node.child("leaf").expect("grandchild node");
    assert_eq!(child_node.path(), "/__selftest_cg");
    assert_eq!(grand_node.path(), "/__selftest_cg/leaf");

    // 3. PIDs limit enforcement (pids.max = 2 -> 3rd fork rejected!).
    let pids_max = child_dir.lookup("pids.max").expect("pids.max");
    pids_max.write_at(0, b"2\n").expect("write pids.max");
    assert_eq!(read_text(&pids_max), "2\n");

    check_and_charge_pid(&grand_node).expect("pid 1");
    check_and_charge_pid(&grand_node).expect("pid 2");
    assert_eq!(check_and_charge_pid(&grand_node), Err(VfsError::WouldBlock));
    let pids_cur = child_dir.lookup("pids.current").expect("pids.current");
    assert_eq!(read_text(&pids_cur), "2\n");
    let pids_ev = child_dir.lookup("pids.events").expect("pids.events");
    assert_eq!(read_text(&pids_ev), "max 1\n");
    uncharge_pid(&grand_node);
    uncharge_pid(&grand_node);
    assert_eq!(read_text(&pids_cur), "0\n");

    // 4. Memory limit enforcement (memory.max = 8192 -> over-limit rejected, uncharge restores).
    let mem_max = child_dir.lookup("memory.max").expect("memory.max");
    mem_max.write_at(0, b"8192\n").expect("write memory.max");
    assert_eq!(read_text(&mem_max), "8192\n");

    charge_memory(&grand_node, 4096).expect("charge 4096");
    charge_memory(&grand_node, 4096).expect("charge 8192");
    assert_eq!(charge_memory(&grand_node, 1), Err(VfsError::NoMemory));
    assert_eq!(child_node.memory_current(), 8192);
    assert_eq!(child_node.memory_peak(), 8192);
    uncharge_memory(&grand_node, 4096);
    charge_memory(&grand_node, 4096).expect("re-charge after uncharge");
    uncharge_memory(&grand_node, 8192);
    assert_eq!(child_node.memory_current(), 0);

    // 5. CPU weight & cpu.max throttling ("10000 100000").
    let cpu_weight = child_dir.lookup("cpu.weight").expect("cpu.weight");
    cpu_weight.write_at(0, b"200\n").expect("write cpu.weight");
    assert_eq!(effective_cpu_weight(&child_node), 200);
    assert_eq!(effective_cpu_weight(&grand_node), 200);

    let cpu_max = child_dir.lookup("cpu.max").expect("cpu.max");
    cpu_max
        .write_at(0, b"10000 100000\n")
        .expect("write cpu.max");
    assert_eq!(read_text(&cpu_max), "10000 100000\n");

    assert!(!is_cpu_throttled(&grand_node, 1_000_000));
    account_cpu_time(&grand_node, 6_000, 1_006_000);
    assert!(!is_cpu_throttled(&grand_node, 1_006_000));
    account_cpu_time(&grand_node, 5_000, 1_011_000);
    assert!(is_cpu_throttled(&grand_node, 1_011_000));
    assert_eq!(child_node.nr_throttled(), 1);
    assert_eq!(child_node.ongoing_throttle(1_012_000), 1000);
    // Next period unthrottles automatically.
    assert!(!is_cpu_throttled(&grand_node, 1_106_000));

    // 6. Verify cpu.stat is absent on root and populated on non-root nodes.
    assert_eq!(root_dir.lookup("cpu.stat").err(), Some(VfsError::NotFound));
    let cpu_stat = grand_dir.lookup("cpu.stat").expect("grand cpu.stat");
    assert!(read_text(&cpu_stat).contains("usage_usec 11000\n"));
    account_cpu_usage(&grand_node, 500, 1_106_000, false);
    let parent_stat = child_dir.lookup("cpu.stat").unwrap();
    assert!(read_text(&parent_stat).contains(
        "usage_usec 11500\nuser_usec 11000\nsystem_usec 500\nnr_periods 1\nnr_throttled 1\n"
    ));
    assert_eq!(grand_node.nr_periods.load(Ordering::Relaxed), 0);
    assert_eq!(
        child_node.set_cpu_max(Some(999), 100_000),
        Err(VfsError::InvalidArgument)
    );
    child_node.set_cpu_max(None, 100_000).unwrap();
    account_cpu_time(&grand_node, 500, 1_306_000);
    assert!(read_text(&parent_stat).contains("nr_periods 1\n"));

    // 7. Clean up leaf & parent via rmdir and restore root subtree_control.
    drop(grand_dir);
    child_dir.rmdir("leaf").expect("rmdir leaf");
    drop(child_dir);
    root_dir.rmdir("__selftest_cg").expect("rmdir child");
    assert!(root_cgroup().child("__selftest_cg").is_none());
    *root_cgroup().subtree_control.lock() = saved_root_sc;
}

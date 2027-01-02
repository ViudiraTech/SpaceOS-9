/*
 *
 *       src/sched/ns.rs
 *       Linux namespaces (PID, NET, UTS, IPC, USER, MNT, CGROUP) and setns(2)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux namespace isolation primitives: UTS, IPC, NET, PID, USER, CGROUP,
//! `/proc/<pid>/ns/*` magic-link inodes, `unshare_namespaces`, and `setns(2)`.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::cap::{self, CAP_SYS_ADMIN};
use super::{TaskRef, current};
use crate::{
    spk::{self, UTS_DEFAULT_NODENAME, UTS_DOMAINNAME, UTS_FIELD_LEN, UtsName},
    sync::SpinLock,
    vfs::{self, Inode, InodeKind, Stat, VfsError, abi, tree},
};

// Linux CLONE_NEW* namespace flags (include/uapi/linux/sched.h).
pub const CLONE_NEWNS: u64 = 0x0002_0000;
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
pub const CLONE_NEWPID: u64 = 0x2000_0000;
pub const CLONE_NEWNET: u64 = 0x4000_0000;

/// Bitmask of all Linux namespace clone/unshare/setns flags.
pub const CLONE_NEW_ALL: u64 = CLONE_NEWNS
    | CLONE_NEWCGROUP
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNET;

// Initial namespace inode numbers matching Linux include/linux/proc_ns.h.
pub const PROC_CGROUP_INIT_INO: u64 = 0xEFFF_FFFB;
pub const PROC_PID_INIT_INO: u64 = 0xEFFF_FFFC;
pub const PROC_USER_INIT_INO: u64 = 0xEFFF_FFFD;
pub const PROC_UTS_INIT_INO: u64 = 0xEFFF_FFFE;
pub const PROC_IPC_INIT_INO: u64 = 0xEFFF_FFFF;
pub const PROC_MNT_INIT_INO: u64 = 0xEFFF_FFF8;
pub const PROC_NET_INIT_INO: u64 = 0xEFFF_FFF9;

/// Maximum nesting depth for PID and User namespaces (Linux MAX_PID_NS_LEVEL).
pub const MAX_PID_NS_LEVEL: u32 = 32;
pub const MAX_USER_NS_LEVEL: u32 = 32;

/// Linux unmapped UID/GID overflow identity (`nobody` / `nogroup`).
pub const OVERFLOW_UID: u32 = 65534;
pub const OVERFLOW_GID: u32 = 65534;
/// `kernel.overflowuid` and `kernel.overflowgid`: what users and groups that a
/// namespace does not know are shown as.
pub static OVERFLOW_IDS: [AtomicU32; 2] =
    [AtomicU32::new(OVERFLOW_UID), AtomicU32::new(OVERFLOW_GID)];

/// Maximum extents accepted in `/proc/<pid>/{uid_map,gid_map}` (Linux 4.15+).
pub const MAX_ID_MAP_EXTENTS: usize = 340;

const UTS_MAX_LEN: usize = UTS_FIELD_LEN - 1;

static NEXT_NS_INUM: AtomicU64 = AtomicU64::new(0xF000_0010);
static NEXT_UTS_ID: AtomicU64 = AtomicU64::new(2);
static NEXT_IPC_ID: AtomicU64 = AtomicU64::new(2);
static NEXT_NET_ID: AtomicU64 = AtomicU64::new(2);
static NEXT_PID_NS_ID: AtomicU64 = AtomicU64::new(2);
static NEXT_USER_NS_ID: AtomicU64 = AtomicU64::new(2);

fn alloc_inum() -> u64 {
    NEXT_NS_INUM.fetch_add(1, Ordering::Relaxed)
}

/// Map a `MountNamespace::id` to a unique Linux-style `/proc/<pid>/ns/mnt` inum.
pub fn mnt_ns_inum(mnt_id: u64) -> u64 {
    if mnt_id <= 1 {
        PROC_MNT_INIT_INO
    } else {
        0xF100_0000u64.saturating_add(mnt_id)
    }
}

fn fill_uts_field(text: &str) -> [u8; UTS_FIELD_LEN] {
    let mut field = [0u8; UTS_FIELD_LEN];
    let len = text.len().min(UTS_MAX_LEN);
    field[..len].copy_from_slice(&text.as_bytes()[..len]);
    field
}

// ------------------------------------------------------------------ UTS namespace

/// Isolated UTS namespace owning `nodename` and `domainname`.
pub struct UtsNamespace {
    pub id: u64,
    pub inum: u64,
    /// Who may change the names.
    pub user_ns: Arc<UserNamespace>,
    nodename: SpinLock<String>,
    domainname: SpinLock<String>,
}

static INIT_UTS_NS: SpinLock<Option<Arc<UtsNamespace>>> = SpinLock::new(None);

/// Return the initial (root) UTS namespace.
pub fn init_uts_ns() -> Arc<UtsNamespace> {
    let mut guard = INIT_UTS_NS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(UtsNamespace {
        id: 1,
        inum: PROC_UTS_INIT_INO,
        user_ns: init_user_ns(),
        nodename: SpinLock::new(String::from(UTS_DEFAULT_NODENAME)),
        domainname: SpinLock::new(String::from(UTS_DOMAINNAME)),
    });
    *guard = Some(ns.clone());
    ns
}

impl UtsNamespace {
    /// Clone this UTS namespace, copying current hostname and domainname into
    /// an independent child namespace.
    pub fn clone_ns(&self, user_ns: Arc<UserNamespace>) -> Arc<Self> {
        let nodename = self.nodename();
        let domainname = self.domainname();
        Arc::new(Self {
            id: NEXT_UTS_ID.fetch_add(1, Ordering::Relaxed),
            inum: alloc_inum(),
            user_ns,
            nodename: SpinLock::new(nodename),
            domainname: SpinLock::new(domainname),
        })
    }

    pub fn nodename(&self) -> String {
        self.nodename.lock().clone()
    }

    pub fn domainname(&self) -> String {
        self.domainname.lock().clone()
    }

    pub fn set_nodename(&self, bytes: &[u8]) -> Result<(), VfsError> {
        if bytes.len() > UTS_MAX_LEN || bytes.contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        let text = core::str::from_utf8(bytes).map_err(|_| VfsError::InvalidArgument)?;
        *self.nodename.lock() = String::from(text);
        if self.id == 1 {
            let _ = spk::set_hostname(bytes);
        }
        Ok(())
    }

    pub fn set_domainname(&self, bytes: &[u8]) -> Result<(), VfsError> {
        if bytes.len() > UTS_MAX_LEN || bytes.contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        let text = core::str::from_utf8(bytes).map_err(|_| VfsError::InvalidArgument)?;
        *self.domainname.lock() = String::from(text);
        if self.id == 1 {
            let _ = spk::set_domainname(bytes);
        }
        Ok(())
    }

    /// Build a Linux `struct new_utsname` snapshot using this namespace's
    /// nodename and domainname.
    pub fn utsname(&self) -> UtsName {
        let mut uts = spk::utsname();
        uts.nodename = fill_uts_field(&self.nodename());
        uts.domainname = fill_uts_field(&self.domainname());
        uts
    }
}

// ------------------------------------------------------------------ IPC namespace

/// Isolated SysV / POSIX IPC namespace tag and key registries.
pub struct IpcNamespace {
    pub(crate) sysv: crate::ipc::sysv::Ipc,
    pub id: u64,
    pub inum: u64,
    pub shm_id_offset: u32,
    shm_keys: SpinLock<BTreeMap<i32, i32>>,
    sem_keys: SpinLock<BTreeMap<i32, i32>>,
    mq_names: SpinLock<BTreeMap<String, u64>>,
}

static INIT_IPC_NS: SpinLock<Option<Arc<IpcNamespace>>> = SpinLock::new(None);

/// Return the initial (root) IPC namespace.
pub fn init_ipc_ns() -> Arc<IpcNamespace> {
    let mut guard = INIT_IPC_NS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(IpcNamespace {
        id: 1,
        inum: PROC_IPC_INIT_INO,
        shm_id_offset: 0,
        shm_keys: SpinLock::new(BTreeMap::new()),
        sem_keys: SpinLock::new(BTreeMap::new()),
        sysv: crate::ipc::sysv::Ipc::new(),
        mq_names: SpinLock::new(BTreeMap::new()),
    });
    *guard = Some(ns.clone());
    ns
}

impl IpcNamespace {
    /// Allocate a fresh, empty IPC namespace isolated from all other namespaces.
    pub fn new_isolated() -> Arc<Self> {
        let id = NEXT_IPC_ID.fetch_add(1, Ordering::Relaxed);
        let shm_id_offset = ((id.saturating_sub(1)) & 0x7FFF) as u32 * 65536;
        Arc::new(Self {
            id,
            inum: alloc_inum(),
            shm_id_offset,
            shm_keys: SpinLock::new(BTreeMap::new()),
            sem_keys: SpinLock::new(BTreeMap::new()),
            sysv: crate::ipc::sysv::Ipc::new(),
            mq_names: SpinLock::new(BTreeMap::new()),
        })
    }

    pub fn lookup_shm(&self, key: i32) -> Option<i32> {
        self.shm_keys.lock().get(&key).copied()
    }

    pub fn register_shm(&self, key: i32, shmid: i32) -> Result<(), VfsError> {
        let mut map = self.shm_keys.lock();
        if map.contains_key(&key) {
            return Err(VfsError::AlreadyExists);
        }
        map.insert(key, shmid);
        Ok(())
    }

    pub fn remove_shm(&self, key: i32) -> Option<i32> {
        self.shm_keys.lock().remove(&key)
    }

    pub fn lookup_sem(&self, key: i32) -> Option<i32> {
        self.sem_keys.lock().get(&key).copied()
    }

    pub fn register_sem(&self, key: i32, semid: i32) -> Result<(), VfsError> {
        let mut map = self.sem_keys.lock();
        if map.contains_key(&key) {
            return Err(VfsError::AlreadyExists);
        }
        map.insert(key, semid);
        Ok(())
    }

    pub fn remove_sem(&self, key: i32) -> Option<i32> {
        self.sem_keys.lock().remove(&key)
    }

    pub fn lookup_mq(&self, name: &str) -> Option<u64> {
        self.mq_names.lock().get(name).copied()
    }

    pub fn register_mq(&self, name: &str, id: u64) -> Result<(), VfsError> {
        let mut map = self.mq_names.lock();
        if map.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        map.insert(String::from(name), id);
        Ok(())
    }

    pub fn remove_mq(&self, name: &str) -> Option<u64> {
        self.mq_names.lock().remove(name)
    }
}

// ------------------------------------------------------------------ NET namespace

/// Isolated network namespace tag governing device membership, loopback state,
/// and IP forwarding policy.
pub struct NetNamespace {
    pub id: u64,
    pub inum: u64,
    pub name: String,
    /// Who may configure the network.
    pub user_ns: Arc<UserNamespace>,
    ipv4_forwarding: AtomicBool,
    ipv6_forwarding: AtomicBool,
    pub(crate) interfaces: Option<crate::net::interface::Interfaces>,
    devices: SpinLock<BTreeSet<u32>>,
}

static INIT_NET_NS: SpinLock<Option<Arc<NetNamespace>>> = SpinLock::new(None);

/// Return the initial (root) network namespace (`id == 1`).
pub fn init_net_ns() -> Arc<NetNamespace> {
    let mut guard = INIT_NET_NS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(NetNamespace {
        id: 1,
        inum: PROC_NET_INIT_INO,
        name: String::from("init"),
        user_ns: init_user_ns(),
        ipv4_forwarding: AtomicBool::new(false),
        ipv6_forwarding: AtomicBool::new(false),
        interfaces: None,
        devices: SpinLock::new(BTreeSet::new()),
    });
    *guard = Some(ns.clone());
    ns
}

impl NetNamespace {
    /// Allocate a fresh isolated network namespace with its own loopback tag.
    pub fn new_isolated(user_ns: Arc<UserNamespace>) -> Arc<Self> {
        let id = NEXT_NET_ID.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            id,
            inum: alloc_inum(),
            name: format!("netns-{}", id),
            user_ns,
            ipv4_forwarding: AtomicBool::new(false),
            ipv6_forwarding: AtomicBool::new(false),
            interfaces: Some(crate::net::interface::Interfaces::new()),
            devices: SpinLock::new(BTreeSet::from([1])),
        })
    }

    pub fn is_init(&self) -> bool {
        self.id == 1
    }

    pub fn ipv4_forwarding(&self) -> bool {
        self.ipv4_forwarding.load(Ordering::Acquire)
    }

    pub fn set_ipv4_forwarding(&self, enabled: bool) {
        self.ipv4_forwarding.store(enabled, Ordering::Release);
    }

    pub fn ipv6_forwarding(&self) -> bool {
        self.ipv6_forwarding.load(Ordering::Acquire)
    }

    pub fn set_ipv6_forwarding(&self, enabled: bool) {
        self.ipv6_forwarding.store(enabled, Ordering::Release);
    }

    pub fn attach_device(&self, ifindex: u32) {
        self.devices.lock().insert(ifindex);
    }

    pub fn detach_device(&self, ifindex: u32) {
        self.devices.lock().remove(&ifindex);
    }

    pub fn has_device(&self, ifindex: u32) -> bool {
        self.devices.lock().contains(&ifindex)
    }

    /// Filter predicate for `NetDevice` membership by owning `net_ns_id`.
    pub fn owns_device(&self, device_net_ns_id: u64) -> bool {
        device_net_ns_id == self.id
    }

    pub fn device_indices(&self) -> Vec<u32> {
        self.devices.lock().iter().copied().collect()
    }
}

// ------------------------------------------------------------------ PID namespace

/// Hierarchical Linux PID namespace with namespace-local vPID allocation
/// starting from 1 and PID 1 reaper enforcement.
pub struct PidNamespace {
    pub id: u64,
    pub inum: u64,
    pub level: u32,
    pub parent: Option<Arc<PidNamespace>>,
    pub(crate) pid_max: crate::vfs::procfs::IntControl,
    next_pid: AtomicU64,
    pid_to_global: SpinLock<BTreeMap<u64, u64>>,
    global_to_pid: SpinLock<BTreeMap<u64, u64>>,
    init_global_tid: AtomicU64,
    reaper_dead: AtomicBool,
}

// Serialize publication across all levels against namespace teardown.
static PID_ALLOCATION: SpinLock<()> = SpinLock::new(());
static INIT_PID_NS: SpinLock<Option<Arc<PidNamespace>>> = SpinLock::new(None);

/// Return the initial (root) PID namespace (`level == 0`).
pub fn init_pid_ns() -> Arc<PidNamespace> {
    let mut guard = INIT_PID_NS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(PidNamespace {
        id: 1,
        inum: PROC_PID_INIT_INO,
        pid_max: crate::vfs::procfs::IntControl::new("pid_max", 4194304, 301, 4194304),
        level: 0,
        parent: None,
        next_pid: AtomicU64::new(2), // Reserve PID 1 for the initial user process.
        pid_to_global: SpinLock::new(BTreeMap::new()),
        global_to_pid: SpinLock::new(BTreeMap::new()),
        init_global_tid: AtomicU64::new(1),
        reaper_dead: AtomicBool::new(false),
    });
    *guard = Some(ns.clone());
    ns
}

impl PidNamespace {
    /// Create a nested child PID namespace under `parent`.
    pub fn new_child(parent: Arc<PidNamespace>) -> Result<Arc<Self>, VfsError> {
        if parent.level >= MAX_PID_NS_LEVEL {
            return Err(VfsError::NoSpace);
        }
        Ok(Arc::new(Self {
            id: NEXT_PID_NS_ID.fetch_add(1, Ordering::Relaxed),
            inum: alloc_inum(),
            level: parent.level + 1,
            pid_max: crate::vfs::procfs::IntControl::new(
                "pid_max",
                parent.pid_max.get(),
                301,
                4194304,
            ),
            parent: Some(parent),
            next_pid: AtomicU64::new(1),
            pid_to_global: SpinLock::new(BTreeMap::new()),
            global_to_pid: SpinLock::new(BTreeMap::new()),
            init_global_tid: AtomicU64::new(0),
            reaper_dead: AtomicBool::new(false),
        }))
    }

    pub(crate) fn last_pid(&self) -> u64 {
        self.next_pid.load(Ordering::Acquire) - 1
    }
    // Called under the corresponding ID registry lock. Keep low IDs for
    // early boot after the first wrap, as Linux's RESERVED_PIDS does.
    pub(super) fn reserve_number(&self, occupied: impl Fn(u64) -> bool) -> Result<u64, VfsError> {
        let max = u64::from(self.pid_max.get());
        let next = self.next_pid.load(Ordering::Relaxed);
        let first = if next >= max { 300 } else { next };
        let id = (first..max)
            .chain(300..first)
            .find(|&id| !occupied(id))
            .ok_or(VfsError::WouldBlock)?;
        self.next_pid.store(id + 1, Ordering::Release);
        Ok(id)
    }

    /// Allocate a namespace-local PID starting from 1 for `global_tid`.
    /// The first allocated task in a child namespace becomes its PID 1 reaper.
    fn allocate_vpid(&self, global_tid: u64) -> Result<u64, VfsError> {
        if let Some(&existing) = self.global_to_pid.lock().get(&global_tid) {
            return Ok(existing);
        }
        let vpid = if self.level == 0 {
            global_tid
        } else {
            let map = self.pid_to_global.lock();
            self.reserve_number(|id| map.contains_key(&id))?
        };
        if vpid == 1 {
            let _ = self.init_global_tid.compare_exchange(
                0,
                global_tid,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.pid_to_global.lock().insert(vpid, global_tid);
        self.global_to_pid.lock().insert(global_tid, vpid);
        Ok(vpid)
    }

    /// Allocate a namespace-local PID, failing with `NoMemory` once this
    /// namespace's PID 1 reaper has exited (Linux `alloc_pid` semantics).
    pub fn try_allocate_vpid(&self, global_tid: u64) -> Result<u64, VfsError> {
        if self.reaper_dead.load(Ordering::Acquire) {
            return Err(VfsError::NoMemory);
        }
        self.register_hierarchy(global_tid)
    }

    /// Register `global_tid` in this PID namespace and every ancestor up to root.
    /// Returns the vPID in `self`.
    pub fn register_hierarchy(&self, global_tid: u64) -> Result<u64, VfsError> {
        if self.level == 0 {
            return Ok(global_tid);
        }
        let _guard = PID_ALLOCATION.lock();
        let chain = core::iter::successors(Some(self), |ns| ns.parent.as_deref())
            .take_while(|ns| ns.level != 0);
        if chain.clone().any(|ns| ns.is_reaper_dead()) {
            return Err(VfsError::NoMemory);
        }
        for ns in chain {
            if let Err(e) = ns.allocate_vpid(global_tid) {
                self.cancel_locked(global_tid);
                return Err(e);
            }
        }
        Ok(self.nr(global_tid))
    }

    /// PID as seen in this namespace, or zero for an invisible task.
    pub fn nr(&self, id: u64) -> u64 {
        if self.level == 0 {
            id
        } else {
            self.global_to_vpid(id).unwrap_or(0)
        }
    }

    pub fn contains(&self, child: &Self) -> bool {
        core::iter::successors(Some(child), |n| n.parent.as_deref()).any(|n| n.id == self.id)
    }

    pub fn numbers(&self, child: &Self, id: u64) -> String {
        let mut values = Vec::new();
        for ns in core::iter::successors(Some(child), |n| n.parent.as_deref()) {
            values.push(format!("{}", ns.nr(id)));
            if ns.id == self.id {
                values.reverse();
                return values.join("\t");
            }
        }
        String::from("0")
    }

    /// Unwind a reservation when fork fails before the child is published.
    pub fn cancel_pid(&self, id: u64) {
        let _guard = PID_ALLOCATION.lock();
        self.cancel_locked(id)
    }
    fn cancel_locked(&self, id: u64) {
        for ns in
            core::iter::successors(Some(self), |n| n.parent.as_deref()).take_while(|n| n.level != 0)
        {
            if let Some(n) = ns.global_to_pid.lock().remove(&id) {
                ns.pid_to_global.lock().remove(&n);
                if n == 1 {
                    ns.init_global_tid.store(0, Ordering::Release);
                    ns.next_pid.store(1, Ordering::Release);
                }
            }
        }
    }

    /// Unregister a dying/reaped `global_tid` from this namespace and ancestors.
    pub fn unregister(&self, global_tid: u64) {
        if let Some(vpid) = self.global_to_pid.lock().remove(&global_tid) {
            self.pid_to_global.lock().remove(&vpid);
        }
        if self.level > 0 && self.init_global_tid.load(Ordering::Acquire) == global_tid {
            self.reaper_dead.store(true, Ordering::Release);
        }
        if let Some(ref parent) = self.parent {
            parent.unregister(global_tid);
        }
    }

    /// Translate a global TID/TGID to its local PID in this namespace.
    pub fn global_to_vpid(&self, global_tid: u64) -> Option<u64> {
        if global_tid == 0 {
            return None;
        }
        if let Some(&vpid) = self.global_to_pid.lock().get(&global_tid) {
            return Some(vpid);
        }
        if self.level == 0 {
            Some(global_tid)
        } else {
            None
        }
    }

    /// Translate a namespace-local PID to its global TID/TGID.
    pub fn vpid_to_global(&self, vpid: u64) -> Option<u64> {
        if vpid == 0 {
            return None;
        }
        if let Some(&global) = self.pid_to_global.lock().get(&vpid) {
            return Some(global);
        }
        if self.level == 0 { Some(vpid) } else { None }
    }

    pub fn init_global_tid(&self) -> u64 {
        self.init_global_tid.load(Ordering::Acquire)
    }

    pub fn is_init_process(&self, global_tid: u64) -> bool {
        let init_tid = self.init_global_tid.load(Ordering::Acquire);
        init_tid != 0 && init_tid == global_tid
    }

    pub fn is_reaper_dead(&self) -> bool {
        self.reaper_dead.load(Ordering::Acquire)
    }

    /// Return the global TID of the reaper responsible for orphaned children
    /// of `exiting_global_tid` (PID 1 of this namespace if alive, else parent's).
    pub fn reaper_for_exit(&self, exiting_global_tid: u64) -> u64 {
        let init_tid = self.init_global_tid.load(Ordering::Acquire);
        if init_tid != 0
            && init_tid != exiting_global_tid
            && !self.reaper_dead.load(Ordering::Acquire)
        {
            return init_tid;
        }
        if let Some(ref parent) = self.parent {
            return parent.reaper_for_exit(exiting_global_tid);
        }
        1
    }

    /// Enforce Linux PID 1 exit semantics (`zap_pid_ns_processes`): mark this
    /// non-root namespace's reaper dead and return all remaining global TIDs in
    /// the namespace so the caller can deliver `SIGKILL` to them.
    pub fn mark_init_exited(&self) -> Vec<u64> {
        if self.level == 0 {
            return Vec::new();
        }
        let _guard = PID_ALLOCATION.lock();
        self.reaper_dead.store(true, Ordering::Release);
        let init_tid = self.init_global_tid.load(Ordering::Acquire);
        self.global_to_pid
            .lock()
            .keys()
            .copied()
            .filter(|&tid| tid != init_tid)
            .collect()
    }

    /// All global TIDs currently visible inside this PID namespace.
    pub fn visible_global_tids(&self) -> Vec<u64> {
        self.global_to_pid.lock().keys().copied().collect()
    }
}

// ------------------------------------------------------------------ USER namespace

/// Single UID or GID mapping extent (`<inside_id> <outside_id> <count>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdMapExtent {
    pub inside_id: u32,
    pub outside_id: u32,
    pub count: u32,
}

/// Hierarchical Linux user namespace with write-once UID/GID maps and
/// `setgroups` policy.
pub struct UserNamespace {
    pub id: u64,
    pub inum: u64,
    pub level: u32,
    pub parent: Option<Arc<UserNamespace>>,
    pub owner_uid: u32,
    pub owner_gid: u32,
    uid_map: SpinLock<Option<Vec<IdMapExtent>>>,
    gid_map: SpinLock<Option<Vec<IdMapExtent>>>,
    setgroups_allowed: AtomicBool,
    setgroups_locked: AtomicBool,
}

/// Whether there ever was a user namespace besides the initial one. Until then
/// IDs are the same for everyone, which spares system calls the translation.
static NESTED_USER_NS: AtomicBool = AtomicBool::new(false);

/// `from_kuid_munged(current_user_ns(), uid)`: a UID as the current task knows
/// it.
pub fn uid_to_user(uid: u32) -> u32 {
    if !NESTED_USER_NS.load(Ordering::Acquire) {
        return uid;
    }
    current_ns_proxy().user.map_uid_from_host(uid)
}

/// `from_kgid_munged(current_user_ns(), gid)`.
pub fn gid_to_user(gid: u32) -> u32 {
    if !NESTED_USER_NS.load(Ordering::Acquire) {
        return gid;
    }
    current_ns_proxy().user.map_gid_from_host(gid)
}

/// `make_kuid(current_user_ns(), uid)`: the UID that the current task means,
/// `None` if there is none.
pub fn uid_from_user(uid: u32) -> Option<u32> {
    if uid == u32::MAX {
        return None;
    }
    if !NESTED_USER_NS.load(Ordering::Acquire) {
        return Some(uid);
    }
    current_ns_proxy().user.map_uid_to_host(uid)
}

/// `make_kgid(current_user_ns(), gid)`.
pub fn gid_from_user(gid: u32) -> Option<u32> {
    if gid == u32::MAX {
        return None;
    }
    if !NESTED_USER_NS.load(Ordering::Acquire) {
        return Some(gid);
    }
    current_ns_proxy().user.map_gid_to_host(gid)
}

static INIT_USER_NS: SpinLock<Option<Arc<UserNamespace>>> = SpinLock::new(None);

/// Return the initial (root) user namespace (`level == 0`, identity map).
pub fn init_user_ns() -> Arc<UserNamespace> {
    let mut guard = INIT_USER_NS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(UserNamespace {
        id: 1,
        inum: PROC_USER_INIT_INO,
        level: 0,
        parent: None,
        owner_uid: 0,
        owner_gid: 0,
        uid_map: SpinLock::new(Some(alloc::vec![IdMapExtent {
            inside_id: 0,
            outside_id: 0,
            count: u32::MAX,
        }])),
        gid_map: SpinLock::new(Some(alloc::vec![IdMapExtent {
            inside_id: 0,
            outside_id: 0,
            count: u32::MAX,
        }])),
        setgroups_allowed: AtomicBool::new(true),
        setgroups_locked: AtomicBool::new(true),
    });
    *guard = Some(ns.clone());
    ns
}

impl UserNamespace {
    /// Create a nested child user namespace owned by `(owner_uid, owner_gid)`.
    pub fn new_child(
        parent: Arc<UserNamespace>,
        owner_uid: u32,
        owner_gid: u32,
    ) -> Result<Arc<Self>, VfsError> {
        if parent.level >= MAX_USER_NS_LEVEL {
            return Err(VfsError::NoSpace);
        }
        // The creator has to exist in the parent.
        if !parent.has_ids(owner_uid, owner_gid) {
            return Err(VfsError::NotPermitted);
        }
        let setgroups_allowed = parent.setgroups_allowed();
        NESTED_USER_NS.store(true, Ordering::Release);
        Ok(Arc::new(Self {
            id: NEXT_USER_NS_ID.fetch_add(1, Ordering::Relaxed),
            inum: alloc_inum(),
            level: parent.level + 1,
            parent: Some(parent),
            owner_uid,
            owner_gid,
            uid_map: SpinLock::new(None),
            gid_map: SpinLock::new(None),
            setgroups_allowed: AtomicBool::new(setgroups_allowed),
            setgroups_locked: AtomicBool::new(false),
        }))
    }

    /// Parse Linux `uid_map` / `gid_map` lines (`"<inside> <outside> <count>\n"`).
    /// Enforces max 340 extents, non-zero counts, u32 bounds, and disjoint ranges.
    pub fn parse_id_map(text: &str) -> Result<Vec<IdMapExtent>, VfsError> {
        let mut extents: Vec<IdMapExtent> = Vec::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if extents.len() >= MAX_ID_MAP_EXTENTS {
                return Err(VfsError::InvalidArgument);
            }
            let mut parts = line.split_ascii_whitespace();
            let inside_str = parts.next().ok_or(VfsError::InvalidArgument)?;
            let outside_str = parts.next().ok_or(VfsError::InvalidArgument)?;
            let count_str = parts.next().ok_or(VfsError::InvalidArgument)?;
            if parts.next().is_some() {
                return Err(VfsError::InvalidArgument);
            }
            let inside_id = inside_str
                .parse::<u32>()
                .map_err(|_| VfsError::InvalidArgument)?;
            let outside_id = outside_str
                .parse::<u32>()
                .map_err(|_| VfsError::InvalidArgument)?;
            let count = count_str
                .parse::<u32>()
                .map_err(|_| VfsError::InvalidArgument)?;
            if count == 0 {
                return Err(VfsError::InvalidArgument);
            }
            let in_end = u64::from(inside_id) + u64::from(count);
            let out_end = u64::from(outside_id) + u64::from(count);
            if in_end > u64::from(u32::MAX) || out_end > u64::from(u32::MAX) {
                return Err(VfsError::InvalidArgument);
            }
            // Reject overlapping inside or outside ranges.
            for prev in &extents {
                let p_in_start = u64::from(prev.inside_id);
                let p_in_end = p_in_start + u64::from(prev.count);
                if u64::from(inside_id) < p_in_end && p_in_start < in_end {
                    return Err(VfsError::InvalidArgument);
                }
                let p_out_start = u64::from(prev.outside_id);
                let p_out_end = p_out_start + u64::from(prev.count);
                if u64::from(outside_id) < p_out_end && p_out_start < out_end {
                    return Err(VfsError::InvalidArgument);
                }
            }
            extents.push(IdMapExtent {
                inside_id,
                outside_id,
                count,
            });
        }
        if extents.is_empty() {
            return Err(VfsError::InvalidArgument);
        }
        Ok(extents)
    }

    fn parent_covers(&self, outside_id: u32, count: u32, is_gid: bool) -> Result<(), VfsError> {
        let Some(ref parent) = self.parent else {
            return Ok(());
        };
        if parent.level == 0 {
            return Ok(());
        }
        let parent_extents = {
            let guard = if is_gid {
                parent.gid_map.lock()
            } else {
                parent.uid_map.lock()
            };
            guard.clone().ok_or(VfsError::NotPermitted)?
        };
        let mut sorted = parent_extents;
        sorted.sort_by_key(|e| e.inside_id);
        let mut cur = u64::from(outside_id);
        let end = cur + u64::from(count);
        for ext in sorted {
            let e_start = u64::from(ext.inside_id);
            let e_end = e_start + u64::from(ext.count);
            if e_end <= cur {
                continue;
            }
            if e_start > cur {
                return Err(VfsError::NotPermitted);
            }
            cur = cur.max(e_end);
            if cur >= end {
                break;
            }
        }
        if cur < end {
            return Err(VfsError::NotPermitted);
        }
        Ok(())
    }

    /// Write `/proc/<pid>/uid_map` (write-once).
    pub fn write_uid_map(&self, text: &str) -> Result<(), VfsError> {
        if self.level == 0 {
            return Err(VfsError::NotPermitted);
        }
        let extents = Self::parse_id_map(text)?;
        for ext in &extents {
            self.parent_covers(ext.outside_id, ext.count, false)?;
        }
        let mut slot = self.uid_map.lock();
        if slot.is_some() {
            return Err(VfsError::NotPermitted);
        }
        *slot = Some(extents);
        Ok(())
    }

    /// Write `/proc/<pid>/gid_map` (write-once; locks `setgroups`).
    pub fn write_gid_map(&self, text: &str) -> Result<(), VfsError> {
        if self.level == 0 {
            return Err(VfsError::NotPermitted);
        }
        let extents = Self::parse_id_map(text)?;
        for ext in &extents {
            self.parent_covers(ext.outside_id, ext.count, true)?;
        }
        let mut slot = self.gid_map.lock();
        if slot.is_some() {
            return Err(VfsError::NotPermitted);
        }
        *slot = Some(extents);
        self.setgroups_locked.store(true, Ordering::Release);
        Ok(())
    }

    fn map_id_to_host(&self, ns_id: u32, is_gid: bool) -> Option<u32> {
        if self.level == 0 {
            return Some(ns_id);
        }
        let outside = {
            let guard = if is_gid {
                self.gid_map.lock()
            } else {
                self.uid_map.lock()
            };
            let extents = guard.as_ref()?;
            let mut found = None;
            for ext in extents {
                if ns_id >= ext.inside_id && (ns_id - ext.inside_id) < ext.count {
                    found = Some(ext.outside_id + (ns_id - ext.inside_id));
                    break;
                }
            }
            found?
        };
        self.parent.as_ref()?.map_id_to_host(outside, is_gid)
    }

    fn try_map_id_from_host(&self, host_id: u32, is_gid: bool) -> Option<u32> {
        if self.level == 0 {
            return Some(host_id);
        }
        let parent_id = self
            .parent
            .as_ref()?
            .try_map_id_from_host(host_id, is_gid)?;
        let guard = if is_gid {
            self.gid_map.lock()
        } else {
            self.uid_map.lock()
        };
        let extents = guard.as_ref()?;
        for ext in extents {
            if parent_id >= ext.outside_id && (parent_id - ext.outside_id) < ext.count {
                return Some(ext.inside_id + (parent_id - ext.outside_id));
            }
        }
        None
    }

    /// Whether this is `other` or one of its descendants, over which
    /// capabilities in `other` extend.
    pub fn is_within(&self, other: &Self) -> bool {
        let mut namespace = self;
        while namespace.id != other.id {
            match &namespace.parent {
                Some(parent) => namespace = parent,
                None => return false,
            }
        }
        true
    }

    /// Whether a host UID is root here or in a namespace around this one.
    pub fn has_root(&self, uid: u32) -> bool {
        self.try_map_id_from_host(uid, false) == Some(0)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.has_root(uid))
    }

    /// Whether both a host UID and a host GID exist in this namespace
    /// (Linux `privileged_wrt_inode_uidgid`).
    pub fn has_ids(&self, uid: u32, gid: u32) -> bool {
        self.try_map_id_from_host(uid, false).is_some()
            && self.try_map_id_from_host(gid, true).is_some()
    }

    /// Translate a namespace-local UID into the initial (host) UID, or `None` if unmapped.
    pub fn map_uid_to_host(&self, ns_uid: u32) -> Option<u32> {
        self.map_id_to_host(ns_uid, false)
    }

    /// Translate a host UID into this namespace's UID, returning `kernel.overflowuid` if unmapped.
    pub fn map_uid_from_host(&self, host_uid: u32) -> u32 {
        self.try_map_id_from_host(host_uid, false)
            .unwrap_or_else(|| OVERFLOW_IDS[0].load(Ordering::Relaxed))
    }

    /// Translate a namespace-local GID into the initial (host) GID, or `None` if unmapped.
    pub fn map_gid_to_host(&self, ns_gid: u32) -> Option<u32> {
        self.map_id_to_host(ns_gid, true)
    }

    /// Translate a host GID into this namespace's GID, returning `kernel.overflowgid` if unmapped.
    pub fn map_gid_from_host(&self, host_gid: u32) -> u32 {
        self.try_map_id_from_host(host_gid, true)
            .unwrap_or_else(|| OVERFLOW_IDS[1].load(Ordering::Relaxed))
    }

    /// The map as `viewer` sees it: outside IDs in terms of its own namespace,
    /// or of the parent when it looks at its own map.
    fn format_map(&self, is_gid: bool, viewer: &UserNamespace) -> String {
        let extents = if is_gid {
            self.gid_map.lock().clone()
        } else {
            self.uid_map.lock().clone()
        };
        let mut out = String::new();
        for ext in extents.unwrap_or_default() {
            let outside = match &self.parent {
                Some(parent) if viewer.id != self.id => parent
                    .map_id_to_host(ext.outside_id, is_gid)
                    .and_then(|host| viewer.try_map_id_from_host(host, is_gid))
                    .unwrap_or(u32::MAX),
                _ => ext.outside_id,
            };
            out.push_str(&format!(
                "{:>10} {:>10} {:>10}\n",
                ext.inside_id, outside, ext.count
            ));
        }
        out
    }

    pub fn format_uid_map(&self, viewer: &UserNamespace) -> String {
        self.format_map(false, viewer)
    }

    pub fn format_gid_map(&self, viewer: &UserNamespace) -> String {
        self.format_map(true, viewer)
    }

    /// `userns_may_setgroups`: dropping a group may not gain access before the
    /// parent agreed to it with a map.
    pub fn may_setgroups(&self) -> bool {
        self.gid_map.lock().is_some() && self.setgroups_allowed()
    }

    /// Write `/proc/<pid>/setgroups` (`"allow"` or `"deny"`).
    /// Once `"deny"` is written or `gid_map` is established, switching to
    /// `"allow"` is permanently forbidden.
    pub fn write_setgroups(&self, text: &str) -> Result<(), VfsError> {
        let token = text.trim();
        match token {
            "deny" => {
                if self.setgroups_locked.load(Ordering::Acquire)
                    && self.setgroups_allowed.load(Ordering::Acquire)
                {
                    return Err(VfsError::NotPermitted);
                }
                self.setgroups_allowed.store(false, Ordering::Release);
                self.setgroups_locked.store(true, Ordering::Release);
                Ok(())
            }
            "allow" => {
                if !self.setgroups_allowed.load(Ordering::Acquire) {
                    return Err(VfsError::NotPermitted);
                }
                Ok(())
            }
            _ => Err(VfsError::InvalidArgument),
        }
    }

    pub fn setgroups_allowed(&self) -> bool {
        self.setgroups_allowed.load(Ordering::Acquire)
    }

    pub fn format_setgroups(&self) -> &'static str {
        if self.setgroups_allowed() {
            "allow\n"
        } else {
            "deny\n"
        }
    }

    /// Return `true` if `self` is equal to or nested beneath `ancestor`.
    pub fn is_descendant_of(&self, ancestor: &Arc<UserNamespace>) -> bool {
        if self.id == ancestor.id {
            return true;
        }
        let mut cur = self.parent.clone();
        while let Some(node) = cur {
            if node.id == ancestor.id {
                return true;
            }
            cur = node.parent.clone();
        }
        false
    }
}

// ------------------------------------------------------------------ NsProxy

/// Per-task namespace bundle (`struct nsproxy` + `pid`/`user` refs).
/// Mount namespace continues to live on `Task::mount_ns`.
#[derive(Clone)]
pub struct NsProxy {
    pub uts: Arc<UtsNamespace>,
    pub ipc: Arc<IpcNamespace>,
    pub net: Arc<NetNamespace>,
    pub pid: Arc<PidNamespace>,
    pub pid_for_children: Arc<PidNamespace>,
    pub user: Arc<UserNamespace>,
    pub cgroup_ns_id: u64,
}

static INIT_NS_PROXY: SpinLock<Option<Arc<NsProxy>>> = SpinLock::new(None);

/// Return the initial kernel namespace proxy shared by boot and kernel tasks.
pub fn init_ns_proxy() -> Arc<NsProxy> {
    let mut guard = INIT_NS_PROXY.lock();
    if let Some(proxy) = guard.as_ref() {
        return proxy.clone();
    }
    let pid = init_pid_ns();
    let proxy = Arc::new(NsProxy {
        uts: init_uts_ns(),
        ipc: init_ipc_ns(),
        net: init_net_ns(),
        pid: pid.clone(),
        pid_for_children: pid,
        user: init_user_ns(),
        cgroup_ns_id: PROC_CGROUP_INIT_INO,
    });
    *guard = Some(proxy.clone());
    proxy
}

/// Return the current task's `NsProxy`, falling back to `init_ns_proxy()`.
pub fn current_ns_proxy() -> Arc<NsProxy> {
    current()
        .map(|task| task.ns_proxy())
        .unwrap_or_else(init_ns_proxy)
}

// ------------------------------------------------------------------ /proc/<pid>/ns/*

/// Namespace target carried by a `/proc/<pid>/ns/*` inode and open handle.
#[derive(Clone)]
pub enum NsTarget {
    Mnt(crate::vfs::SharedMountNamespace),
    Uts(Arc<UtsNamespace>),
    Ipc(Arc<IpcNamespace>),
    Net(Arc<NetNamespace>),
    Pid(Arc<PidNamespace>),
    PidForChildren(Arc<PidNamespace>),
    User(Arc<UserNamespace>),
    Cgroup(u64),
}

/// Canonical `/proc/<pid>/ns/` directory entries.
pub const NS_DIR_NAMES: &[&str] = &[
    "cgroup",
    "ipc",
    "mnt",
    "net",
    "pid",
    "pid_for_children",
    "user",
    "uts",
];

/// Inode representing `/proc/<pid>/ns/{mnt,pid,pid_for_children,net,uts,ipc,user,cgroup}`.
///
/// Before `open()`, reports `InodeKind::Symlink` with `readlink()` returning
/// `"<type>:[<inum>]"`. Once opened, returns an `opened = true` handle whose
/// `Any` concrete type is still `NsFileInode` so `setns(2)` can downcast it.
pub struct NsFileInode {
    target: NsTarget,
    opened: bool,
    /// The process in whose directory the link is.
    task: Option<super::TaskWeak>,
}

impl NsFileInode {
    pub fn new(target: NsTarget) -> Arc<Self> {
        Arc::new(Self {
            target,
            opened: false,
            task: None,
        })
    }

    /// Only those who may inspect a process learn about its namespaces.
    fn check_owner(&self) -> Result<(), VfsError> {
        let Some(task) = &self.task else {
            return Ok(());
        };
        let task = task.upgrade().ok_or(VfsError::NotFound)?;
        if crate::vfs::permission::may_inspect(&task) {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }

    /// Construct the `/proc/<pid>/ns/<name>` inode for `task`.
    pub fn for_task(task: &TaskRef, name: &str) -> Result<Arc<Self>, VfsError> {
        let proxy = task.ns_proxy();
        let target = match name {
            "mnt" => NsTarget::Mnt(task.mount_namespace()),
            "uts" => NsTarget::Uts(proxy.uts.clone()),
            "ipc" => NsTarget::Ipc(proxy.ipc.clone()),
            "net" => NsTarget::Net(proxy.net.clone()),
            "pid" => NsTarget::Pid(proxy.pid.clone()),
            "pid_for_children" => NsTarget::PidForChildren(proxy.pid_for_children.clone()),
            "user" => NsTarget::User(proxy.user.clone()),
            "cgroup" => NsTarget::Cgroup(proxy.cgroup_ns_id),
            _ => return Err(VfsError::NotFound),
        };
        Ok(Arc::new(Self {
            target,
            opened: false,
            task: Some(task.downgrade()),
        }))
    }

    pub fn target(&self) -> &NsTarget {
        &self.target
    }

    pub fn kind_name(&self) -> &'static str {
        match &self.target {
            NsTarget::Mnt(_) => "mnt",
            NsTarget::Uts(_) => "uts",
            NsTarget::Ipc(_) => "ipc",
            NsTarget::Net(_) => "net",
            NsTarget::Pid(_) | NsTarget::PidForChildren(_) => "pid",
            NsTarget::User(_) => "user",
            NsTarget::Cgroup(_) => "cgroup",
        }
    }

    pub fn nstype_bit(&self) -> u64 {
        match &self.target {
            NsTarget::Mnt(_) => CLONE_NEWNS,
            NsTarget::Uts(_) => CLONE_NEWUTS,
            NsTarget::Ipc(_) => CLONE_NEWIPC,
            NsTarget::Net(_) => CLONE_NEWNET,
            NsTarget::Pid(_) | NsTarget::PidForChildren(_) => CLONE_NEWPID,
            NsTarget::User(_) => CLONE_NEWUSER,
            NsTarget::Cgroup(_) => CLONE_NEWCGROUP,
        }
    }

    pub fn inum(&self) -> u64 {
        match &self.target {
            NsTarget::Mnt(mnt) => mnt_ns_inum(mnt.read().id),
            NsTarget::Uts(uts) => uts.inum,
            NsTarget::Ipc(ipc) => ipc.inum,
            NsTarget::Net(net) => net.inum,
            NsTarget::Pid(pid) | NsTarget::PidForChildren(pid) => pid.inum,
            NsTarget::User(user) => user.inum,
            NsTarget::Cgroup(id) => *id,
        }
    }
}

impl Inode for NsFileInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let (kind, mode) = if self.opened {
            (InodeKind::Regular, 0o444)
        } else {
            (InodeKind::Symlink, 0o777)
        };
        Ok(Stat::simple(self.inum(), kind, mode, 0))
    }

    fn open(&self, _flags: u32) -> Result<Option<Arc<dyn Inode>>, VfsError> {
        Ok(Some(Arc::new(Self {
            target: self.target.clone(),
            opened: true,
            task: None,
        })))
    }

    fn magic_target(&self) -> Result<Option<(Arc<dyn Inode>, String)>, VfsError> {
        if self.opened {
            return Ok(None);
        }
        self.check_owner()?;
        Ok(Some((
            Arc::new(Self {
                target: self.target.clone(),
                opened: true,
                task: None,
            }),
            self.readlink()?,
        )))
    }

    fn ioctl(&self, cmd: u64, _arg: u64) -> Result<u64, VfsError> {
        match cmd {
            0xb703 => Ok(self.nstype_bit()), // NS_GET_NSTYPE
            _ => Err(VfsError::NotATty),
        }
    }

    fn readlink(&self) -> Result<String, VfsError> {
        self.check_owner()?;
        Ok(format!("{}:[{}]", self.kind_name(), self.inum()))
    }
}

// ------------------------------------------------------------------ /proc/<pid>/{uid_map,gid_map,setgroups}

#[derive(Clone, Copy)]
enum UserNsFileKind {
    UidMap,
    GidMap,
    Setgroups,
}

struct UserNsMapInode {
    ino: u64,
    /// Of the process in whose directory the file is.
    owner: (u32, u32),
    user_ns: Arc<UserNamespace>,
    kind: UserNsFileKind,
    opener: Opener,
}

/// What whoever opened the file could do then. A program must not be tricked
/// into writing a map that its caller has no right to.
struct Opener {
    user_ns: Arc<UserNamespace>,
    euid: u32,
    egid: u32,
    /// `CAP_SYS_ADMIN` over the namespace.
    admin: bool,
    /// `CAP_SETUID` or `CAP_SETGID` over its parent.
    set_ids: bool,
}

impl UserNsMapInode {
    fn new(user_ns: Arc<UserNamespace>, owner: (u32, u32), kind: UserNsFileKind) -> Arc<Self> {
        let creds = current().map(|task| task.credentials()).unwrap_or_default();
        let opener = Opener {
            user_ns: current_ns_proxy().user.clone(),
            euid: creds.euid,
            egid: creds.egid,
            admin: cap::ns_capable(&user_ns, CAP_SYS_ADMIN),
            set_ids: Self::may_set_ids(&user_ns, kind),
        };
        Arc::new(Self {
            ino: tree::ino(),
            owner,
            user_ns,
            kind,
            opener,
        })
    }

    fn may_set_ids(user_ns: &UserNamespace, kind: UserNsFileKind) -> bool {
        let cap = match kind {
            UserNsFileKind::UidMap => cap::CAP_SETUID,
            _ => cap::CAP_SETGID,
        };
        user_ns
            .parent
            .as_ref()
            .is_some_and(|parent| cap::ns_capable(parent, cap))
    }

    /// Linux `map_write` and `new_idmap_permitted`.
    fn may_map(&self, extents: &[IdMapExtent]) -> Result<(), VfsError> {
        let parent = self.user_ns.parent.as_ref().ok_or(VfsError::NotPermitted)?;
        let opener = &self.opener;
        if ![self.user_ns.id, parent.id].contains(&opener.user_ns.id) || !opener.admin {
            return Err(VfsError::NotPermitted);
        }
        // Everyone may map what they already are.
        if let [only] = extents
            && only.count == 1
            && self.user_ns.owner_uid == opener.euid
        {
            let own = match self.kind {
                UserNsFileKind::UidMap => {
                    parent.map_uid_to_host(only.outside_id) == Some(opener.euid)
                }
                _ => {
                    !self.user_ns.setgroups_allowed()
                        && parent.map_gid_to_host(only.outside_id) == Some(opener.egid)
                }
            };
            if own {
                return Ok(());
            }
        }
        if opener.set_ids && Self::may_set_ids(&self.user_ns, self.kind) {
            Ok(())
        } else {
            Err(VfsError::NotPermitted)
        }
    }
}

impl Inode for UserNsMapInode {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut stat = Stat::simple(self.ino, InodeKind::Regular, 0o644, 0);
        (stat.uid, stat.gid) = self.owner;
        Ok(stat)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        let content = match self.kind {
            UserNsFileKind::UidMap => self.user_ns.format_uid_map(&self.opener.user_ns),
            UserNsFileKind::GidMap => self.user_ns.format_gid_map(&self.opener.user_ns),
            UserNsFileKind::Setgroups => String::from(self.user_ns.format_setgroups()),
        };
        Ok(tree::read_slice(content.as_bytes(), offset, buf))
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        if offset != 0 || buf.len() > 4096 {
            return Err(VfsError::InvalidArgument);
        }
        let text = core::str::from_utf8(buf).map_err(|_| VfsError::InvalidArgument)?;
        match self.kind {
            UserNsFileKind::UidMap => {
                self.may_map(&UserNamespace::parse_id_map(text)?)?;
                self.user_ns.write_uid_map(text)?;
            }
            UserNsFileKind::GidMap => {
                self.may_map(&UserNamespace::parse_id_map(text)?)?;
                self.user_ns.write_gid_map(text)?;
            }
            UserNsFileKind::Setgroups if !self.opener.admin => {
                return Err(VfsError::PermissionDenied);
            }
            UserNsFileKind::Setgroups => self.user_ns.write_setgroups(text)?,
        }
        Ok(buf.len())
    }

    fn truncate(&self, _size: u64) -> Result<(), VfsError> {
        Ok(())
    }
}

/// Build a `/proc/<pid>/uid_map` inode bound to `user_ns`.
pub fn uid_map_inode(user_ns: Arc<UserNamespace>, owner: (u32, u32)) -> Arc<dyn Inode> {
    UserNsMapInode::new(user_ns, owner, UserNsFileKind::UidMap)
}

/// Build a `/proc/<pid>/gid_map` inode bound to `user_ns`.
pub fn gid_map_inode(user_ns: Arc<UserNamespace>, owner: (u32, u32)) -> Arc<dyn Inode> {
    UserNsMapInode::new(user_ns, owner, UserNsFileKind::GidMap)
}

/// Build a `/proc/<pid>/setgroups` inode bound to `user_ns`.
pub fn setgroups_inode(user_ns: Arc<UserNamespace>, owner: (u32, u32)) -> Arc<dyn Inode> {
    UserNsMapInode::new(user_ns, owner, UserNsFileKind::Setgroups)
}

// ------------------------------------------------------------------ unshare & clone & setns

/// Validate and apply a namespace switch from `ns_inode` onto `proxy` (and
/// optional `mnt_ns` out-slot). Pure core logic shared by `setns(2)` and tests.
pub fn setns_on_proxy(
    proxy: &mut NsProxy,
    mnt_ns: Option<&mut crate::vfs::SharedMountNamespace>,
    ns_inode: &NsFileInode,
    nstype: u64,
) -> Result<(), VfsError> {
    if nstype != 0 {
        if nstype & !CLONE_NEW_ALL != 0 || !nstype.is_power_of_two() {
            return Err(VfsError::InvalidArgument);
        }
        if nstype != ns_inode.nstype_bit() {
            return Err(VfsError::InvalidArgument);
        }
    }
    match ns_inode.target() {
        NsTarget::Mnt(target) => {
            if let Some(slot) = mnt_ns {
                *slot = target.clone();
            }
        }
        NsTarget::Uts(target) => proxy.uts = target.clone(),
        NsTarget::Ipc(target) => proxy.ipc = target.clone(),
        NsTarget::Net(target) => proxy.net = target.clone(),
        // Linux setns(2) on a PID namespace switches `pid_for_children` only.
        NsTarget::Pid(target) | NsTarget::PidForChildren(target) => {
            if !proxy.pid.contains(target) {
                return Err(VfsError::InvalidArgument);
            }
            proxy.pid_for_children = target.clone();
        }
        NsTarget::User(target) => proxy.user = target.clone(),
        NsTarget::Cgroup(id) => proxy.cgroup_ns_id = *id,
    }
    Ok(())
}

/// Whether the current task holds `cap` over its network namespace.
pub fn current_net_capable(cap: u32) -> bool {
    cap::ns_capable(&current_ns_proxy().net.user_ns, cap)
}

/// Linux `setns(2)`: reassociate the calling thread with the namespace
/// referred to by file descriptor `fd` (opened from `/proc/<pid>/ns/*`).
pub fn setns(fd: i32, nstype: i32) -> i64 {
    if fd < 0 {
        return -abi::EBADF;
    }
    if nstype < 0 {
        return -abi::EINVAL;
    }
    let nstype_u64 = nstype as u64;
    if nstype_u64 != 0 && (nstype_u64 & !CLONE_NEW_ALL != 0 || !nstype_u64.is_power_of_two()) {
        return -abi::EINVAL;
    }

    let Some(task) = current() else {
        return -abi::ESRCH;
    };

    let inode = {
        let table = vfs::current_fd_table();
        let guard = table.read();
        match guard.get(fd as usize) {
            Some(entry) => entry.file.inode.clone(),
            None => return -abi::EBADF,
        }
    };

    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    let ns_inode = match any.downcast::<NsFileInode>() {
        Ok(ns) => ns,
        Err(_) => return -abi::EINVAL,
    };

    if nstype_u64 != 0 && nstype_u64 != ns_inode.nstype_bit() {
        return -abi::EINVAL;
    }

    // Linux `ns->ops->install`: over the namespace, and over one's own unless
    // that is what changes.
    let over = |user_ns: &UserNamespace| cap::ns_capable(user_ns, CAP_SYS_ADMIN);
    let allowed = match ns_inode.target() {
        NsTarget::User(target) => {
            // `userns_install`: not again the own one, and only for a process
            // whose threads agree about it.
            if target.id == task.ns_proxy().user.id || shares_process(&task) {
                return -abi::EINVAL;
            }
            over(target)
        }
        target => {
            cap::current_ns_capable(CAP_SYS_ADMIN)
                && match target {
                    NsTarget::Mnt(target) => {
                        let user_ns = target.read().user_ns.clone();
                        over(&user_ns)
                    }
                    NsTarget::Uts(target) => over(&target.user_ns),
                    NsTarget::Net(target) => over(&target.user_ns),
                    _ => cap::current_capable(CAP_SYS_ADMIN),
                }
        }
    };
    if !allowed {
        return -abi::EPERM;
    }

    let mut next_proxy = (*task.ns_proxy()).clone();
    let mut next_mnt = task.mount_namespace();
    if let Err(err) = setns_on_proxy(&mut next_proxy, Some(&mut next_mnt), &ns_inode, nstype_u64) {
        return err.to_errno();
    }

    if matches!(ns_inode.target(), NsTarget::Mnt(_)) {
        task.set_mount_namespace(next_mnt);
    } else {
        task.enter_namespaces(
            Arc::new(next_proxy),
            matches!(ns_inode.target(), NsTarget::User(_)),
        );
    }
    0
}

/// Whether other threads, or another process through `CLONE_FS`, share state
/// that a change of user namespace would affect.
pub fn shares_process(task: &TaskRef) -> bool {
    super::tasks_in_group(task.stats().tgid).len() > 1 || Arc::strong_count(&task.fs()) > 2
}

/// Clone namespaces requested by `flags` for `unshare(2)`.
///
/// Supports `CLONE_NEWUTS`, `CLONE_NEWIPC`, `CLONE_NEWNET`, `CLONE_NEWPID`,
/// `CLONE_NEWUSER`, `CLONE_NEWCGROUP` (and ignores `CLONE_NEWNS`, which the
/// caller handles via `vfs::copy_mount_namespace`).
pub fn unshare_namespaces(flags: u64) -> Result<NsProxy, VfsError> {
    if flags & !CLONE_NEW_ALL != 0 {
        return Err(VfsError::InvalidArgument);
    }
    let creating_user = flags & CLONE_NEWUSER != 0;
    if !creating_user && flags != 0 && !cap::current_ns_capable(CAP_SYS_ADMIN) {
        return Err(VfsError::NotPermitted);
    }

    let (base, owner_uid, owner_gid) = match current() {
        Some(task) => {
            let creds = task.credentials();
            ((*task.ns_proxy()).clone(), creds.euid, creds.egid)
        }
        None => ((*init_ns_proxy()).clone(), 0, 0),
    };

    let mut next = base;
    if creating_user {
        next.user = UserNamespace::new_child(next.user.clone(), owner_uid, owner_gid)?;
    }
    if flags & CLONE_NEWUTS != 0 {
        next.uts = next.uts.clone_ns(next.user.clone());
    }
    if flags & CLONE_NEWIPC != 0 {
        next.ipc = IpcNamespace::new_isolated();
    }
    if flags & CLONE_NEWNET != 0 {
        next.net = NetNamespace::new_isolated(next.user.clone());
    }
    if flags & CLONE_NEWPID != 0 {
        // unshare(CLONE_NEWPID) affects future children, not the caller's own PID.
        if next.pid.id != next.pid_for_children.id {
            return Err(VfsError::InvalidArgument);
        }
        next.pid_for_children = PidNamespace::new_child(next.pid_for_children.clone())?;
    }
    if flags & CLONE_NEWCGROUP != 0 {
        next.cgroup_ns_id = alloc_inum();
    }
    Ok(next)
}

/// Build the child's `NsProxy` during `clone(2)` / `clone3(2)`.
/// Unlike `unshare`, a `CLONE_NEWPID` child enters the new PID namespace directly
/// (and if the parent already unshared/setns'd `pid_for_children`, the child
/// enters `parent.pid_for_children`).
pub fn clone_namespaces(
    parent: &NsProxy,
    flags: u64,
    owner_uid: u32,
    owner_gid: u32,
) -> Result<NsProxy, VfsError> {
    let ns_flags = flags & CLONE_NEW_ALL;
    let creating_user = ns_flags & CLONE_NEWUSER != 0;
    if !creating_user && ns_flags != 0 && !cap::current_ns_capable(CAP_SYS_ADMIN) {
        return Err(VfsError::NotPermitted);
    }

    let mut child = parent.clone();
    // Child enters parent's pid_for_children by default.
    child.pid = parent.pid_for_children.clone();
    child.pid_for_children = parent.pid_for_children.clone();

    if creating_user {
        child.user = UserNamespace::new_child(child.user.clone(), owner_uid, owner_gid)?;
    }
    if ns_flags & CLONE_NEWUTS != 0 {
        child.uts = child.uts.clone_ns(child.user.clone());
    }
    if ns_flags & CLONE_NEWIPC != 0 {
        child.ipc = IpcNamespace::new_isolated();
    }
    if ns_flags & CLONE_NEWNET != 0 {
        child.net = NetNamespace::new_isolated(child.user.clone());
    }
    if ns_flags & CLONE_NEWPID != 0 {
        if parent.pid.id != parent.pid_for_children.id {
            return Err(VfsError::InvalidArgument);
        }
        let new_pid = PidNamespace::new_child(child.pid.clone())?;
        child.pid = new_pid.clone();
        child.pid_for_children = new_pid;
    }
    if ns_flags & CLONE_NEWCGROUP != 0 {
        child.cgroup_ns_id = alloc_inum();
    }
    Ok(child)
}

// ------------------------------------------------------------------ Self-test

pub fn self_test() {
    // 1. UTS namespace isolation.
    let root_uts = init_uts_ns();
    let orig_host = root_uts.nodename();
    let child_uts = root_uts.clone_ns(init_user_ns());
    assert_ne!(child_uts.id, root_uts.id);
    assert_ne!(child_uts.inum, root_uts.inum);
    assert_eq!(child_uts.nodename(), orig_host);
    child_uts
        .set_nodename(b"container-uts")
        .expect("child uts set_nodename");
    child_uts
        .set_domainname(b"sandbox.local")
        .expect("child uts set_domainname");
    assert_eq!(child_uts.nodename(), "container-uts");
    assert_eq!(child_uts.domainname(), "sandbox.local");
    assert_eq!(root_uts.nodename(), orig_host);
    let uts_struct = child_uts.utsname();
    assert_eq!(&uts_struct.nodename[..13], b"container-uts");
    assert_eq!(&uts_struct.domainname[..13], b"sandbox.local");

    // 2. IPC & NET namespace isolation.
    let root_ipc = init_ipc_ns();
    let child_ipc = IpcNamespace::new_isolated();
    assert_ne!(child_ipc.id, root_ipc.id);
    child_ipc
        .register_shm(0x1234, 77)
        .expect("child ipc register_shm");
    assert_eq!(child_ipc.lookup_shm(0x1234), Some(77));
    assert_eq!(root_ipc.lookup_shm(0x1234), None);

    let root_net = init_net_ns();
    #[cfg(feature = "boot-self-test")]
    crate::net::interface::test_namespace();
    assert_eq!(root_net.id, 1);
    let child_net = NetNamespace::new_isolated(init_user_ns());
    assert_ne!(child_net.id, 1);
    child_net.set_ipv4_forwarding(true);
    assert!(child_net.ipv4_forwarding());
    assert!(!root_net.ipv4_forwarding());
    child_net.attach_device(42);
    assert!(child_net.has_device(42));
    assert!(child_net.owns_device(child_net.id));
    assert!(!child_net.owns_device(root_net.id));
    child_net.detach_device(42);
    assert!(!child_net.has_device(42));

    // 3. PID namespace vpid=1 mapping and PID 1 reaper semantics.
    let root_pid = init_pid_ns();
    let child_pid = PidNamespace::new_child(root_pid.clone()).expect("child pid ns");
    assert_eq!(child_pid.level, 1);
    let nested = PidNamespace::new_child(child_pid.clone()).unwrap();
    let v1 = child_pid.try_allocate_vpid(500).unwrap();
    let v2 = child_pid.try_allocate_vpid(501).unwrap();
    assert_eq!(nested.register_hierarchy(502).unwrap(), 1);
    assert_eq!(root_pid.numbers(&nested, 502), "502\t3\t1");
    assert_eq!(nested.nr(500), 0);
    nested.unregister(502);
    assert!(nested.register_hierarchy(503).is_err());
    assert_eq!(v1, 1);
    assert_eq!(v2, 2);
    assert_eq!(child_pid.init_global_tid(), 500);
    assert!(child_pid.is_init_process(500));
    assert!(!child_pid.is_init_process(501));
    assert_eq!(child_pid.global_to_vpid(500), Some(1));
    assert_eq!(child_pid.global_to_vpid(501), Some(2));
    assert_eq!(child_pid.vpid_to_global(1), Some(500));
    assert_eq!(child_pid.vpid_to_global(2), Some(501));
    assert_eq!(child_pid.reaper_for_exit(501), 500);
    let zapped = child_pid.mark_init_exited();
    assert!(child_pid.is_reaper_dead());
    assert_eq!(zapped, alloc::vec![501]);
    assert_eq!(child_pid.try_allocate_vpid(502), Err(VfsError::NoMemory));

    // 4. User namespace uid_map/gid_map translation, setgroups, and write-once.
    let root_user = init_user_ns();
    let child_user = UserNamespace::new_child(root_user, 1000, 1000).expect("child user ns");
    assert_eq!(child_user.map_uid_to_host(0), None);
    assert_eq!(child_user.map_uid_from_host(1000), OVERFLOW_UID);
    child_user
        .write_uid_map("0 1000 100\n")
        .expect("write uid_map");
    assert_eq!(child_user.map_uid_to_host(0), Some(1000));
    assert_eq!(child_user.map_uid_to_host(42), Some(1042));
    assert_eq!(child_user.map_uid_to_host(100), None);
    assert_eq!(child_user.map_uid_from_host(1000), 0);
    assert_eq!(child_user.map_uid_from_host(1042), 42);
    assert_eq!(child_user.map_uid_from_host(9999), OVERFLOW_UID);
    assert_eq!(
        child_user.write_uid_map("0 2000 10\n"),
        Err(VfsError::NotPermitted)
    );
    assert!(!child_user.format_uid_map(&child_user).is_empty());
    // A nested map reads differently from each namespace.
    let nested = UserNamespace::new_child(child_user.clone(), 1005, 1005);
    assert!(nested.is_err(), "no gid_map yet");
    assert!(!child_user.may_setgroups());

    child_user.write_setgroups("deny").expect("setgroups deny");
    assert!(!child_user.setgroups_allowed());
    assert_eq!(
        child_user.write_setgroups("allow"),
        Err(VfsError::NotPermitted)
    );
    child_user
        .write_gid_map("0 1000 50\n")
        .expect("write gid_map");
    assert_eq!(child_user.map_gid_to_host(7), Some(1007));
    assert_eq!(child_user.map_gid_from_host(1007), 7);
    assert_eq!(child_user.map_gid_from_host(5000), OVERFLOW_GID);
    assert_eq!(
        child_user.write_gid_map("0 2000 10\n"),
        Err(VfsError::NotPermitted)
    );

    let nested = UserNamespace::new_child(child_user.clone(), 1005, 1005).expect("nested");
    assert!(!nested.setgroups_allowed());
    assert_eq!(nested.write_setgroups("allow"), Err(VfsError::NotPermitted));
    nested.write_uid_map("0 5 1\n").expect("nested uid_map");
    assert_eq!(nested.map_uid_to_host(0), Some(1005));
    let seen = |viewer: &UserNamespace| {
        let map = nested.format_uid_map(viewer);
        map.split_whitespace().nth(1).map(String::from)
    };
    assert_eq!(seen(&nested).as_deref(), Some("5"));
    assert_eq!(seen(&child_user).as_deref(), Some("5"));
    assert_eq!(seen(&init_user_ns()).as_deref(), Some("1005"));

    // 5. NsFileInode readlink, open(), Any downcasting, and setns switching.
    let uts_link = NsFileInode::new(NsTarget::Uts(child_uts.clone()));
    assert_eq!(
        uts_link.readlink().expect("uts readlink"),
        format!("uts:[{}]", child_uts.inum)
    );
    assert_eq!(uts_link.metadata().expect("meta").kind, InodeKind::Symlink);
    let opened = uts_link
        .open(abi::O_RDONLY)
        .expect("ns open")
        .expect("opened handle");
    assert_eq!(
        opened.metadata().expect("opened meta").kind,
        InodeKind::Regular
    );
    let any: Arc<dyn core::any::Any + Send + Sync> = opened.clone();
    let ns_handle = any.downcast::<NsFileInode>().expect("downcast NsFileInode");

    let mut proxy = (*init_ns_proxy()).clone();
    assert_eq!(
        setns_on_proxy(&mut proxy, None, &ns_handle, CLONE_NEWNET),
        Err(VfsError::InvalidArgument)
    );
    setns_on_proxy(&mut proxy, None, &ns_handle, CLONE_NEWUTS).expect("setns uts");
    assert_eq!(proxy.uts.id, child_uts.id);
    assert_eq!(proxy.uts.nodename(), "container-uts");

    let pid_link = NsFileInode::new(NsTarget::Pid(child_pid.clone()));
    assert_eq!(
        pid_link.readlink().expect("pid readlink"),
        format!("pid:[{}]", child_pid.inum)
    );
    setns_on_proxy(&mut proxy, None, &pid_link, 0).expect("setns pid");
    assert_eq!(proxy.pid.id, root_pid.id);
    assert_eq!(proxy.pid_for_children.id, child_pid.id);

    // 6. unshare_namespaces & live setns(fd, nstype) when scheduler is active.
    let unshared = unshare_namespaces(
        CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWNET | CLONE_NEWPID | CLONE_NEWUSER,
    )
    .expect("unshare_namespaces");
    assert_ne!(unshared.uts.id, root_uts.id);
    assert_ne!(unshared.ipc.id, root_ipc.id);
    assert_ne!(unshared.net.id, root_net.id);
    assert_ne!(unshared.pid_for_children.id, root_pid.id);
    assert_ne!(unshared.user.id, init_user_ns().id);

    if let Some(task) = current() {
        let saved_proxy = task.ns_proxy();
        let entry = vfs::FdEntry {
            file: Arc::new(vfs::OpenFile::new(
                opened,
                String::from("/proc/self/ns/uts"),
                abi::O_RDONLY,
            )),
            cloexec: true,
        };
        let fd = vfs::fd::install(3, entry).expect("alloc ns fd");
        assert_eq!(setns(fd as i32, CLONE_NEWNET as i32), -abi::EINVAL);
        assert_eq!(setns(fd as i32, CLONE_NEWUTS as i32), 0);
        assert_eq!(task.ns_proxy().uts.id, child_uts.id);
        task.set_ns_proxy(saved_proxy);
        let _ = vfs::fd::close(fd);
    }
}

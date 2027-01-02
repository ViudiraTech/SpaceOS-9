//! Lifetime of Linux task IDs (including process-group and session references)
//! and the thread charges taken before a fork can publish its child.
use super::ns::{PidNamespace, UserNamespace};
use crate::{
    sync::SpinLock,
    vfs::{VfsError, procfs::IntControl},
};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};

pub(crate) static THREADS_MAX: IntControl =
    IntControl::new("threads-max", 0x3fffffff, 20, 0x3fffffff);
pub(super) fn init(stack_size: usize) {
    let bytes = crate::mm::pmm::stats().frames as u64 * crate::mm::pmm::PAGE_SIZE;
    THREADS_MAX.store((bytes / 8 / stack_size as u64).clamp(20, 0x3fffffff) as u32);
    DEFAULT_NPROC.store(THREADS_MAX.get() / 2, core::sync::atomic::Ordering::Relaxed);
}
static DEFAULT_NPROC: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub(crate) fn default_nproc() -> u64 {
    DEFAULT_NPROC
        .load(core::sync::atomic::Ordering::Relaxed)
        .into()
}
struct Counts {
    total: u32,
    users: BTreeMap<(u64, u32), u64>,
}
static COUNTS: SpinLock<Counts> = SpinLock::new(Counts {
    total: 0,
    users: BTreeMap::new(),
});
type Owners = Vec<(u64, u32)>;
fn owners(mut ns: &UserNamespace, mut uid: u32) -> Owners {
    let mut keys = Vec::new();
    loop {
        keys.push((ns.id, uid));
        let Some(parent) = ns.parent.as_deref() else {
            return keys;
        };
        uid = ns.owner_uid;
        ns = parent;
    }
}
impl Counts {
    fn remove(&mut self, keys: &Owners) {
        for key in keys {
            let n = self.users.get_mut(key).expect("charged task");
            *n -= 1;
            if *n == 0 {
                self.users.remove(key);
            }
        }
    }
}
pub(crate) struct ThreadCharge(Owners);
impl ThreadCharge {
    pub(super) fn new(keys: Owners, limit: u64) -> Result<Self, VfsError> {
        let mut c = COUNTS.lock();
        if c.total >= THREADS_MAX.get()
            || keys
                .iter()
                .any(|k| c.users.get(k).copied().unwrap_or(0) >= limit)
        {
            return Err(VfsError::WouldBlock);
        }
        c.total += 1;
        for key in &keys {
            *c.users.entry(*key).or_default() += 1;
        }
        Ok(Self(keys))
    }
    pub(super) fn transfer(&mut self, ns: &UserNamespace, uid: u32) {
        if self.0.is_empty() || self.0[0] == (ns.id, uid) {
            return;
        }
        let keys = owners(ns, uid);
        let mut c = COUNTS.lock();
        c.remove(&self.0);
        for key in &keys {
            *c.users.entry(*key).or_default() += 1;
        }
        self.0 = keys;
    }
}
impl Drop for ThreadCharge {
    fn drop(&mut self) {
        let mut c = COUNTS.lock();
        c.total -= 1;
        c.remove(&self.0);
    }
}

static IDS: SpinLock<BTreeMap<u64, Weak<Pid>>> = SpinLock::new(BTreeMap::new());
pub(crate) struct Pid {
    pub number: u64,
    namespace: Arc<PidNamespace>,
}
impl Drop for Pid {
    fn drop(&mut self) {
        let mut ids = IDS.lock();
        if self.namespace.level != 0 {
            self.namespace.unregister(self.number);
        }
        ids.remove(&self.number);
    }
}
pub(super) fn lookup(id: u64) -> Option<Arc<Pid>> {
    IDS.lock().get(&id)?.upgrade()
}
pub(crate) struct Reservation {
    pub id: Arc<Pid>,
    pub charge: ThreadCharge,
}
pub(crate) fn alloc_pid(
    ns: &super::ns::NsProxy,
    uid: u32,
    limit: u64,
) -> Result<Reservation, VfsError> {
    reserve(ns, owners(&ns.user, uid), limit, false)
}
pub(crate) fn init_process() -> Result<Reservation, VfsError> {
    let ns = super::ns::init_ns_proxy();
    reserve(&ns, owners(&ns.user, 0), u64::MAX, true)
}
pub(super) fn kernel_thread() -> Result<Reservation, VfsError> {
    reserve(&super::ns::init_ns_proxy(), Vec::new(), u64::MAX, false)
}
fn reserve(
    ns: &super::ns::NsProxy,
    keys: Owners,
    limit: u64,
    init: bool,
) -> Result<Reservation, VfsError> {
    let charge = ThreadCharge::new(keys, limit)?;
    let root = super::ns::init_pid_ns();
    let mut ids = IDS.lock();
    let number = if init {
        if ids.contains_key(&1) {
            return Err(VfsError::WouldBlock);
        }
        1
    } else {
        root.reserve_number(|id| ids.contains_key(&id))?
    };
    let id = Arc::new(Pid {
        number,
        namespace: ns.pid.clone(),
    });
    ids.insert(number, Arc::downgrade(&id));
    Ok(Reservation { id, charge })
}

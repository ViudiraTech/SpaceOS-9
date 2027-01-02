//! Optional class arbitration. Keep the existing intrusive tree as owner
//! across wake, affinity changes and migration. Never allocate under rq.
use super::*;
use crate::vfs::cgroup::{CgroupNode, is_cpu_throttled};

static GROUPS: AtomicBool = AtomicBool::new(false);
static RT: AtomicBool = AtomicBool::new(false);
static ORDER: AtomicU64 = AtomicU64::new(1);
pub(crate) const RR_NS: u64 = 100_000_000;
// Publish period and runtime atomically. Charging never needs a sysctl lock.
static BANDWIDTH: AtomicU64 = AtomicU64::new((1_000_000 << 32) | 950_000);
pub(crate) fn rt_bandwidth() -> (i32, i32) {
    let value = BANDWIDTH.load(Ordering::Acquire);
    ((value >> 32) as i32, value as i32)
}
pub(crate) fn set_rt_bandwidth(period: bool, value: i32) -> bool {
    BANDWIDTH
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            let p = if period { value } else { (old >> 32) as i32 };
            let r = if period { old as i32 } else { value };
            // Zero runtime would leave queued RT tasks with no way to run.
            if p <= 0 || r == 0 || r < -1 || r > p {
                return None;
            }
            Some(((p as u64) << 32) | u64::from(r as u32))
        })
        .is_ok()
}

pub(crate) fn groups_enabled() -> bool {
    GROUPS.load(Ordering::Relaxed)
}
pub(crate) fn rt_enabled() -> bool {
    RT.load(Ordering::Relaxed)
}
pub(super) fn configure(arg: &str) {
    match arg {
        "sched.groups=1" => GROUPS.store(true, Ordering::Relaxed),
        "sched.rt=1" => RT.store(true, Ordering::Relaxed),
        _ => {}
    }
}
impl Task {
    pub(crate) fn rotate_rt(&mut self) {
        self.rt_order = ORDER.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Budget {
    start: u64,
    used: u64,
    throttled: bool,
}

impl Budget {
    pub(super) fn charge(&mut self, now: u64, delta: u64) -> bool {
        let (period, runtime) = rt_bandwidth();
        let period = period as u64;
        let old = self.throttled;
        let elapsed = now.saturating_sub(self.start);
        if elapsed >= period {
            self.start = now - elapsed % period;
            self.used = delta.min(now - self.start);
        } else {
            self.used = self.used.saturating_add(delta);
        }
        self.throttled = runtime > 0 && runtime < period as i32 && self.used >= runtime as u64;
        old != self.throttled
    }
}

impl CpuQueue {
    pub(super) fn pick(&mut self) -> Option<Entity> {
        let groups = groups_enabled();
        if !groups && !rt_enabled() {
            return self.fair.pick_next();
        }
        let mut rt = None;
        let mut group: Option<Arc<CgroupNode>> = None;
        let mut filtered = false;
        let mut sum = 0i128;
        let mut weight = 0i128;
        let mut first = None;
        self.fair.ready.for_each(|n| {
            let t = n.value.lock();
            if t.rt_priority != 0 {
                filtered = true;
                if !self.budget.throttled {
                    let key = (99 - t.rt_priority, t.rt_order, n.key);
                    rt = Some(rt.map_or(key, |old| core::cmp::min(old, key)));
                }
                return;
            }
            if groups && is_cpu_throttled(&t.cgroup, self.clock_us) {
                filtered = true;
                return;
            }
            if let Some(g) = &group
                && groups
                && t.cgroup.id != g.id
            {
                filtered = true;
                if !t.cgroup.precedes(g) {
                    return;
                }
                sum = 0;
                weight = 0;
                first = None;
            }
            if first.is_none() {
                group = Some(t.cgroup.clone());
                first = Some(n.key);
            }
            sum += n.vruntime * i128::from(n.weight);
            weight += i128::from(n.weight);
        });
        if let Some((_, _, key)) = rt {
            return self.fair.ready.remove(key);
        }
        if groups && let Some(g) = &group {
            g.selected();
        }
        if !filtered {
            return self.fair.pick_next();
        }
        self.fair.complete_delayed();
        let g = group?;
        // Recompute V for the selected group only. A throttled task must
        // never make all its runnable neighbours ineligible.
        let mut key = None;
        self.fair.ready.for_each(|n| {
            if key.is_some() || n.vruntime * weight > sum {
                return;
            }
            let t = n.value.lock();
            if t.rt_priority == 0 && (!groups || t.cgroup.id == g.id) {
                key = Some(n.key);
            }
        });
        let mut node = self.fair.ready.remove(key.or(first)?)?;
        node.protected = true;
        Some(node)
    }

    pub(super) fn class_preempts(&self, incoming: &Node<TaskRef>) -> Option<bool> {
        if !groups_enabled() && !rt_enabled() {
            return None;
        }
        let (prio, group) = {
            let t = incoming.value.lock();
            (t.rt_priority, t.cgroup.clone())
        };
        let cur = self.fair_current()?;
        let t = cur.value.lock();
        if !self.budget.throttled && (prio != 0 || t.rt_priority != 0) {
            return Some(prio > t.rt_priority);
        }
        if prio != 0 {
            return Some(false);
        }
        if groups_enabled() && group.id != t.cgroup.id {
            return Some(!is_cpu_throttled(&group, self.clock_us) && group.precedes(&t.cgroup));
        }
        None
    }
}

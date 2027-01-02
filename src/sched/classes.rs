//! Per-CPU realtime lanes and hierarchical fair queues. All links and
//! group tickets are preallocated before taking the runqueue lock.
use super::*;
use crate::vfs::cgroup::{CgroupNode, is_cpu_throttled};

static GROUPS: AtomicBool = AtomicBool::new(false);
static RT: AtomicBool = AtomicBool::new(false);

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
        self.rt_tail = true;
    }
}

#[derive(Default)]
pub(super) struct Budget {
    start: u64,
    used: u64,
    occupied: u64,
    pub(super) throttled: bool,
}

impl Budget {
    pub(super) fn charge(&mut self, now: u64, delta: u64, occupied: u64) -> bool {
        let (period, runtime) = rt_bandwidth();
        let period = period as u64;
        // Occupancy includes IRQs only while ordinary tasks are waiting.
        // Keep actual CPU charges separate for usage and RR accounting.
        let old = self.throttled;
        let elapsed = now.saturating_sub(self.start);
        if elapsed >= period {
            self.start = now - elapsed % period;
            self.used = delta.min(now - self.start);
            self.occupied = occupied.min(now - self.start);
        } else {
            self.used = self.used.saturating_add(delta);
            self.occupied = self.occupied.saturating_add(occupied);
        }
        self.throttled = runtime > 0
            && runtime < period as i32
            && self.used.max(self.occupied) >= runtime as u64;
        old != self.throttled
    }
}

// The queue owns the head entity. Each queued task owns its successor.
// Links are touched only with the owning CPU queue held, never with two
// task guards at once. No allocation or task walk on push/pop.
#[derive(Default)]
struct Lane {
    head: Option<Entity>,
    tail: Option<TaskRef>,
}
pub(super) struct Realtime {
    lanes: Vec<Lane>,
    mask: u128,
    count: usize,
}
impl Realtime {
    pub(super) fn new() -> Self {
        Self {
            lanes: if rt_enabled() {
                (0..100).map(|_| Lane::default()).collect()
            } else {
                Vec::new()
            },
            mask: 0,
            count: 0,
        }
    }
    pub(super) fn highest(&self) -> usize {
        128 - self.mask.leading_zeros() as usize
    }
    fn push(&mut self, n: Entity, p: usize, tail: bool) {
        let q = &mut self.lanes[p];
        self.count += 1;
        self.mask |= 1 << (p - 1);
        if q.head.is_none() {
            q.tail = Some(n.value.clone());
            q.head = Some(n);
        } else if tail {
            let prev = q.tail.replace(n.value.clone()).unwrap();
            prev.lock().rt_next = Some(n);
        } else {
            n.value.lock().rt_next = q.head.take();
            q.head = Some(n);
        }
    }
    fn remove(&mut self, p: usize, prev: Option<TaskRef>) -> Entity {
        let q = &mut self.lanes[p];
        self.count -= 1;
        let n = if let Some(t) = &prev {
            t.lock().rt_next.take()
        } else {
            q.head.take()
        }
        .unwrap();
        let next = {
            let mut t = n.value.lock();
            t.rt_lane = 0;
            t.rt_next.take()
        };
        if next.is_none() {
            q.tail = prev.clone();
        }
        if let Some(t) = prev {
            t.lock().rt_next = next;
        } else {
            q.head = next;
        }
        if q.head.is_none() {
            self.mask &= !(1 << (p - 1));
        }
        n
    }
    fn take_if(
        &mut self,
        mut mask: u128,
        budget: &mut usize,
        test: &mut impl FnMut(&Node<TaskRef>) -> bool,
    ) -> Option<Entity> {
        while mask != 0 && *budget > 0 {
            let p = 128 - mask.leading_zeros() as usize;
            mask &= !(1 << (p - 1));
            let head = self.lanes[p].head.as_ref().unwrap();
            *budget -= 1;
            if test(head) {
                return Some(self.remove(p, None));
            }
            let mut prev = head.value.clone();
            while *budget > 0 {
                let guard = prev.lock();
                let Some(n) = &guard.rt_next else { break };
                *budget -= 1;
                if test(n) {
                    drop(guard);
                    return Some(self.remove(p, Some(prev)));
                }
                let next = n.value.clone();
                drop(guard);
                prev = next;
            }
        }
        None
    }
}

// A direct-task bucket (id 0) competes with child group entities. Each
// ticket lives either in its parent's timeline or in its owner's slot.
type Group = Arc<CgroupNode>;
type Ticket = Box<Node<Option<Group>>>;
struct Branch {
    key: rbtree::Key,
    free: Option<Ticket>,
}
impl Branch {
    fn new(id: u64) -> Self {
        Self {
            key: (0, id),
            free: Some(Node::new(id, None, 1024)),
        }
    }
    fn update(
        &mut self,
        q: &mut eevdf::RunQueue<Option<Group>>,
        owner: Option<&Group>,
        active: bool,
        delta: u64,
    ) {
        let linked = self.free.is_none();
        let mut n = self
            .free
            .take()
            .unwrap_or_else(|| q.ready.remove(self.key).unwrap());
        let weight = owner.map_or(1024, |g| (g.cpu_weight() * 1024 / 100).max(1));
        if n.weight != weight || n.remaining_ns == 0 {
            n.weight = weight;
            n.remainder = 0;
            n.slice_ns = eevdf::base_slice(cpu_count());
            eevdf::RunQueue::renew(&mut n);
        }
        if delta > 0 {
            eevdf::RunQueue::account(&mut n, delta);
        }
        if active {
            if !linked && n.vruntime < q.minimum {
                n.vruntime = q.minimum;
                eevdf::RunQueue::renew(&mut n);
            }
            n.value = owner.cloned();
            self.key = n.key;
            q.ready.insert(n);
            q.update_minimum(None);
        } else {
            n.value = None;
            self.free = Some(n);
        }
    }
}
pub(crate) struct GroupSlot {
    tasks: eevdf::RunQueue<TaskRef>,
    children: eevdf::RunQueue<Option<Group>>,
    direct: Branch,
    parent: Branch,
    index: Option<Ticket>,
    blocked: u64,
}
impl GroupSlot {
    pub(super) fn update_minimum(&mut self, n: &Node<TaskRef>) {
        self.tasks.update_minimum(Some(n));
    }
    pub(crate) fn new(id: u64) -> Self {
        Self {
            tasks: eevdf::RunQueue::new(),
            children: eevdf::RunQueue::new(),
            direct: Branch::new(0),
            parent: Branch::new(id),
            index: Some(Node::new(id, None, 1)),
            blocked: 0,
        }
    }
}
pub(super) struct Hierarchy {
    root: Group,
    leaves: RBTree<Option<Group>>,
    blocked: RBTree<Option<Group>>,
}
impl Hierarchy {
    pub(super) fn new() -> Self {
        Self {
            root: crate::vfs::cgroup::root_cgroup(),
            leaves: RBTree::new(),
            blocked: RBTree::new(),
        }
    }
    // Walk upwards iteratively. Locks are CPU-local and always child -> parent.
    pub(super) fn update(cpu: usize, leaf: &Group, delta: u64) {
        let mut child = leaf.clone();
        {
            let mut slot = child.runqueues[cpu].lock();
            let active = slot.tasks.ready.len() != 0 && slot.blocked == 0;
            let GroupSlot {
                direct, children, ..
            } = &mut *slot;
            direct.update(children, None, active, delta);
        }
        while let Some(parent) = child.parent() {
            {
                let mut slot = child.runqueues[cpu].lock();
                let active = slot.children.ready.len() != 0;
                slot.parent.update(
                    &mut parent.runqueues[cpu].lock().children,
                    Some(&child),
                    active,
                    delta,
                );
            }
            child = parent;
        }
    }
    fn index(&mut self, cpu: usize, g: &Group, until: u64) {
        let mut s = g.runqueues[cpu].lock();
        let mut n = if let Some(n) = s.index.take() {
            n
        } else if s.blocked != 0 {
            self.blocked.remove((s.blocked as i128, g.id)).unwrap()
        } else {
            self.leaves.remove((0, g.id)).unwrap()
        };
        s.blocked = 0;
        if s.tasks.ready.len() == 0 {
            n.value = None;
            s.index = Some(n);
        } else {
            n.value = Some(g.clone());
            n.key.0 = until as i128;
            s.blocked = until;
            if until == 0 {
                self.leaves.insert(n);
            } else {
                self.blocked.insert(n);
            }
        }
        drop(s);
        Self::update(cpu, g, 0);
    }
    fn select(&self, cpu: usize) -> Option<Group> {
        let mut g = self.root.clone();
        loop {
            let next = {
                let slot = g.runqueues[cpu].lock();
                let q = &slot.children;
                q.ready.eligible(q.virtual_time(None))?.value.clone()
            };
            if let Some(next) = next {
                g = next;
            } else {
                return Some(g);
            }
        }
    }
    fn pick(&mut self, cpu: usize, now: u64) -> Option<Entity> {
        while let Some(n) = self.blocked.first()
            && n.key.0 <= now as i128
        {
            let g = n.value.clone().unwrap();
            self.index(cpu, &g, 0);
        }
        loop {
            let g = self.select(cpu)?;
            let mut ancestor = Some(g.clone());
            let mut until = 0;
            while let Some(a) = ancestor {
                if let Some((0, end)) = a.quota_left(now) {
                    until = until.max(end);
                }
                ancestor = a.parent();
            }
            if until > now {
                self.index(cpu, &g, until);
                continue;
            }
            let mut slot = g.runqueues[cpu].lock();
            let n = slot
                .tasks
                .pick_next()
                .expect("active group has no eligible task");
            let empty = slot.tasks.ready.len() == 0;
            drop(slot);
            if empty {
                self.index(cpu, &g, 0);
            }
            return Some(n);
        }
    }
}

impl CpuQueue {
    fn local_current(&self, g: &Group) -> Option<&Node<TaskRef>> {
        self.fair_current().filter(|_| {
            self.running_rt == 0 && (!groups_enabled() || self.running_group.id == g.id)
        })
    }

    pub(super) fn enqueue(
        &mut self,
        mut n: Entity,
        place: bool,
        fresh: bool,
        adaptive: bool,
    ) -> bool {
        let queued_task = n.value.clone();
        let mut t = queued_task.lock();
        let p = t.rt_priority as usize;
        t.rt_lane = p;
        let tail = core::mem::take(&mut t.rt_tail);
        let normal = t.policy & !0x4000_0000 == 0;
        self.nr_ready += 1;
        self.ready_weight += u64::from(n.weight);
        let idle = self.fair_current().is_none();
        if p != 0 {
            drop(t);
            n.lag = 0;
            self.rt.push(n, p, tail || place);
            return !self.budget.throttled && (idle || p > self.running_rt);
        }
        // Dispatch can return a running RT task to the fair class. Its
        // previous virtual time no longer belongs to the current timeline.
        let place = place || (self.current.is_none() && self.running_rt != 0);
        if !groups_enabled() {
            let cur = self
                .current
                .as_deref_mut()
                .filter(|n| n.weight != 0 && self.running_rt == 0);
            if place {
                self.fair.place(&mut n, cur.as_deref(), fresh);
                if adaptive {
                    eevdf::RunQueue::wake_request(&mut n);
                }
            }
            let key = n.key;
            t.queue_key = key;
            drop(t);
            self.fair.ready.insert(n);
            return idle
                || (normal
                    && cur.is_some_and(|c| {
                        self.fair.preempts(self.fair.ready.get(key).unwrap(), c)
                    }));
        }
        let g = t.cgroup.clone();
        drop(t);
        let mut slot = g.runqueues[self.cpu].lock();
        let q = &mut slot.tasks;
        let same = self.running_group.id == g.id;
        let cur = self
            .current
            .as_deref_mut()
            .filter(|n| n.weight != 0 && same && self.running_rt == 0);
        if place {
            q.place(&mut n, cur.as_deref(), fresh);
            if adaptive {
                eevdf::RunQueue::wake_request(&mut n);
            }
        }
        let key = n.key;
        n.value.lock().queue_key = key;
        let first = q.ready.len() == 0;
        q.ready.insert(n);
        let preempt = normal && cur.is_some_and(|c| q.preempts(q.ready.get(key).unwrap(), c));
        drop(slot);
        if first {
            self.groups.index(self.cpu, &g, 0);
        }
        idle || (self.running_rt == 0
            && (preempt || (!same && normal && !is_cpu_throttled(&g, self.clock_us))))
    }

    fn uncount(&mut self, n: &Entity) {
        self.nr_ready -= 1;
        self.ready_weight -= u64::from(n.weight);
    }
    pub(super) fn pick(&mut self) -> Option<Entity> {
        let p = self.rt.highest();
        let n = if p != 0 && !self.budget.throttled {
            self.rt.remove(p, None)
        } else if groups_enabled() {
            self.groups.pick(self.cpu, self.clock_us)?
        } else {
            self.fair.pick_next()?
        };
        self.uncount(&n);
        Some(n)
    }
    fn take_fair(&mut self, g: Group, key: rbtree::Key) -> Option<Entity> {
        let mut slot = groups_enabled().then(|| g.runqueues[self.cpu].lock());
        let mut n = if let Some(s) = slot.as_mut() {
            s.tasks.ready.remove(key)?
        } else {
            self.fair.ready.remove(key)?
        };
        let q = slot.as_ref().map_or(&self.fair, |s| &s.tasks);
        q.save_lag(&mut n, self.local_current(&g));
        let empty = q.ready.len() == 0;
        drop(slot);
        if groups_enabled() && empty {
            self.groups.index(self.cpu, &g, 0);
        }
        self.uncount(&n);
        Some(n)
    }
    pub(super) fn detach_task(&mut self, t: &TaskRef) -> Option<Entity> {
        let (p, g, key) = {
            let guard = t.lock();
            (guard.rt_lane, guard.cgroup.clone(), guard.queue_key)
        };
        if p == 0 {
            return self.take_fair(g, key);
        }
        let mut budget = usize::MAX;
        let n = self
            .rt
            .take_if(1 << (p - 1), &mut budget, &mut |n| n.key.1 == t.tid())?;
        self.uncount(&n);
        Some(n)
    }
    pub(super) fn steal(
        &mut self,
        budget: &mut usize,
        allow_rt: bool,
        mut test: impl FnMut(&Node<TaskRef>) -> bool,
    ) -> Option<Entity> {
        if allow_rt && !self.budget.throttled {
            let mut mask = self.rt.mask;
            while mask != 0 && *budget != 0 {
                let p = 128 - mask.leading_zeros() as usize;
                mask &= !(1 << (p - 1));
                *budget -= 1;
                if test(self.rt.lanes[p].head.as_ref().unwrap()) {
                    let n = self.rt.remove(p, None);
                    self.uncount(&n);
                    return Some(n);
                }
            }
        }
        if !groups_enabled() {
            let key = self.fair.ready.find(budget, &mut test)?;
            return self.take_fair(self.groups.root.clone(), key);
        }
        let mut candidate = None;
        let mut limit = *budget;
        self.groups.leaves.find(&mut limit, &mut |leaf| {
            let g = leaf.value.as_ref().unwrap();
            if is_cpu_throttled(g, self.clock_us) {
                return false;
            }
            let s = g.runqueues[self.cpu].lock();
            candidate = s
                .tasks
                .ready
                .find(budget, &mut test)
                .map(|k| (g.clone(), k));
            candidate.is_some() || *budget == 0
        });
        let (g, key) = candidate?;
        self.take_fair(g, key)
    }
    pub(super) fn sleep_entity(&mut self, n: &mut Entity, t: &mut Task) {
        if self.running_rt != 0 {
            return;
        }
        if groups_enabled() {
            self.running_group.runqueues[self.cpu].lock().tasks.sleep(n);
            if n.shadow.is_none() {
                t.sleep_group = Some(self.running_group.clone());
            }
        } else {
            self.fair.sleep(n);
        }
    }
    pub(super) fn restore_sleep(&mut self, n: &mut Entity) {
        let g = n.value.lock().sleep_group.take();
        if let Some(g) = g {
            g.runqueues[self.cpu]
                .lock()
                .tasks
                .wake(n, self.local_current(&g));
        } else {
            self.fair.wake(
                n,
                self.current
                    .as_deref()
                    .filter(|n| n.weight != 0 && self.running_rt == 0),
            );
        }
    }
}

pub(super) fn move_group(task: &TaskRef, g: Group) {
    loop {
        let cpu = task.lock().on_cpu;
        let mut rq = scheduler().cpus[cpu].queue.lock();
        let state = {
            let t = task.lock();
            if t.on_cpu != cpu {
                continue;
            }
            t.state
        };
        rq.account();
        let queued = if state == TaskState::Ready {
            rq.detach_task(task)
        } else {
            None
        };
        {
            let mut t = task.lock();
            t.pressure_state(cpu, &g, state, rq.clock_us);
            t.cgroup = g.clone();
        }
        if let Some(n) = queued {
            rq.enqueue(n, true, false, false);
        }
        if state == TaskState::Running {
            if groups_enabled() && rq.running_rt == 0 && rq.running_group.id != g.id {
                // Current is outside the ready tree. Move its bounded lag,
                // not the absolute virtual time of the source group.
                let old = rq.running_group.clone();
                let n = rq
                    .current
                    .as_mut()
                    .expect("running task without a current entity");
                old.runqueues[cpu].lock().tasks.save_lag(n, None);
                g.runqueues[cpu].lock().tasks.place(n, None, false);
            }
            rq.running_group = g;
        }
        rq.publish();
        drop(rq);
        request_reschedule(cpu);
        return;
    }
}

impl CpuQueue {
    pub(super) fn fair_waiting(&self) -> bool {
        self.nr_ready > self.rt.count
    }
    pub(super) fn class_deadline(&self, now: u64) -> Option<u64> {
        let mut deadline = u64::MAX;
        if let Some(n) = self.groups.blocked.first() {
            deadline = n.key.0 as u64;
        }
        if self.running_rt != 0 || self.rt.mask != 0 {
            let (period, run) = rt_bandwidth();
            if run > 0 && run < period {
                let end = self.budget.start.saturating_add(period as u64);
                if self.budget.throttled {
                    deadline = deadline.min(end);
                } else if self.running_rt != 0 {
                    let left =
                        (run as u64).saturating_sub(self.budget.used.max(self.budget.occupied));
                    deadline = deadline.min(now.saturating_add(left).min(end));
                }
            }
            if self.running_rt != 0
                && self.rt.mask != 0
                && let Some(c) = self.fair_current()
            {
                let t = c.value.lock();
                if t.policy & !0x4000_0000 == 2 {
                    deadline = deadline.min(now + t.rr_left.div_ceil(1000));
                }
            }
        }
        if groups_enabled() && self.running_rt == 0 && self.fair_current().is_some() {
            let mut cur = Some(self.running_group.clone());
            while let Some(g) = cur {
                if let Some((left, end)) = g.quota_left(now) {
                    deadline = deadline.min(if left == 0 {
                        end
                    } else {
                        now.saturating_add(left)
                    });
                }
                cur = g.parent();
            }
        }
        (deadline != u64::MAX).then_some(deadline)
    }
    pub(super) fn release_due(&self, now: u64) -> bool {
        self.groups
            .blocked
            .first()
            .is_some_and(|n| n.key.0 <= now as i128)
    }
    pub(super) fn unthrottle(&mut self) {
        while let Some(n) = self.groups.blocked.first() {
            let g = n.value.clone().unwrap();
            self.groups.index(self.cpu, &g, 0);
        }
    }
}
pub(crate) fn bandwidth_changed() {
    let Some(s) = try_scheduler() else { return };
    for (cpu, c) in s.cpus.iter().enumerate() {
        if c.active.load(Ordering::Acquire) {
            if groups_enabled() {
                c.queue.lock().unthrottle();
            }
            request_reschedule(cpu);
        }
    }
}

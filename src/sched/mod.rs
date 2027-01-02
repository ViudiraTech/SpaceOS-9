/*
 *
 *       src/sched/mod.rs
 *       CPU-local preemptive scheduling and same-CPU switch lock handoff
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Lock order: ascending CPU runqueues -> park/timer tree -> task metadata.
//! Wakers detach under the wait/timer lock, release it, then lock the owning
//! runqueue. A switch transfers that runqueue lock to the incoming stack. Thus
//! no CPU can migrate, wake or free the outgoing task before its registers and
//! stack pointer are saved. No ordinary spinlock guard survives a switch.

pub mod cap;
mod classes;
pub(crate) use classes::{GroupSlot, bandwidth_changed};
pub(crate) use classes::{RR_NS, groups_enabled, rt_bandwidth, rt_enabled, set_rt_bandwidth};
mod eevdf;
mod idle;
mod lb_model;
mod loadbalance;
#[cfg(feature = "boot-self-test")]
mod model_tests;
pub mod ns;
mod pelt;
pub(crate) mod pressure;
mod rbtree;
mod trace;
pub(crate) use trace::snapshot as trace_snapshot;
#[cfg(feature = "boot-self-test")]
pub mod sched_test;
pub mod task;
mod wait;

use crate::{
    arch, boot, fpu, smp,
    sync::{Guard, SpinLock},
    time,
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{
    AtomicBool, AtomicIsize, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
pub use eevdf::{NICE_0_WEIGHT, nice_to_weight};
use rbtree::{Node, RBTree};
use task::Task;
pub(crate) mod resources;
pub(crate) use resources::alloc_pid;
pub use task::find as find_task;
pub use task::find_tgid;
pub use task::last_tid;
pub use task::{CpuMask, Credentials, TaskRef, TaskState, TaskStats, TaskWeak, comm_from_path};

/// Linux-visible `cpumask_size()`: one bit per possible CPU, rounded to words.
pub const fn cpu_mask_bytes() -> usize {
    smp::MAX_CPUS / 8
}
pub(crate) use task::{UserTaskSpec, has_children, take_zombie, zombies};
pub use wait::{Completion, WaitQueue, WaitQueueHead, WaitResult, WakeQueue};

type Entity = Box<Node<TaskRef>>;
// Boot-time controls for isolating wakeup policy from timer dispatch order.
static LOW_LATENCY: AtomicBool = AtomicBool::new(false);
static EARLY_TIMERS: AtomicBool = AtomicBool::new(true);
static WAKE_REQUEST: AtomicBool = AtomicBool::new(cfg!(feature = "eevdf-wake-request"));
static SCHEDULER: AtomicPtr<Scheduler> = AtomicPtr::new(core::ptr::null_mut());
/// Linux `current`: the task each CPU runs, published under that CPU's
/// runqueue lock whenever `CpuQueue::current` changes. The runqueue node keeps
/// the task alive while it is published, and only the owning CPU reads its
/// slot, with interrupts masked so no switch can intervene.
static CURRENT: [AtomicPtr<task::TaskLock>; smp::MAX_CPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; smp::MAX_CPUS];
static LOAD_AVG: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static LAST_LOAD_US: AtomicU64 = AtomicU64::new(0);

pub fn sync_accounting() {
    let Some(sched) = try_scheduler() else {
        return;
    };
    let flags = arch::irq_save();
    let cpu = smp::current_cpu();
    if sched.cpus[cpu].active.load(Ordering::Acquire) {
        sched.cpus[cpu].queue.lock().account();
    }
    arch::irq_restore(flags);
}

/// IRQ handlers run with interrupts masked and do not sleep. Sample the
/// running interval too, so an accounting tick inside the handler splits
/// time at the same instant as the runqueue clock.
// Encode either elapsed microseconds or (start - elapsed) with the high
// bit set. Readers on another CPU never combine halves of two samples.
const IN_IRQ: u64 = 1 << 63;
pub(crate) struct IrqTime(Option<(&'static Cpu, u64)>);
pub(crate) fn irq_enter() -> IrqTime {
    let cpu = try_scheduler()
        .and_then(|s| s.cpus.get(smp::current_cpu()))
        .filter(|c| c.active.load(Ordering::Acquire));
    if let Some(c) = cpu {
        let elapsed = c.irq_us.load(Ordering::Relaxed);
        if elapsed & IN_IRQ != 0 {
            return IrqTime(None);
        }
        c.irq_us.store(
            IN_IRQ | time::uptime_micros().saturating_sub(elapsed),
            Ordering::Release,
        );
    }
    IrqTime(cpu.map(|c| {
        (
            c,
            if crate::sync::TRACE_SPIN.load(Ordering::Relaxed) {
                time::uptime_micros()
            } else {
                0
            },
        )
    }))
}
impl Drop for IrqTime {
    fn drop(&mut self) {
        if let Some((c, start)) = self.0 {
            let now = time::uptime_micros();
            if start != 0 {
                c.irq_peak
                    .fetch_max(now.saturating_sub(start), Ordering::Relaxed);
            }
            let base = c.irq_us.load(Ordering::Relaxed) & !IN_IRQ;
            c.irq_us.store(now.saturating_sub(base), Ordering::Release);
        }
    }
}

/// The softirq workers can migrate or sleep. Tag the task, not the CPU.
pub(crate) struct SoftirqTime(Option<TaskRef>);
pub(crate) fn softirq_enter() -> SoftirqTime {
    let task = current();
    if let Some(t) = &task {
        sync_accounting();
        if core::mem::replace(&mut t.lock().in_softirq, true) {
            return SoftirqTime(None);
        }
    }
    SoftirqTime(task)
}
impl Drop for SoftirqTime {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            sync_accounting();
            t.lock().in_softirq = false;
        }
    }
}

pub fn cpu_time(cpu: usize) -> [u64; 7] {
    let Some(sched) = try_scheduler() else {
        return [0; 7];
    };
    if cpu >= sched.cpus.len() {
        return [0; 7];
    }
    if sched.cpus[cpu].active.load(Ordering::Acquire) {
        let flags = arch::irq_save();
        sched.cpus[cpu].queue.lock().account();
        arch::irq_restore(flags);
    }
    let c = &sched.cpus[cpu];
    [
        c.user_ns.load(Ordering::Relaxed),
        c.nice_ns.load(Ordering::Relaxed),
        c.system_ns.load(Ordering::Relaxed),
        c.idle_ns.load(Ordering::Relaxed),
        c.iowait_ns.load(Ordering::Relaxed),
        c.hardirq_ns.load(Ordering::Relaxed),
        c.softirq_ns.load(Ordering::Relaxed),
    ]
}
pub fn context_switches() -> u64 {
    let Some(sched) = try_scheduler() else {
        return 0;
    };
    sched
        .cpus
        .iter()
        .map(|c| c.context_switches.load(Ordering::Relaxed))
        .sum()
}
pub fn linux_loads() -> [u64; 3] {
    // The scheduler stores 11 fractional bits. Linux sysinfo uses 16.
    core::array::from_fn(|i| LOAD_AVG[i].load(Ordering::Relaxed) << 5)
}

pub fn loadavg() -> [(u64, u64); 3] {
    let mut out = [(0u64, 0u64); 3];
    for (i, slot) in out.iter_mut().enumerate() {
        let fixed = LOAD_AVG[i].load(Ordering::Relaxed);
        let int = fixed >> 11;
        let frac = ((fixed & 2047) * 100) >> 11;
        *slot = (int, frac);
    }
    out
}
static COMPLETED: AtomicU64 = AtomicU64::new(0);
static INIT_PID: AtomicU64 = AtomicU64::new(0);

/// PID 1 is only considered established once an init image has been started.
pub fn init_pid() -> u64 {
    INIT_PID.load(Ordering::Acquire)
}

pub fn set_init_pid(pid: u64) {
    INIT_PID.store(pid, Ordering::Release);
}

/// Linux `TIF_NEED_RESCHED` for the task running on a CPU.
const RESCHED: u32 = 1 << 0;
/// Linux `TIF_POLLING_NRFLAG`: the idle loop is watching `flags`, so setting
/// `RESCHED` is enough to wake the CPU. Clear whenever idle is not running.
const POLLING: u32 = 1 << 1;

struct Scheduler {
    asymmetric: AtomicBool,
    cpus: Vec<Cpu>,
}
#[repr(C, align(64))]
struct Cpu {
    queue: SpinLock<CpuQueue>,
    incoming: SpinLock<Option<Entity>>,
    pending_wakes: AtomicUsize,
    rt_ceiling: AtomicUsize,
    /// `RESCHED` and `POLLING`, combined so that a waker sets the former and
    /// learns the latter in one atomic step.
    flags: AtomicU32,
    /// Set once this CPU's idle task has entered its idle loop, which from
    /// then on reschedules by itself: interrupts return to it.
    idle_loop: AtomicBool,
    /// Identity of this CPU's idle task, compared with `CURRENT`.
    idle_task: *const task::TaskLock,
    active: AtomicBool,
    has_retired: AtomicBool,
    prev_saving: AtomicPtr<task::TaskLock>,
    defer_balance: AtomicBool,
    next_timer_us: AtomicU64,
    ticks: AtomicU64,
    load: AtomicU64,
    load_avg: AtomicU64,
    capacity: AtomicU64,
    util_avg: AtomicU64,
    runnable_avg: AtomicU64,
    runnable: AtomicUsize,
    last_balance: AtomicU64,
    active_balance: AtomicIsize,
    user_ns: AtomicU64,
    system_ns: AtomicU64,
    idle_ns: AtomicU64,
    nice_ns: AtomicU64,
    iowait_ns: AtomicU64,
    hardirq_ns: AtomicU64,
    softirq_ns: AtomicU64,
    irq_peak: AtomicU64,
    irq_us: AtomicU64,
    io_waiters: AtomicU64,

    context_switches: AtomicU64,
    siblings_words: [AtomicU64; 4],
    llc_words: [AtomicU64; 4],
    wake_affine_words: [AtomicU64; 4],
    domains: SpinLock<loadbalance::Domains>,
}
impl Cpu {
    #[inline]
    fn need_resched(&self) -> bool {
        self.flags.load(Ordering::Acquire) & RESCHED != 0
    }
    /// For the CPU itself; remote CPUs go through `request_reschedule`.
    #[inline]
    fn set_need_resched(&self) {
        self.flags.fetch_or(RESCHED, Ordering::AcqRel);
    }
}
struct CpuQueue {
    nr_ready: usize,
    ready_weight: u64,
    running_rt: usize,
    running_group: Arc<crate::vfs::cgroup::CgroupNode>,
    rt: classes::Realtime,
    groups: classes::Hierarchy,
    budget: classes::Budget,
    fair: eevdf::RunQueue<TaskRef>,
    timers: RBTree<TaskRef>,
    current: Option<Entity>,
    idle: Option<Entity>,
    retired: Option<Entity>,
    clock_us: u64,
    irq_accounted_us: u64,
    cpu: usize,
    cpu_util: pelt::LoadAvg,
    sum_load_avg: i64,
    sum_runnable_avg: i64,
    sum_util_avg: i64,
    estimated: u64,
    trace: trace::Trace,
}
impl CpuQueue {
    fn fair_current(&self) -> Option<&Node<TaskRef>> {
        self.current.as_deref().filter(|node| node.weight != 0)
    }
    fn apply_pelt_delta(&mut self, delta: pelt::LoadDelta) {
        self.sum_load_avg = (self.sum_load_avg + delta.load_avg).max(0);
        self.sum_runnable_avg = (self.sum_runnable_avg + delta.runnable_avg).max(0);
        self.sum_util_avg = (self.sum_util_avg + delta.util_avg).max(0);
    }
    fn subtract_node_pelt(&mut self, node: &Node<TaskRef>) {
        self.estimated -= u64::from(node.estimate.ewma);
        self.sum_load_avg = (self.sum_load_avg - node.pelt.load_avg as i64).max(0);
        self.sum_runnable_avg = (self.sum_runnable_avg - i64::from(node.pelt.runnable_avg)).max(0);
        self.sum_util_avg = (self.sum_util_avg - i64::from(node.pelt.util_avg)).max(0);
    }
    pub(super) fn detach_pelt(&mut self, node: &mut Entity, now_us: u64, runnable: bool) {
        let delta = node.pelt.update(now_us, node.weight, runnable, false);
        self.apply_pelt_delta(delta);
        self.subtract_node_pelt(node);
    }
    fn sync_empty_ready_pelt(&mut self) {
        if self.nr_ready == 0 {
            if let Some(cur) = self.fair_current() {
                let load_avg = cur.pelt.load_avg as i64;
                let runnable_avg = i64::from(cur.pelt.runnable_avg);
                let util_avg = i64::from(cur.pelt.util_avg);
                self.sum_load_avg = load_avg;
                self.sum_runnable_avg = runnable_avg;
                self.sum_util_avg = util_avg;
            } else {
                self.sum_load_avg = 0;
                self.sum_runnable_avg = 0;
                self.sum_util_avg = 0;
            }
        }
    }
    fn account(&mut self) -> bool {
        let cpu = &scheduler().cpus[self.cpu];
        let (now, total) = loop {
            let sample = cpu.irq_us.load(Ordering::Acquire);
            let now = time::uptime_micros();
            if sample == cpu.irq_us.load(Ordering::Acquire) {
                break (
                    now,
                    if sample & IN_IRQ == 0 {
                        sample
                    } else {
                        now.saturating_sub(sample & !IN_IRQ)
                    },
                );
            }
        };
        let wall = now.saturating_sub(self.clock_us);
        let irq = total.saturating_sub(self.irq_accounted_us).min(wall);
        self.irq_accounted_us += irq;
        cpu.hardirq_ns.fetch_add(irq * 1000, Ordering::Relaxed);
        let elapsed_us = wall - irq;
        let elapsed = elapsed_us.saturating_mul(1000);
        self.clock_us = now;
        let busy = self.fair_current().is_some();
        let _ = self.cpu_util.update(now, eevdf::NICE_0_WEIGHT, busy, busy);
        let mut rt = false;
        let mut expired = false;
        let mut delta = pelt::LoadDelta::default();
        if let Some(node) = self.current.as_mut() {
            if node.weight != 0 {
                rt = self.running_rt != 0;
                if !rt {
                    expired = elapsed >= node.remaining_ns;
                    eevdf::RunQueue::account(node, elapsed);
                    if groups_enabled() && elapsed > 0 {
                        classes::Hierarchy::update(self.cpu, &self.running_group, elapsed);
                        self.running_group.runqueues[self.cpu]
                            .lock()
                            .update_minimum(node);
                    }
                }
                delta = node.pelt.update(now, node.weight, true, true);
                node.estimate.changed |= delta.util_avg != 0;
                let mut task = node.value.lock();
                let is_user = task.address_space.is_some();
                let charge_user = is_user && !arch::in_kernel(self.cpu);
                task.runtime_ns = task.runtime_ns.saturating_add(elapsed);
                if charge_user {
                    task.user_ns = task.user_ns.saturating_add(elapsed);
                    (if task.nice > 0 {
                        &cpu.nice_ns
                    } else {
                        &cpu.user_ns
                    })
                    .fetch_add(elapsed, Ordering::Relaxed);
                } else {
                    task.system_ns = task.system_ns.saturating_add(elapsed);
                    (if task.in_softirq {
                        &cpu.softirq_ns
                    } else {
                        &cpu.system_ns
                    })
                    .fetch_add(elapsed, Ordering::Relaxed);
                }

                if rt {
                    expired = false;
                    if task.policy & !0x4000_0000 == 2 {
                        if elapsed >= task.rr_left {
                            task.rotate_rt();
                            task.rr_left = RR_NS;
                            expired = true;
                            if self.nr_ready > 0 {
                                cpu.set_need_resched();
                            }
                        } else {
                            task.rr_left -= elapsed;
                        }
                    }
                }
                crate::vfs::cgroup::charge_cpu(&task.cgroup, elapsed_us, now, charge_user, rt);
                if !rt
                    && groups_enabled()
                    && crate::vfs::cgroup::is_cpu_throttled(&task.cgroup, now)
                {
                    cpu.set_need_resched();
                }
            }
            if node.weight == 0 {
                (if cpu.io_waiters.load(Ordering::Acquire) != 0 {
                    &cpu.iowait_ns
                } else {
                    &cpu.idle_ns
                })
                .fetch_add(elapsed, Ordering::Relaxed);
            }
            node.last_run_us = now;
        }
        if rt_enabled()
            && self.budget.charge(
                now,
                if rt { elapsed_us } else { 0 },
                if rt && self.fair_waiting() { wall } else { 0 },
            )
            && (rt || self.nr_ready > 0)
        {
            cpu.set_need_resched();
        }
        self.apply_pelt_delta(delta);
        self.sync_empty_ready_pelt();
        let current = self.current.as_deref().filter(|n| n.weight != 0);
        if !groups_enabled() && !rt {
            self.fair.update_minimum(current);
        }
        expired
    }
    fn publish(&self) {
        let cpu = &scheduler().cpus[self.cpu];
        let inst_weight =
            self.ready_weight + self.fair_current().map_or(0, |n| u64::from(n.weight));
        if rt_enabled() {
            cpu.rt_ceiling.store(
                if self.budget.throttled {
                    100
                } else {
                    self.running_rt.max(self.rt.highest())
                },
                Ordering::Release,
            );
        }
        cpu.load.store(inst_weight, Ordering::Relaxed);
        cpu.load_avg
            .store(self.sum_load_avg.max(0) as u64, Ordering::Relaxed);
        cpu.runnable_avg
            .store(self.sum_runnable_avg.max(0) as u64, Ordering::Relaxed);
        let util = (self.sum_util_avg.clamp(0, 1024) as u64).max(u64::from(self.cpu_util.util_avg));
        cpu.util_avg
            .store(util.max(self.estimated.min(1024)), Ordering::Relaxed);
        cpu.runnable.store(
            self.nr_ready + usize::from(self.fair_current().is_some()),
            Ordering::Release,
        );
    }
    /// Queue a runnable entity. Returns whether it should preempt this CPU.
    fn admit(&mut self, mut entity: Entity, fresh: bool) -> bool {
        self.account();
        let adaptive = {
            let t = entity.value.lock();
            let slice = eevdf::requested_slice(cpu_count(), t.requested_ns);
            if entity.slice_ns != slice {
                entity.slice_ns = slice;
                entity.remaining_ns = 0;
            }
            let policy = t.policy & !0x4000_0000;
            let weight = if policy == 5 {
                3
            } else {
                nice_to_weight(t.nice)
            };
            if entity.weight != weight {
                entity.lag = entity.lag * i128::from(entity.weight) / i128::from(weight);
                entity.remainder = 0;
                entity.remaining_ns = 0;
                entity.weight = weight;
            }
            WAKE_REQUEST.load(Ordering::Relaxed)
                && !fresh
                && t.waking_us.is_some()
                && t.requested_ns == 0
                && policy == 0
        };
        if fresh {
            let used = self.sum_util_avg.clamp(0, 1024) as u32;
            entity.pelt.seed_new(
                entity.weight,
                self.clock_us,
                used,
                self.sum_load_avg.max(0) as u64,
            );
        } else {
            let _ = entity
                .pelt
                .update(self.clock_us, entity.weight, false, false);
        }
        self.estimated += u64::from(entity.estimate.ewma);
        self.sum_load_avg += entity.pelt.load_avg as i64;
        self.sum_runnable_avg += i64::from(entity.pelt.runnable_avg);
        self.sum_util_avg += i64::from(entity.pelt.util_avg);
        {
            let mut task = entity.value.lock();
            if task.on_cpu != self.cpu {
                self.trace.push(
                    self.clock_us,
                    "sched_migrate_task",
                    task.tid,
                    task.on_cpu as u64,
                );
            }
            if task.queued_us.is_none() {
                if task.rt_priority != 0 {
                    task.rotate_rt();
                }
                self.trace.push(
                    self.clock_us,
                    if fresh {
                        "sched_wakeup_new"
                    } else {
                        "sched_wakeup"
                    },
                    task.tid,
                    task.on_cpu as u64,
                );
            }
            if let Some(start) = task.io_start.take() {
                scheduler().cpus[task.on_cpu]
                    .io_waiters
                    .fetch_sub(1, Ordering::Release);
                task.io_delay_us += self.clock_us.saturating_sub(start);
            }
            task.queued_us.get_or_insert(self.clock_us);
            let group = task.cgroup.clone();
            task.pressure_state(self.cpu, &group, TaskState::Ready, self.clock_us);
            task.state = TaskState::Ready;
            task.on_cpu = self.cpu;
        }
        let preempt = self.enqueue(entity, true, fresh, adaptive);
        self.publish();
        preempt
    }
}
// SAFETY: `idle_task` is only compared, never dereferenced.
unsafe impl Send for Cpu {}
unsafe impl Sync for Cpu {}
fn try_scheduler() -> Option<&'static Scheduler> {
    let pointer = SCHEDULER.load(Ordering::Acquire);
    // SAFETY: init publishes a complete permanent Box exactly once.
    if pointer.is_null() {
        None
    } else {
        Some(unsafe { &*pointer })
    }
}
fn scheduler() -> &'static Scheduler {
    try_scheduler().expect("scheduler not initialized")
}

pub fn init(num_cpus: usize) {
    for arg in crate::boot::cmdline().split_ascii_whitespace() {
        match arg {
            "sched.low_latency=1" => LOW_LATENCY.store(true, Ordering::Relaxed),
            "sched.early_timers=0" => EARLY_TIMERS.store(false, Ordering::Relaxed),
            "sched.early_timers=1" => EARLY_TIMERS.store(true, Ordering::Relaxed),
            "sched.wake_request=0" => WAKE_REQUEST.store(false, Ordering::Relaxed),
            "sched.wake_request=1" => WAKE_REQUEST.store(true, Ordering::Relaxed),
            _ => classes::configure(arg),
        }
    }
    resources::init(task::STACK_SIZE);
    crate::mm::commit::init();
    assert!((1..=smp::MAX_CPUS).contains(&num_cpus));
    assert!(
        SCHEDULER.load(Ordering::Acquire).is_null(),
        "scheduler initialized twice"
    );
    assert!(
        time::counter_frequency().is_some(),
        "scheduler requires a monotonic clock"
    );
    let mut cpus = Vec::with_capacity(num_cpus);
    for cpu in 0..num_cpus {
        let task = Task::create(None, cpu, CpuMask::one(cpu)).expect("idle task allocation failed");
        let tid = task.lock().tid;
        let init_mask = CpuMask::one(cpu).words();
        let make_words = || {
            [
                AtomicU64::new(init_mask[0]),
                AtomicU64::new(init_mask[1]),
                AtomicU64::new(init_mask[2]),
                AtomicU64::new(init_mask[3]),
            ]
        };
        let idle_task = task.as_raw();
        cpus.push(Cpu {
            incoming: SpinLock::new(None),
            pending_wakes: AtomicUsize::new(0),
            rt_ceiling: AtomicUsize::new(0),
            queue: SpinLock::new(CpuQueue {
                nr_ready: 0,
                ready_weight: 0,
                running_rt: 0,
                running_group: crate::vfs::cgroup::root_cgroup(),
                rt: classes::Realtime::new(),
                groups: classes::Hierarchy::new(),
                budget: classes::Budget::default(),
                fair: eevdf::RunQueue::new(),
                timers: RBTree::new(),
                current: None,
                idle: Some(Node::new(tid, task, 0)),
                retired: None,
                clock_us: 0,
                irq_accounted_us: 0,
                cpu,
                cpu_util: pelt::LoadAvg::new(),
                sum_load_avg: 0,
                sum_runnable_avg: 0,
                sum_util_avg: 0,
                estimated: 0,
                trace: trace::Trace::new(),
            }),
            flags: AtomicU32::new(0),
            idle_loop: AtomicBool::new(false),
            idle_task,
            active: AtomicBool::new(false),
            has_retired: AtomicBool::new(false),
            prev_saving: AtomicPtr::new(core::ptr::null_mut()),
            defer_balance: AtomicBool::new(false),
            next_timer_us: AtomicU64::new(u64::MAX),
            ticks: AtomicU64::new(0),
            load: AtomicU64::new(0),
            load_avg: AtomicU64::new(0),
            capacity: AtomicU64::new(1024),
            util_avg: AtomicU64::new(0),
            runnable_avg: AtomicU64::new(0),
            runnable: AtomicUsize::new(0),
            last_balance: AtomicU64::new(0),
            active_balance: AtomicIsize::new(-1),
            user_ns: AtomicU64::new(0),
            system_ns: AtomicU64::new(0),
            idle_ns: AtomicU64::new(0),
            nice_ns: AtomicU64::new(0),
            iowait_ns: AtomicU64::new(0),
            hardirq_ns: AtomicU64::new(0),
            softirq_ns: AtomicU64::new(0),
            irq_peak: AtomicU64::new(0),
            irq_us: AtomicU64::new(0),
            io_waiters: AtomicU64::new(0),

            context_switches: AtomicU64::new(0),
            siblings_words: make_words(),
            llc_words: make_words(),
            wake_affine_words: make_words(),
            domains: SpinLock::new(loadbalance::Domains::system(cpu)),
        });
    }
    let pointer = Box::into_raw(Box::new(Scheduler {
        cpus,
        asymmetric: AtomicBool::new(false),
    }));
    SCHEDULER.store(pointer, Ordering::Release);
    arch::register_scheduler_irqs().expect("scheduler IRQ registration failed");
}

pub(crate) fn activate_cpu(cpu: usize) {
    let mut rq = scheduler().cpus[cpu].queue.lock();
    assert!(rq.current.is_none());
    let idle = rq.idle.take().unwrap();
    idle.value.lock().state = TaskState::Running;
    let raw = idle.value.as_raw();
    CURRENT[cpu].store(raw.cast_mut(), Ordering::Release);
    arch::set_current_task(cpu, raw as u64);
    rq.current = Some(idle);
    rq.clock_us = time::uptime_micros();
    rq.publish();
}
pub(crate) fn build_domains() {
    loadbalance::build_domains(scheduler());
}
pub(crate) fn start_current_cpu() {
    let cpu = smp::current_cpu();
    scheduler().cpus[cpu].active.store(true, Ordering::Release);
    arch::arm_scheduler_tick().expect("scheduler timer arm failed");
    arch::enable_interrupts();
}

/// Whether this CPU switches between tasks yet. The boot code runs as its idle
/// task before that and must not wait for other tasks.
pub fn is_active() -> bool {
    try_scheduler().is_some_and(|scheduler| {
        scheduler.cpus[smp::current_cpu()]
            .active
            .load(Ordering::Acquire)
    })
}

/// Spawn an owned, Send kernel closure; its stack and queue node are allocated
/// before acquiring any scheduler lock. Nice is clamped to [-20, 19].
pub fn spawn(entry: impl FnOnce() + Send + 'static, nice: i32) -> Result<u64, &'static str> {
    spawn_with_affinity(entry, nice, CpuMask::all())
}
pub fn spawn_on(
    cpu: usize,
    entry: impl FnOnce() + Send + 'static,
    nice: i32,
) -> Result<u64, &'static str> {
    if cpu >= boot::cpu_count() {
        return Err("invalid CPU");
    }
    spawn_with_affinity(entry, nice, CpuMask::one(cpu))
}
pub fn spawn_with_affinity(
    entry: impl FnOnce() + Send + 'static,
    nice: i32,
    affinity: CpuMask,
) -> Result<u64, &'static str> {
    spawn_with_fds(entry, nice, affinity, None)
}
/// Spawn a task with an already-prepared descriptor table.  Used by fork so the
/// child table is installed before the task can run on another CPU.
pub fn spawn_with_fds(
    entry: impl FnOnce() + Send + 'static,
    nice: i32,
    affinity: CpuMask,
    fd_table: Option<crate::vfs::SharedFdTable>,
) -> Result<u64, &'static str> {
    let sched = try_scheduler().ok_or("scheduler not initialized")?;
    let cpu = loadbalance::select_cpu(sched, affinity, smp::current_cpu())
        .ok_or("no online CPU in affinity")?;
    let task = Task::create_with_fds(Some(task::Entry::new(entry)), cpu, affinity, fd_table)?;
    let tid = {
        let mut guard = task.lock();
        guard.nice = nice.clamp(-20, 19);
        guard.tid
    };
    let entity = Node::runnable(tid, task, nice_to_weight(nice));
    sched.cpus[cpu].queue.lock().admit(entity, true);
    request_reschedule(cpu);
    Ok(tid)
}

/// Spawn a user task with fully-installed identity and shared resources.
pub(crate) fn spawn_user(
    entry: impl FnOnce() + Send + 'static,
    nice: i32,
    affinity: CpuMask,
    spec: UserTaskSpec,
) -> Result<TaskRef, &'static str> {
    let sched = try_scheduler().ok_or("scheduler not initialized")?;
    let cpu = if spec.rt_priority != 0 {
        loadbalance::select_rt_cpu(
            sched,
            affinity,
            smp::current_cpu(),
            spec.rt_priority as usize,
        )
    } else {
        loadbalance::select_cpu(sched, affinity, smp::current_cpu())
    }
    .ok_or("no online CPU in affinity")?;
    let task = Task::create_user(task::Entry::new(entry), cpu, affinity, spec)?;
    {
        let mut guard = task.lock();
        guard.nice = nice.clamp(-20, 19);
    }
    let tid = task.stats().tid;
    let entity = Node::runnable(tid, task.clone(), nice_to_weight(nice));
    sched.cpus[cpu].queue.lock().admit(entity, true);
    request_reschedule(cpu);
    Ok(task)
}

/// Snapshot every task that is not retired.
pub fn tasks() -> Vec<TaskRef> {
    task::all()
}

/// Every live task; a snapshot, so targets can exit concurrently.
pub fn all_tasks() -> Vec<TaskRef> {
    task::all()
}

pub fn all_tasks_count() -> usize {
    task::all().len()
}

/// Live threads of a thread group (zombies are not signal targets).
pub fn tasks_in_group(tgid: u64) -> Vec<TaskRef> {
    task::all()
        .into_iter()
        .filter(|task| {
            let stats = task.stats();
            stats.user && stats.tgid == tgid && stats.state != TaskState::Zombie
        })
        .collect()
}

/// The task that user space knows by this number.
pub fn find_by_ltid(ltid: u64) -> Option<TaskRef> {
    if let Some(task) = current()
        && task.stats().ltid == ltid
    {
        return Some(task);
    }
    task::all().into_iter().find(|task| {
        let stats = task.stats();
        stats.user && stats.ltid == ltid && stats.state != TaskState::Zombie
    })
}

pub fn group_has_live_threads(tgid: u64) -> bool {
    task::all().into_iter().any(|task| {
        let stats = task.stats();
        stats.user && stats.tgid == tgid && stats.state != TaskState::Zombie
    })
}

pub fn current_fs() -> Option<Arc<SpinLock<crate::vfs::FsContext>>> {
    current().map(|task| task.fs())
}

pub fn current_mount_namespace() -> Option<crate::vfs::SharedMountNamespace> {
    current().map(|task| task.mount_namespace())
}

/// Terminate every other thread and then the current one.
pub fn exit_group(status: i32) -> ! {
    let mut status = status;
    if let Some(current) = current() {
        let stats = current.stats();
        if stats.user {
            // Linux do_group_exit: a group exit already under way (a fatal
            // signal or exit_group(2) in another thread) keeps its status.
            status = current.signals().start_group_exit(status);
            for member in tasks_in_group(stats.tgid) {
                if member.stats().ltid != stats.ltid {
                    crate::signal::send_to_thread(
                        &member,
                        crate::signal::Signal::kernel(crate::signal::SIGKILL),
                    );
                }
            }
        }
    }
    exit(status)
}

/// Borrow the currently running task without toggling IRQs or cloning its Arc
/// on architectures with a fast CPU-local current-task slot (x86_64 GS base).
#[inline]
pub fn with_current<R>(f: impl FnOnce(&TaskRef) -> R) -> Option<R> {
    #[cfg(target_arch = "x86_64")]
    {
        let raw = arch::current_task_raw() as *const task::TaskLock;
        if raw.is_null() {
            None
        } else {
            // SAFETY: this CPU is executing this task; it cannot be retired
            // until it exits and switches off-CPU.
            Some(unsafe { task::TaskRef::with_raw(raw, f) })
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        current().as_ref().map(f)
    }
}

/// Obtain an ownership handle for this task with a consistent CPU-local lookup.
/// TaskRef::stats returns a snapshot without exposing context/FPU ownership.
pub fn current() -> Option<TaskRef> {
    try_scheduler()?;
    let flags = arch::irq_save();
    let raw = CURRENT[smp::current_cpu()].load(Ordering::Acquire);
    let task = (!raw.is_null()).then(|| {
        // SAFETY: with interrupts masked this CPU cannot switch away, so the
        // runqueue's reference to its current task outlives this clone.
        unsafe { TaskRef::clone_from_raw(raw) }
    });
    arch::irq_restore(flags);
    task
}

/// Name and process ID of what runs here, for the panic report: does not wait
/// for the task's lock.
pub fn current_for_panic() -> Option<(crate::panic::Text<16>, u64)> {
    let mut name = crate::panic::Text::new();
    let task = current()?;
    let pid = {
        let inner = task.try_lock()?;
        let length = inner.comm.iter().position(|&byte| byte == 0).unwrap_or(16);
        let text = core::str::from_utf8(&inner.comm[..length]).unwrap_or("?");
        let _ =
            core::fmt::Write::write_str(&mut name, if text.is_empty() { "kernel" } else { text });
        inner.tgid
    };
    // Giving up the reference could free the task, which takes locks.
    core::mem::forget(task);
    Some((name, pid))
}

pub fn fair_slice_ns(request: u64) -> u64 {
    eevdf::requested_slice(cpu_count(), request)
}

pub fn cpu_count() -> usize {
    scheduler().cpus.len()
}
pub fn cpu_ticks(cpu: usize) -> u64 {
    scheduler().cpus[cpu].ticks.load(Ordering::Relaxed)
}
pub fn completed_count() -> u64 {
    COMPLETED.load(Ordering::Acquire)
}
pub fn set_need_resched() {
    let flags = arch::irq_save();
    request_reschedule(smp::current_cpu());
    arch::irq_restore(flags);
}
pub fn need_resched() -> bool {
    let flags = arch::irq_save();
    let needed = try_scheduler().is_some_and(|sched| sched.cpus[smp::current_cpu()].need_resched());
    arch::irq_restore(flags);
    needed
}

/// `need_resched` for callers that already run with interrupts masked.
#[inline]
pub(crate) fn resched_pending() -> bool {
    try_scheduler().is_some_and(|sched| sched.cpus[smp::current_cpu()].need_resched())
}

/// Give up the CPU because `resched_pending` said so.
pub(crate) fn preempt() {
    let flags = arch::irq_save();
    let rq = scheduler().cpus[smp::current_cpu()].queue.lock();
    dispatch(rq, Disposition::Runnable, false);
    arch::irq_restore(flags);
}

/// Linux `kick_process`: if `task` is running on another CPU, make that CPU
/// enter the kernel so it notices new thread flags on its way back out.
pub(crate) fn kick_task(task: &TaskRef) {
    let flags = arch::irq_save();
    let cpu = {
        let task = task.lock();
        (task.state == TaskState::Running).then_some(task.on_cpu)
    };
    if let Some(cpu) = cpu
        && cpu != smp::current_cpu()
        && smp::online(cpu)
    {
        arch::send_reschedule(cpu).expect("reschedule IPI failed");
    }
    arch::irq_restore(flags);
}

/// Reposition a queued entity under its actual rq lock. Recheck ownership
/// after locking because a concurrent wake or balance may have moved it.
pub(crate) fn refresh_policy(task: &TaskRef) {
    loop {
        let cpu = task.lock().on_cpu;
        let mut rq = scheduler().cpus[cpu].queue.lock();
        let (state, weight, slice) = {
            let t = task.lock();
            if t.on_cpu != cpu {
                continue;
            }
            (
                t.state,
                if t.policy & !0x4000_0000 == 5 {
                    3
                } else {
                    nice_to_weight(t.nice)
                },
                fair_slice_ns(t.requested_ns),
            )
        };
        match state {
            TaskState::Ready => {
                rq.account();
                let Some(mut n) = rq.detach_task(task) else {
                    return;
                };
                n.lag = n.lag * i128::from(n.weight) / i128::from(weight);
                n.weight = weight;
                n.remainder = 0;
                n.slice_ns = slice;
                n.remaining_ns = 0;
                let delta = n.pelt.update(rq.clock_us, weight, true, false);
                rq.apply_pelt_delta(delta);
                rq.enqueue(n, true, false, false);
                rq.publish();
            }
            TaskState::Running => {
                rq.account();
                if let Some(n) = rq.current.as_mut()
                    && n.key.1 == task.tid()
                {
                    n.slice_ns = slice;
                    eevdf::RunQueue::renew(n);
                }
            }
            _ => return,
        }
        drop(rq);
        request_reschedule(cpu);
        return;
    }
}

fn request_reschedule(cpu: usize) {
    // Linux resched_curr(): whoever set the flag first sent the interrupt, and
    // a polling idle loop needs none.
    let previous = scheduler().cpus[cpu]
        .flags
        .fetch_or(RESCHED, Ordering::AcqRel);
    if previous == 0 && cpu != smp::current_cpu() && smp::online(cpu) {
        arch::send_reschedule(cpu).expect("reschedule IPI failed");
    }
}
pub fn yield_now() {
    let flags = arch::irq_save();
    let cpu = smp::current_cpu();
    loadbalance::balance(scheduler(), cpu, false);
    let local = &scheduler().cpus[cpu];
    let mut rq = local.queue.lock();
    // A lone fair task has no peer to yield to. Charge it before deciding:
    // crossing a bandwidth limit can itself require a context switch.
    if rq.nr_ready == 0
        && rq.running_rt == 0
        && rq.fair_current().is_some()
        && !local.need_resched()
        && local.pending_wakes.load(Ordering::Acquire) == 0
        && local.active_balance.load(Ordering::Relaxed) < 0
    {
        rq.account();
        if !local.need_resched() {
            rq.publish();
            drop(rq);
            arch::irq_restore(flags);
            return;
        }
    }
    dispatch(rq, Disposition::Runnable, true);
    arch::irq_restore(flags);
}
pub fn schedule() {
    yield_now();
}

pub fn sleep_micros(micros: u64) {
    if micros == 0 {
        yield_now();
        return;
    }
    let flags = arch::irq_save();
    let cpu = smp::current_cpu();
    let rq = scheduler().cpus[cpu].queue.lock();
    let wake = time::uptime_micros().saturating_add(micros);
    dispatch(rq, Disposition::Sleep(wake), true);
    arch::irq_restore(flags);
}
pub fn exit(exit_code: i32) -> ! {
    // Enable interrupts so Mutex locks, FD drops (e.g. PTY/GPU teardown), and
    // address-space TLB shootdowns execute in normal preemptible task context.
    arch::enable_interrupts();
    if let Some(current_task) = current() {
        let stats = current_task.stats();
        if stats.user {
            crate::syscall::ptrace::exit(&current_task, exit_code);
            let undo = current_task.lock().sem_undo.take();
            drop(undo);
            // CLONE_CHILD_CLEARTID must reach the exiting thread's address
            // space before it is torn down.
            let (space, address) = {
                let mut task = current_task.lock();
                let clear = (task.address_space.clone(), task.clear_child_tid);
                task.clear_child_tid = 0;
                clear
            };
            if let (Some(space), address) = (space, address)
                && address != 0
            {
                let root = {
                    let mut space = space.lock();
                    let root = space.root_physical();
                    let _ = space.write_bytes(address, &0u32.to_le_bytes());
                    root
                };
                // Publish the cleared word before the exit becomes observable
                // to another CPU waiting on it.
                core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                crate::ipc::futex::wake_cleared(root, address, 1);
            }
        }
        // Tear down per-process FDs and private address space before taking the
        // runqueue lock so drop handlers never run inside finish_switch/IRQs.
        let (closed_fds, space) = {
            let mut task = current_task.lock();
            let closed_fds = (!task.files_shared).then(|| task.fd_table.write().take_all());
            let space = task.take_address_space();
            (closed_fds, space)
        };
        if let Some(space) = &space {
            current_task.record_peak(space.lock().peak_resident_pages());
        }
        // A vfork parent may continue once this task stops using its memory.
        current_task.complete_vfork();
        drop(closed_fds);
        if space.is_some() {
            crate::user::UserAddressSpace::deactivate();
        }
        drop(space);
        if stats.user {
            let cg = current_task.cgroup();
            crate::vfs::cgroup::uncharge_pid(&cg);
            if tasks_in_group(stats.tgid).len() <= 1 {
                cg.unregister_tgid(stats.tgid);
                crate::syscall::posix_timers::cleanup_process(stats.tgid);
            }
        }
    }
    arch::disable_interrupts();
    let rq = scheduler().cpus[smp::current_cpu()].queue.lock();
    dispatch(rq, Disposition::Exit(exit_code), true);
    panic!("dead task resumed")
}

enum Disposition {
    Runnable,
    Sleep(u64),
    /// Block until `wake_task` or the optional deadline, unless a wakeup has
    /// already been posted to this task since its last `prepare_wait`.
    Park(Option<u64>),
    Exit(i32),
}

/// Start a wait: discard wakeups addressed to an earlier wait. Call before
/// publishing the task on a wait list and checking the wait condition, so any
/// wakeup after this point is either seen by `park` or ends it.
pub fn prepare_wait(task: &TaskRef) {
    task.lock().wake_token = false;
}

/// Block the current task until `wake_task` targets it or `deadline` (uptime
/// microseconds) passes. Returns at once when a wakeup was posted after
/// `prepare_wait`. Spurious returns are allowed; callers re-check their
/// condition in a loop. Must not be called with a spinlock held.
pub fn park(deadline: Option<u64>) {
    if deadline.is_some_and(|deadline| deadline <= time::uptime_micros()) {
        return;
    }
    let flags = arch::irq_save();
    let cpu = smp::current_cpu();
    let rq = scheduler().cpus[cpu].queue.lock();
    dispatch(rq, Disposition::Park(deadline), true);
    arch::irq_restore(flags);
}

/// Linux `try_to_wake_up`: make a parked task runnable, or post the wakeup so
/// its next `park` returns immediately. Safe from IRQ context but not while
/// holding a runqueue lock. Returns whether a task was unparked.
pub fn wake_task(task: &TaskRef) -> bool {
    wake_task_inner(task, false)
}

/// `WF_SYNC` variant of `wake_task`: hints that the waker is about to sleep,
/// biasing `select_task_rq_fair` toward the waker's cache-hot CPU.
pub fn wake_task_sync(task: &TaskRef) -> bool {
    wake_task_inner(task, true)
}

fn wake_task_inner(task: &TaskRef, sync_wake: bool) -> bool {
    loop {
        // Untimed futex/pipe waits need only one task lock. Timed waits
        // must drop it and revalidate under the timer queue lock.
        let mut guard = task.lock();
        match guard.parked_state {
            task::PARKED_NONE => {
                guard.wake_token = true;
                return false;
            }
            task::PARKED_UNTIMED => {
                guard.parked_state = task::PARKED_NONE;
                let entity = guard.parked_entity.take().expect("missing parked task");
                drop(guard);
                wake_entity_inner(entity, sync_wake);
                return true;
            }
            task::PARKED_TIMED => {
                let tcpu = guard.timer_cpu;
                drop(guard);
                // Strict lock order: CpuQueue -> Task.
                let entity = {
                    let mut rq = scheduler().cpus[tcpu].queue.lock();
                    let (deadline, tid) = {
                        let mut guard = task.lock();
                        if guard.parked_state != task::PARKED_TIMED || guard.timer_cpu != tcpu {
                            continue;
                        }
                        guard.parked_state = task::PARKED_NONE;
                        (guard.timer_deadline, guard.tid)
                    };
                    rq.timers.remove((deadline, tid))
                };
                if let Some(entity) = entity {
                    wake_entity_inner(entity, sync_wake);
                    return true;
                }
                return false;
            }
            _ => return false,
        }
    }
}

fn timer_floor(now: u64) -> u64 {
    if LOW_LATENCY.load(Ordering::Relaxed) {
        // Architecture clockevent drivers clamp to their minimum delta.
        now.saturating_add(1)
    } else {
        now.saturating_add(50)
    }
}

fn rearm_cpu_timer(
    cpu: usize,
    now: u64,
    ready_len: usize,
    remaining_ns: Option<u64>,
    earliest: Option<u64>,
) {
    // Housekeeping and poll notifications stay on CPU 0. An idle
    // secondary CPU can sleep all the way to its first local deadline.
    let tick_target = if ready_len != 0 && remaining_ns.is_some() {
        now.saturating_add(eevdf::contested_tick_us(remaining_ns.unwrap()))
    } else if cpu == 0 {
        now.saturating_add(4000)
    } else if remaining_ns.is_some() {
        // Bound the accounting interval for CPU clocks and load tracking.
        now.saturating_add(if LOW_LATENCY.load(Ordering::Relaxed) {
            16000
        } else {
            4000
        })
    } else {
        u64::MAX
    };
    let target = earliest.map_or(tick_target, |d| d.max(timer_floor(now)).min(tick_target));
    if target == u64::MAX {
        scheduler().cpus[cpu]
            .next_timer_us
            .store(target, Ordering::Release);
        arch::cancel_scheduler_timer();
        return;
    }
    scheduler().cpus[cpu]
        .next_timer_us
        .store(target, Ordering::Release);
    let _ = arch::arm_timer_at_micros(target);
}

fn maybe_arm_earlier_timer(cpu: usize, now: u64, deadline: u64) {
    let target = deadline.max(timer_floor(now));
    let cur = scheduler().cpus[cpu].next_timer_us.load(Ordering::Acquire);
    if target < cur {
        scheduler().cpus[cpu]
            .next_timer_us
            .store(target, Ordering::Release);
        let _ = arch::arm_timer_at_micros(target);
    }
}

fn dispatch(mut rq: Guard<'static, CpuQueue>, disposition: Disposition, voluntary: bool) {
    let cpu = rq.cpu;
    rq.account();
    let now = rq.clock_us;
    let mut previous = rq.current.take().expect("CPU not activated");
    let previous_tid = previous.key.1;
    if previous.value.tif_flags() & task::TIF_RSEQ != 0 {
        previous.value.set_tif(task::TIF_RSEQ_UPDATE);
    }
    let previous_context;
    let previous_fpu;
    let mut prev_saving_raw: *mut task::TaskLock = core::ptr::null_mut();

    match disposition {
        Disposition::Runnable if previous.weight == 0 => {
            let task = previous.value.lock();
            if let Some(stack) = &task.stack {
                stack.check();
            }
            previous_context = task.context.get();
            previous_fpu = task.fpu_state.get();
            drop(task);
            rq.idle = Some(previous);
        }
        Disposition::Runnable => {
            {
                let mut task = previous.value.lock();
                if let Some(stack) = &task.stack {
                    stack.check();
                }
                previous_context = task.context.get();
                previous_fpu = task.fpu_state.get();
                if voluntary {
                    task.voluntary_switches += 1;
                } else {
                    task.involuntary_switches += 1;
                }
                let weight = if task.policy & !0x4000_0000 == 5 {
                    3
                } else {
                    nice_to_weight(task.nice)
                };
                let slice = eevdf::requested_slice(cpu_count(), task.requested_ns);
                if voluntary && task.rt_priority != 0 {
                    task.rotate_rt();
                }
                task.queued_us = Some(now);
                if weight != previous.weight || previous.slice_ns != slice {
                    previous.slice_ns = slice;
                    previous.weight = weight;
                    previous.remainder = 0;
                    drop(task);
                    eevdf::RunQueue::renew(&mut previous);
                    task = previous.value.lock();
                }
                task.mark_pressure(TaskState::Ready, now);
                task.state = TaskState::Ready;
            }
            previous.key.0 = previous.deadline;
            rq.enqueue(previous, false, false, false);
        }
        Disposition::Sleep(wake) => {
            assert_ne!(previous.weight, 0, "idle cannot sleep");
            let wake_key = i128::from(wake);
            rq.subtract_node_pelt(&previous);
            previous.estimate.sleep(&previous.pelt);
            {
                let task_ref = previous.value.clone();
                let mut task = task_ref.lock();
                rq.sleep_entity(&mut previous, &mut task);
                if let Some(stack) = &task.stack {
                    stack.check();
                }
                previous_context = task.context.get();
                previous_fpu = task.fpu_state.get();
                if voluntary {
                    task.voluntary_switches += 1;
                } else {
                    task.involuntary_switches += 1;
                }
                task.mark_pressure(TaskState::Blocked, now);
                task.state = TaskState::Blocked;
                task.parked_state = task::PARKED_NONE;
                task.timer_cpu = cpu;
                task.timer_deadline = wake_key;
                task.on_cpu_saving.store(true, Ordering::Release);
                prev_saving_raw = previous.value.as_raw().cast_mut();
            }
            previous.key.0 = wake_key;
            rq.timers.insert(previous);
            maybe_arm_earlier_timer(cpu, now, wake);
        }
        Disposition::Park(None) => {
            assert_ne!(previous.weight, 0, "idle cannot park");
            let task_ref = previous.value.clone();
            let mut task = task_ref.lock();
            if let Some(stack) = &task.stack {
                stack.check();
            }
            previous_context = task.context.get();
            previous_fpu = task.fpu_state.get();
            if voluntary {
                task.voluntary_switches += 1;
            } else {
                task.involuntary_switches += 1;
            }
            if task.wake_token {
                task.wake_token = false;
                task.mark_pressure(TaskState::Ready, now);
                task.state = TaskState::Ready;
                drop(task);
                drop(task_ref);
                previous.key.0 = previous.deadline;
                rq.enqueue(previous, false, false, false);
            } else {
                rq.subtract_node_pelt(&previous);
                previous.estimate.sleep(&previous.pelt);
                rq.sleep_entity(&mut previous, &mut task);
                task.mark_pressure(TaskState::Blocked, now);
                task.state = TaskState::Blocked;
                if task.io_wait {
                    task.io_start = Some(now);
                    scheduler().cpus[cpu]
                        .io_waiters
                        .fetch_add(1, Ordering::Release);
                }
                task.parked_state = task::PARKED_UNTIMED;
                task.on_cpu_saving.store(true, Ordering::Release);
                prev_saving_raw = task_ref.as_raw().cast_mut();
                task.parked_entity = Some(previous);
                drop(task);
                drop(task_ref);
            }
        }
        Disposition::Park(Some(deadline)) => {
            assert_ne!(previous.weight, 0, "idle cannot park");
            let wake_key = i128::from(deadline);
            let task_ref = previous.value.clone();
            let mut task = task_ref.lock();
            if let Some(stack) = &task.stack {
                stack.check();
            }
            previous_context = task.context.get();
            previous_fpu = task.fpu_state.get();
            if voluntary {
                task.voluntary_switches += 1;
            } else {
                task.involuntary_switches += 1;
            }
            if task.wake_token || deadline <= now {
                task.wake_token = false;
                task.mark_pressure(TaskState::Ready, now);
                task.state = TaskState::Ready;
                drop(task);
                drop(task_ref);
                previous.key.0 = previous.deadline;
                rq.enqueue(previous, false, false, false);
            } else {
                rq.subtract_node_pelt(&previous);
                previous.estimate.sleep(&previous.pelt);
                rq.sleep_entity(&mut previous, &mut task);
                task.mark_pressure(TaskState::Blocked, now);
                task.state = TaskState::Blocked;
                if task.io_wait {
                    task.io_start = Some(now);
                    scheduler().cpus[cpu]
                        .io_waiters
                        .fetch_add(1, Ordering::Release);
                }
                task.parked_state = task::PARKED_TIMED;
                task.timer_cpu = cpu;
                task.timer_deadline = wake_key;
                task.on_cpu_saving.store(true, Ordering::Release);
                prev_saving_raw = task_ref.as_raw().cast_mut();
                drop(task);
                drop(task_ref);
                previous.key.0 = wake_key;
                rq.timers.insert(previous);
                maybe_arm_earlier_timer(cpu, now, deadline);
            }
        }
        Disposition::Exit(code) => {
            assert_ne!(previous.weight, 0, "idle cannot exit");
            rq.subtract_node_pelt(&previous);
            {
                let mut task = previous.value.lock();
                if let Some(stack) = &task.stack {
                    stack.check();
                }
                previous_context = task.context.get();
                previous_fpu = task.fpu_state.get();
                if voluntary {
                    task.voluntary_switches += 1;
                } else {
                    task.involuntary_switches += 1;
                }
                task.mark_pressure(TaskState::Dead, now);
                if task.user {
                    task.become_zombie(code);
                } else {
                    task.state = TaskState::Dead;
                    task.exit_code = code;
                }
            }
            assert!(rq.retired.is_none());
            rq.retired = Some(previous);
            scheduler().cpus[cpu]
                .has_retired
                .store(true, Ordering::Release);
        }
    }
    let mut picked = rq.pick();
    if picked.is_none() && loadbalance::newidle_pull(&mut rq, scheduler()) {
        picked = rq.pick();
    }
    let mut next = picked
        .or_else(|| rq.idle.take())
        .expect("missing idle context");
    if next.weight != 0 {
        let delta = next.pelt.update(rq.clock_us, next.weight, true, false);
        rq.apply_pelt_delta(delta);
    }
    let next_tid = next.key.1;
    if previous_tid != next_tid {
        rq.trace.push(now, "sched_switch", next_tid, previous_tid);
    }
    let next_context;
    let next_fpu;
    {
        let mut task = next.value.lock();
        if let Some(start) = task.queued_us.take() {
            if groups_enabled() {
                task.cgroup.add_wait(now.saturating_sub(start));
            }
            task.run_delay_ns = task
                .run_delay_ns
                .saturating_add(now.saturating_sub(start).saturating_mul(1000));
        }
        if let Some(start) = task.waking_us.take() {
            if let Some((deadline, tick)) = task.timer_tick_us.take() {
                task.timer_stats.record(deadline, tick, start, now);
            }
            let delay = now.saturating_sub(start).saturating_mul(1000);
            task.wake_delay_ns = task.wake_delay_ns.saturating_add(delay);
            task.max_wake_delay_ns = task.max_wake_delay_ns.max(delay);
            task.wakeups += 1;
            rq.trace
                .push(now, "sched_stat_wakeup_delay", next_tid, delay);
        }
        if next.weight != 0 {
            task.mark_pressure(TaskState::Running, now);
        }
        rq.running_rt = task.rt_priority as usize;
        rq.running_group = task.cgroup.clone();
        task.state = TaskState::Running;
        task.on_cpu = cpu;
        if previous_tid != next_tid {
            task.switches += 1;
            scheduler().cpus[cpu]
                .context_switches
                .fetch_add(1, Ordering::Relaxed);
        }
        next_context = task.context.get().cast_const();
        next_fpu = task.fpu_state.get().cast_const();
    }
    if rq.trace.enabled() {
        let end = time::uptime_micros();
        rq.trace.push(
            end,
            "sched_dispatch_ns",
            next_tid,
            end.saturating_sub(now) * 1000,
        );
    }
    let raw = next.value.as_raw();
    CURRENT[cpu].store(raw.cast_mut(), Ordering::Release);
    arch::set_current_task(cpu, raw as u64);
    rq.current = Some(next);
    rq.publish();
    if let Some(d) = rq.class_deadline(now) {
        maybe_arm_earlier_timer(cpu, now, d);
    }
    if let Some(n) = rq.fair_current() {
        let interval = if rq.nr_ready != 0 && rq.running_rt == 0 {
            eevdf::contested_tick_us(n.remaining_ns)
        } else {
            4000
        };
        maybe_arm_earlier_timer(cpu, now, now.saturating_add(interval));
    }
    scheduler().cpus[cpu].flags.store(0, Ordering::Release);
    if previous_tid == next_tid {
        return;
    }
    scheduler().cpus[cpu]
        .prev_saving
        .store(prev_saving_raw, Ordering::Release);

    // SAFETY: queue/wait/retirement ownership pins both tasks. This runqueue
    // excludes migration and wakeup until the outgoing state is saved. These
    // private fields cannot be accessed through public task metadata handles.
    unsafe {
        if let (Some(previous), Some(next)) = ((&mut *previous_fpu).as_mut(), (&*next_fpu).as_ref())
        {
            fpu::switch(previous, next).expect("task FPU switch failed");
        }
    }
    // SAFETY: this transfers a lock, not an IRQ-restoring Guard. The new or
    // resumed task calls finish_switch on this CPU before it can be preempted.
    unsafe {
        rq.handoff();
        arch::switch(previous_context, next_context);
    }
    finish_switch();
}

pub(crate) fn finish_switch() {
    let cpu = smp::current_cpu();
    let cpu_state = &scheduler().cpus[cpu];
    let prev = cpu_state
        .prev_saving
        .swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !prev.is_null() {
        // SAFETY: `prev` is either pinned by this CPU's runqueue/retired slot
        // or held by a waker spinning on `on_cpu_saving` until we store false.
        unsafe {
            (*core::ptr::addr_of!((*(*prev).as_ptr()).on_cpu_saving))
                .store(false, Ordering::Release);
        }
    }
    let queue = &cpu_state.queue;
    // SAFETY: every arch::switch continuation and first-entry trampoline owns
    // exactly the handoff on the CPU where it is now executing.
    unsafe {
        queue.unlock_handoff();
    }
    arch::set_in_kernel(1);
    loadbalance::finish_active_balance(scheduler(), cpu);
    if let Some(current_task) = current() {
        let task = current_task.lock();
        if let Some(space) = &task.address_space {
            crate::user::UserAddressSpace::activate_shared(space);
            if let Some(stack_top) = task.kernel_stack_top() {
                arch::set_kernel_stack(cpu, stack_top as u64);
            }
        } else {
            crate::user::UserAddressSpace::enter_lazy();
        }
    }
    let retired = if cpu_state.has_retired.swap(false, Ordering::AcqRel) {
        queue.lock().retired.take()
    } else {
        None
    };
    if let Some(retired) = retired {
        let stats = retired.value.stats();
        let (space, closed_fds) = {
            let mut task = retired.value.lock();
            let space = task.take_address_space();
            let closed_fds = (!task.files_shared).then(|| task.fd_table.write().take_all());
            (space, closed_fds)
        };
        retired.value.complete_vfork();
        // Drop outside `retired.value.lock()` so close/drop paths (e.g. PTY/GPU)
        // never re-enter the task list or lock this task while its lock is held.
        drop(closed_fds);
        drop(space);
        if stats.user && stats.state == TaskState::Zombie {
            if stats.ltid == stats.tgid {
                // The group leader is retained until the whole group exits.
                task::push_zombie(retired.value.clone());
            } else {
                // Non-leader threads do not need reaping by parent; once retired, they become Dead.
                retired.value.lock().state = TaskState::Dead;
            }
            if !group_has_live_threads(stats.tgid) {
                let init = init_pid();
                if init != 0 && stats.tgid == init {
                    // Linux panics rather than leaving a namespace without init.
                    crate::panic::fatal(format_args!(
                        "Attempted to kill init! exitcode={:#x}",
                        stats.exit_code
                    ));
                }
                // Orphans are adopted by the nearest child subreaper, or PID 1.
                task::deliver_pdeathsig(stats.tgid);
                let ns = retired.value.ns_proxy().pid.clone();
                if ns.level != 0 && ns.is_init_process(stats.tgid) {
                    for id in ns.mark_init_exited() {
                        if let Some(target) = find_by_ltid(id) {
                            crate::signal::send_to_thread(
                                &target,
                                crate::signal::Signal::kernel(crate::signal::SIGKILL),
                            );
                        }
                    }
                }
                let reaper = task::nearest_reaper(stats.tgid, stats.ppid, &ns);
                task::reparent_children(stats.tgid, reaper);
                let (code, status) = if stats.exit_code & 0x7f == 0 {
                    (crate::signal::CLD_EXITED, (stats.exit_code >> 8) & 0xff)
                } else if stats.exit_code & 0x80 != 0 {
                    (crate::signal::CLD_DUMPED, stats.exit_code & 0x7f)
                } else {
                    (crate::signal::CLD_KILLED, stats.exit_code & 0x7f)
                };
                crate::syscall::drop_limits(stats.tgid);
                crate::syscall::release_process_locks(stats.tgid, None);
                crate::signal::notify_child_exit(stats.ppid, stats.tgid, code, status);
            }
        }
        if stats.user {
            crate::ipc::wake_object(retired.value.exit_event());
            // An exec in this thread group waits for the other threads to go.
            if let Some(leader) = retired.value.signals().exec_leader()
                && let Some(task) = find_by_ltid(leader)
            {
                wake_task(&task);
            }
        }
        drop(retired); // Never free the stack while it is still executing.
        COMPLETED.fetch_add(1, Ordering::Release);
    }
}

pub(crate) fn wake_entity(entity: Entity) {
    wake_entity_inner(entity, false);
}

fn wake_entity_inner(mut entity: Entity, sync_wake: bool) {
    let (source, affinity, priority) = {
        let mut task = entity.value.lock();
        task.waking_us = Some(time::uptime_micros());
        (task.on_cpu, task.affinity, task.rt_priority as usize)
    };
    // Spin-wait until the outgoing CPU has completely finished saving this
    // task's context onto its kernel stack (replaces locking source runqueue).
    while entity.value.is_saving() {
        core::hint::spin_loop();
    }
    let waker = smp::current_cpu();
    if entity.shadow.is_none() {
        let mut source_rq = scheduler().cpus[source].queue.lock();
        source_rq.account();
        source_rq.restore_sleep(&mut entity);
    }
    let task_util = u64::from(entity.estimate.demand(&entity.pelt));
    let cpu = if priority != 0 {
        loadbalance::select_rt_cpu(scheduler(), affinity, source, priority)
            .expect("RT task has no online CPU")
    } else if source == waker
        && affinity.contains(source)
        && scheduler().cpus[source].runnable.load(Ordering::Acquire) == 0
    {
        source
    } else {
        loadbalance::select_task_rq_fair(
            scheduler(),
            affinity,
            source,
            Some((waker, task_util)),
            sync_wake,
        )
        .expect("blocked task has no online CPU")
    };
    if cpu != source {
        entity.value.lock().migrations += 1;
    }
    let target = &scheduler().cpus[cpu];
    let mut rq = if cpu == waker {
        target.queue.lock()
    } else if let Some(rq) = target.queue.try_lock() {
        rq
    } else {
        // Like ttwu_queue_wakelist: never spin on a remote context switch.
        // One IPI covers the entire batch, even when idle is polling.
        let mut incoming = target.incoming.lock();
        let first = incoming.is_none();
        entity.wake_next = incoming.take();
        *incoming = Some(entity);
        target.pending_wakes.fetch_add(1, Ordering::Release);
        drop(incoming);
        if first {
            arch::send_reschedule(cpu).expect("wake IPI failed");
        }
        return;
    };
    let stamp = entity.value.tid();
    let preempt = rq.admit(entity, false);
    if rq.trace.enabled() {
        let at = rq.clock_us;
        rq.trace.push(at, "sched_wake_cpu", stamp, waker as u64);
    }
    let first_competitor = rq.nr_ready == 1 && rq.fair_current().is_some();
    if first_competitor && cpu == waker {
        let interval = eevdf::contested_tick_us(rq.fair_current().unwrap().remaining_ns);
        maybe_arm_earlier_timer(cpu, rq.clock_us, rq.clock_us.saturating_add(interval));
    }
    drop(rq);
    if preempt || (first_competitor && cpu != waker) {
        request_reschedule(cpu);
    }
}

pub fn timer_interrupt(_irq: u32) {
    let Some(sched) = try_scheduler() else {
        let _ = arch::arm_scheduler_tick();
        return;
    };
    let cpu = smp::current_cpu();
    if !sched.cpus[cpu].active.load(Ordering::Acquire) {
        let _ = arch::arm_scheduler_tick();
        return;
    }
    tick();
}
// A generation is acknowledged only after this CPU has performed its fence.
// Simultaneous callers can share the same IPI without losing an acknowledgement.
static BARRIER_REQUEST: AtomicU64 = AtomicU64::new(0);
static BARRIER_ACK: [AtomicU64; smp::MAX_CPUS] = [const { AtomicU64::new(0) }; smp::MAX_CPUS];

fn acknowledge_barrier(cpu: usize) {
    let generation = BARRIER_REQUEST.load(Ordering::Acquire);
    if BARRIER_ACK[cpu].load(Ordering::Relaxed) < generation {
        core::sync::atomic::fence(Ordering::SeqCst);
        BARRIER_ACK[cpu].store(generation, Ordering::Release);
    }
}

pub fn memory_barrier() -> bool {
    let generation = BARRIER_REQUEST.fetch_add(1, Ordering::SeqCst) + 1;
    let flags = arch::irq_save();
    let here = smp::current_cpu();
    acknowledge_barrier(here);
    arch::irq_restore(flags);
    for (cpu, ack) in BARRIER_ACK.iter().enumerate().take(cpu_count()) {
        if !smp::online(cpu) || ack.load(Ordering::Acquire) >= generation {
            continue;
        }
        if arch::send_reschedule(cpu).is_err() {
            return false;
        }
        while ack.load(Ordering::Acquire) < generation {
            core::hint::spin_loop();
        }
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    true
}

pub fn reschedule_interrupt(_irq: u32) {
    acknowledge_barrier(smp::current_cpu());
    if crate::panic::active() {
        crate::panic::park(smp::current_cpu());
    }
    let cpu = &scheduler().cpus[smp::current_cpu()];
    if cpu.pending_wakes.load(Ordering::Acquire) != 0 {
        let mut list = cpu.incoming.lock().take();
        // Reverse the intrusive stack to preserve FIFO ordering.
        let mut batch = None;
        while let Some(mut n) = list {
            list = n.wake_next.take();
            n.wake_next = batch;
            batch = Some(n);
        }
        let mut rq = cpu.queue.lock();
        while let Some(mut n) = batch {
            batch = n.wake_next.take();
            rq.admit(n, false);
            cpu.pending_wakes.fetch_sub(1, Ordering::Release);
        }
    }
    cpu.set_need_resched();
}
pub fn tick() {
    let sched = scheduler();
    let cpu = smp::current_cpu();
    if !sched.cpus[cpu].active.load(Ordering::Acquire) {
        return;
    }
    sched.cpus[cpu].ticks.fetch_add(1, Ordering::Relaxed);
    let now = time::uptime_micros();
    let mut expired_timers = [const { None }; 64];
    let mut expired_len = 0usize;

    let (ready_len, remaining_ns, earliest) = {
        let mut rq = sched.cpus[cpu].queue.lock();
        let expired = rq.account();
        if rq.trace.enabled() {
            let at = rq.clock_us;
            let programmed = sched.cpus[cpu].next_timer_us.load(Ordering::Acquire);
            rq.trace
                .push(at, "sched_timer_late_us", 0, now.saturating_sub(programmed));
            rq.trace
                .push(at, "sched_rq_wait_us", 0, at.saturating_sub(now));
        }

        rq.publish();
        if (groups_enabled() || rt_enabled())
            && rq.nr_ready > 0
            && (expired || rq.fair_current().is_none())
        {
            sched.cpus[cpu].set_need_resched();
        }
        if !groups_enabled() && rq.running_rt == 0 {
            let v = rq.fair.virtual_time(rq.fair_current());
            if let Some(candidate) = rq.fair.ready.eligible(v)
                && (expired
                    || rq.fair_current().is_none_or(|c| {
                        c.vruntime > v || (!c.protected && candidate.deadline < c.deadline)
                    }))
            {
                sched.cpus[cpu].set_need_resched();
            }
        }
        let now = if LOW_LATENCY.load(Ordering::Relaxed) {
            time::uptime_micros()
        } else {
            now
        };
        for _ in 0..expired_timers.len() {
            if rq
                .timers
                .first()
                .is_none_or(|node| node.key.0 > i128::from(now))
            {
                break;
            }
            if let Some(entity) = rq.timers.pop_first() {
                {
                    let mut task = entity.value.lock();
                    task.parked_state = task::PARKED_NONE;
                    task.timer_tick_us = Some((entity.key.0 as u64, now));
                }
                expired_timers[expired_len] = Some(entity);
                expired_len += 1;
            }
        }
        if rq.release_due(now) {
            sched.cpus[cpu].set_need_resched();
        }
        let earliest = rq
            .timers
            .first()
            .map(|node| node.key.0.max(0) as u64)
            .into_iter()
            .chain(rq.class_deadline(now))
            .min();
        (
            if rq.running_rt == 0 { rq.nr_ready } else { 0 },
            rq.fair_current().map(|n| n.remaining_ns),
            earliest,
        )
    };
    rearm_cpu_timer(cpu, now, ready_len, remaining_ns, earliest);
    let mut dispatch = || {
        for slot in &mut expired_timers[..expired_len] {
            if let Some(entity) = slot.take() {
                wake_entity(entity);
            }
        }
    };
    let early = EARLY_TIMERS.load(Ordering::Relaxed);
    if early {
        dispatch();
    }
    if cpu == 0 {
        time::tick_update_vdso();
        let last = LAST_LOAD_US.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= 50_000
            && LAST_LOAD_US
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let mut runnable = 0;
            let mut excess = 0;
            for c in &sched.cpus {
                let n = c.runnable.load(Ordering::Acquire);
                runnable += n as u64;
                excess += n.saturating_sub(1);
            }
            // Delegate idle balancing to the housekeeping CPU when a
            // previously quiet system becomes overloaded. The idle CPUs
            // still pull under their usual affinity and rq lock rules.
            if excess != 0 {
                for (other, c) in sched.cpus.iter().enumerate().skip(1) {
                    if c.next_timer_us.load(Ordering::Acquire) == u64::MAX
                        && c.runnable.load(Ordering::Acquire) == 0
                        && smp::online(other)
                    {
                        request_reschedule(other);
                        excess -= 1;
                        if excess == 0 {
                            break;
                        }
                    }
                }
            }
            let sample = runnable << 11;
            // Fixed-point EWMA factors for 1m, 5m, 15m sampled periodically
            let factors = [1884u64, 2014, 2037];
            for (i, &exp) in factors.iter().enumerate() {
                let prev = LOAD_AVG[i].load(Ordering::Relaxed);
                let next = if prev == 0 {
                    sample
                } else {
                    (prev * exp + sample * (2048 - exp)) >> 11
                };
                LOAD_AVG[i].store(next, Ordering::Relaxed);
            }
        }
    }
    if !early {
        dispatch();
    }
    if cpu == 0 {
        crate::ipc::pollwait::timer_tick(now);
    }
}

/// Called by architecture IRQ exits after EOI/complete and trap-frame capture.
pub(crate) fn irq_exit() {
    let Some(sched) = try_scheduler() else {
        return;
    };
    let cpu = smp::current_cpu();
    if !sched.cpus[cpu].active.load(Ordering::Acquire) {
        return;
    }
    // Give a pending context switch one interrupt of head start. Even a
    // continuous stream of wakeups cannot defer two consecutive passes.
    if !sched.cpus[cpu].need_resched()
        || sched.cpus[cpu].defer_balance.swap(true, Ordering::Relaxed)
    {
        sched.cpus[cpu]
            .defer_balance
            .store(false, Ordering::Relaxed);
        loadbalance::balance(sched, cpu, false);
    }
    if sched.cpus[cpu].active_balance.load(Ordering::Relaxed) >= 0 {
        sched.cpus[cpu].set_need_resched();
    }
    // Linux runs idle with preemption disabled: its loop notices the flag, and
    // staying on top of it keeps POLLING and the halt accounting truthful.
    if sched.cpus[cpu].idle_loop.load(Ordering::Relaxed)
        && core::ptr::eq(
            CURRENT[cpu].load(Ordering::Relaxed),
            sched.cpus[cpu].idle_task,
        )
    {
        return;
    }
    if sched.cpus[cpu].need_resched() {
        let rq = sched.cpus[cpu].queue.lock();
        dispatch(rq, Disposition::Runnable, false);
    }
}
pub(crate) use idle::idle_loop;

#[cfg(feature = "boot-self-test")]
fn spawn_placed(
    cpu: usize,
    entry: impl FnOnce() + Send + 'static,
    nice: i32,
    affinity: CpuMask,
) -> Result<u64, &'static str> {
    let task = Task::create(Some(task::Entry::new(entry)), cpu, affinity)?;
    let tid = {
        let mut guard = task.lock();
        guard.nice = nice.clamp(-20, 19);
        guard.tid
    };
    let entity = Node::runnable(tid, task, nice_to_weight(nice));
    scheduler().cpus[cpu].queue.lock().admit(entity, true);
    request_reschedule(cpu);
    Ok(tid)
}

pub fn task_snapshots() -> Vec<TaskStats> {
    task_list()
}

pub fn task_list() -> Vec<TaskStats> {
    task::all().into_iter().map(|task| task.stats()).collect()
}

pub fn current_fd_table() -> Option<crate::vfs::SharedFdTable> {
    current().map(|task| task.lock().fd_table.clone())
}

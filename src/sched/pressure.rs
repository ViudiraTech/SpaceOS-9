//! Stall accounting follows Linux kernel/sched/psi.c. State changes touch
//! one CPU at a time. Collectors weight CPU samples by non-idle time.
use super::*;
use crate::vfs::cgroup::CgroupNode;
use alloc::string::String;
use core::fmt::Write;

const RUN: u8 = 1;
const EXEC: u8 = 2;
const IO: u8 = 4;
const MEM: u8 = 8;
const MEM_RUN: u8 = 16;
const PERIOD: u64 = 2_000_000;
const SCALE: u64 = 1 << 20;
const DECAY: [u64; 3] = [858502, 1014199, 1041609];

#[derive(Default)]
struct Local {
    last: u64,
    counts: [usize; 5],
    times: [u64; 7],
}
impl Local {
    fn sample(&mut self, now: u64) {
        let dt = now.saturating_sub(self.last);
        self.last = self.last.max(now);
        let [run, exec, io, mem, memrun] = self.counts;
        let active = [
            run > exec,
            run > 0 && exec == 0,
            io > 0,
            io > 0 && run == 0,
            mem > 0,
            mem > 0 && run == memrun,
            run + mem + io > 0,
        ];
        for (t, on) in self.times.iter_mut().zip(active) {
            if on {
                *t += dt;
            }
        }
    }
}
#[derive(Copy, Clone, Default)]
struct Metric {
    total: u64,
    pending: u64,
    avg: [u64; 3],
}
#[derive(Default)]
struct Aggregate {
    last: u64,
    metrics: [Metric; 6],
}
pub(crate) struct Pressure {
    local: Vec<SpinLock<Local>>,
    next: AtomicU64,
    agg: SpinLock<Aggregate>,
}
fn decay(mut v: u64, mut factor: u64, mut n: u64) -> u64 {
    while n > 0 {
        if n & 1 != 0 {
            v = v * factor / SCALE;
        }
        factor = factor * factor / SCALE;
        n >>= 1;
    }
    v
}
impl Pressure {
    pub(crate) fn new() -> Self {
        let now = time::uptime_micros();
        Self {
            local: (0..boot::cpu_count())
                .map(|_| SpinLock::new(Local::default()))
                .collect(),
            next: AtomicU64::new(now + PERIOD),
            agg: SpinLock::new(Aggregate {
                last: now,
                ..Default::default()
            }),
        }
    }
    fn transition(&self, cpu: usize, old: u8, new: u8, now: u64) {
        {
            let mut s = self.local[cpu].lock();
            s.sample(now);
            let mut changes = old ^ new;
            while changes != 0 {
                let bit = changes.trailing_zeros() as usize;
                if new & (1 << bit) != 0 {
                    s.counts[bit] += 1;
                } else {
                    s.counts[bit] -= 1;
                }
                changes &= changes - 1;
            }
        }
        let next = self.next.load(Ordering::Relaxed);
        if now >= next
            && self
                .next
                .compare_exchange(next, now + PERIOD, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.collect(now);
        }
    }
    fn collect(&self, now: u64) -> [Metric; 6] {
        let mut a = self.agg.lock();
        let mut sums = [0u128; 6];
        let mut weight = 0u128;
        for cpu in &self.local {
            let mut s = cpu.lock();
            s.sample(now);
            let t = core::mem::take(&mut s.times);
            let active = u128::from(t[6]);
            for i in 0..6 {
                sums[i] += u128::from(t[i]) * active;
            }
            weight += active;
        }
        let dt = now.saturating_sub(a.last);
        let periods = dt / PERIOD;
        for (m, sum) in a.metrics.iter_mut().zip(sums) {
            let delta = (sum / weight.max(1)) as u64;
            m.total += delta;
            m.pending += delta;
            if periods != 0 {
                let pct = (u128::from(m.pending.min(dt)) * 10000 / u128::from(dt)) as u64;
                for (v, d) in m.avg.iter_mut().zip(DECAY) {
                    let factor = decay(SCALE, d, periods);
                    *v = (*v * factor + pct * (SCALE - factor) + SCALE / 2) / SCALE;
                }
                m.pending = 0;
            }
        }
        if periods != 0 {
            a.last = now;
            self.next.store(now + PERIOD, Ordering::Relaxed);
        }
        a.metrics
    }
    pub(crate) fn report(&self, resource: usize, system: bool) -> String {
        let samples = self.collect(time::uptime_micros());
        let mut out = String::new();
        for (i, label) in ["some", "full"].iter().enumerate() {
            // System-wide CPU full is undefined and Linux specifies zero.
            let m = if system && resource == 0 && i == 1 {
                Metric::default()
            } else {
                samples[2 * resource + i]
            };
            let _ = write!(out, "{label}");
            for (seconds, value) in [10, 60, 300].iter().zip(m.avg) {
                let _ = write!(out, " avg{seconds}={}.{:02}", value / 100, value % 100);
            }
            let _ = writeln!(out, " total={}", m.total);
        }
        out
    }
}
fn change(group: &Arc<CgroupNode>, cpu: usize, old: u8, new: u8, now: u64) {
    let mut cur = Some(group.clone());
    while let Some(g) = cur {
        g.pressure.transition(cpu, old, new, now);
        cur = g.parent();
    }
}
impl Task {
    pub(super) fn pressure_state(
        &mut self,
        cpu: usize,
        group: &Arc<CgroupNode>,
        state: TaskState,
        now: u64,
    ) {
        let mut new = match state {
            TaskState::Ready => RUN,
            TaskState::Running => RUN | EXEC,
            TaskState::Blocked if self.io_wait => IO,
            _ => 0,
        };
        if self.stalling {
            new |= MEM;
            if new & RUN != 0 {
                new |= MEM_RUN;
            }
        }
        if cpu != self.on_cpu || group.id != self.cgroup.id {
            if self.psi_flags != 0 {
                change(&self.cgroup, self.on_cpu, self.psi_flags, 0, now);
            }
            if new != 0 {
                change(group, cpu, 0, new, now);
            }
        } else if self.psi_flags != new {
            change(group, cpu, self.psi_flags, new, now);
        }
        self.psi_flags = new;
    }
    pub(super) fn mark_pressure(&mut self, state: TaskState, now: u64) {
        let g = self.cgroup.clone();
        self.pressure_state(self.on_cpu, &g, state, now);
    }
}
pub(crate) struct Reclaim(TaskRef);
pub(crate) fn reclaim() -> Option<Reclaim> {
    let t = current()?;
    {
        let mut task = t.try_lock()?;
        if task.stalling || task.psi_flags & EXEC == 0 {
            return None;
        }
        task.stalling = true;
        task.mark_pressure(TaskState::Running, time::uptime_micros());
    }
    Some(Reclaim(t))
}
impl Drop for Reclaim {
    fn drop(&mut self) {
        let mut t = self.0.lock();
        t.stalling = false;
        t.mark_pressure(TaskState::Running, time::uptime_micros());
    }
}

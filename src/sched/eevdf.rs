/*
 *
 *       src/sched/eevdf.rs
 *       Weighted virtual time, eligible deadlines and lag-preserving placement
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! EEVDF service accounting; V = sum(w*v) / sum(w), eligibility v <= V.
//! See https://docs.kernel.org/scheduler/sched-eevdf.html and the weighted
//! virtual-time/placement derivations in Linux kernel/sched/fair.c.
//! Fixed requests retain their deadline across preemption and voluntary yields.

use super::rbtree::{Node, RBTree};
use alloc::boxed::Box;

pub const NICE_0_WEIGHT: u32 = 1024;
pub const SLICE_NS: u64 = 700_000;

/// Linux SCHED_TUNABLESCALING_LOG, capped at eight CPUs.
pub fn base_slice(cpus: usize) -> u64 {
    SLICE_NS * u64::from(1 + cpus.clamp(1, 8).ilog2())
}

pub fn requested_slice(cpus: usize, runtime: u64) -> u64 {
    if runtime == 0 {
        base_slice(cpus)
    } else {
        runtime.clamp(100_000, 100_000_000)
    }
}

/// Recheck a contended queue at the end of the current request, or at
/// the normal 1 ms tick if sooner. Bound timer overhead for tiny remainders.
pub fn contested_tick_us(remaining_ns: u64) -> u64 {
    remaining_ns.div_ceil(1_000).clamp(50, 1_000)
}

pub struct RunQueue<V> {
    pub ready: RBTree<V>,
    pub minimum: i128,
    delayed: RBTree<()>,
    // Return the preallocated record to its owner on wake, without
    // allocating, freeing or acquiring a task lock in pick_next.
    completed: RBTree<()>,
}
impl<V> RunQueue<V> {
    pub const fn new() -> Self {
        Self {
            ready: RBTree::new(),
            minimum: 0,
            delayed: RBTree::new(),
            completed: RBTree::new(),
        }
    }
    pub fn weight(&self, current: Option<&Node<V>>) -> u64 {
        self.ready.weight() + self.delayed.weight() + current.map_or(0, |n| u64::from(n.weight))
    }
    pub fn virtual_time(&self, current: Option<&Node<V>>) -> i128 {
        let weight = self.weight(current);
        if weight == 0 {
            return self.minimum;
        }
        let sum = self.ready.weighted_sum()
            + self.delayed.weighted_sum()
            + current.map_or(0, |n| n.vruntime * i128::from(n.weight));
        sum.div_euclid(i128::from(weight))
    }
    pub fn update_minimum(&mut self, current: Option<&Node<V>>) {
        let value = match (self.ready.minimum_vruntime(), current) {
            (Some(min), Some(n)) => min.min(n.vruntime),
            (Some(min), None) => min,
            (None, Some(n)) => n.vruntime,
            (None, None) => return,
        };
        self.minimum = self.minimum.max(
            self.delayed
                .minimum_vruntime()
                .map_or(value, |v| v.min(value)),
        );
    }
    pub fn renew(node: &mut Node<V>) {
        node.protected = false;
        node.wake_request = false;
        node.remaining_ns = node.slice_ns;
        node.deadline = node.vruntime
            + i128::from(node.slice_ns) * i128::from(NICE_0_WEIGHT) / i128::from(node.weight);
        node.key.0 = node.deadline;
    }
    pub fn account(node: &mut Node<V>, delta_ns: u64) {
        let scaled = u128::from(delta_ns) * u128::from(NICE_0_WEIGHT) + u128::from(node.remainder);
        node.vruntime += (scaled / u128::from(node.weight)) as i128;
        node.remainder = (scaled % u128::from(node.weight)) as u64;
        node.remaining_ns = node.remaining_ns.saturating_sub(delta_ns);
        if node.remaining_ns == 0 {
            Self::renew(node);
        }
    }
    pub fn save_lag(&self, node: &mut Node<V>, other_current: Option<&Node<V>>) {
        // Include the departing entity even if the caller has detached current.
        let weight = self.weight(other_current) + u64::from(node.weight);
        let sum = self.ready.weighted_sum()
            + self.delayed.weighted_sum()
            + other_current.map_or(0, |n| n.vruntime * i128::from(n.weight))
            + node.vruntime * i128::from(node.weight);
        let bound = i128::from((2 * node.slice_ns).max(1_000_000)) * i128::from(NICE_0_WEIGHT)
            / i128::from(node.weight);
        node.lag = (sum.div_euclid(i128::from(weight)) - node.vruntime).clamp(-bound, bound);
    }
    pub fn place(&self, node: &mut Node<V>, current: Option<&Node<V>>, fresh: bool) {
        let weight = self.weight(current);
        let virtual_time = self.virtual_time(current);
        let lag = if fresh || weight == 0 {
            0
        } else {
            // Adding w changes V; compensate by (W+w)/W to preserve V-v.
            node.lag * i128::from(weight + u64::from(node.weight)) / i128::from(weight)
        };
        let request_left = node.deadline - node.vruntime;
        node.vruntime = virtual_time - lag;
        if fresh || node.remaining_ns == 0 {
            Self::renew(node);
        } else {
            node.deadline = node.vruntime + request_left;
            node.key.0 = node.deadline;
        }
    }
    /// Delay only negative-lag sleepers. The shadow contributes to V but
    /// never to runnable load, migration candidates or the runnable count.
    pub fn sleep(&mut self, node: &mut Node<V>) {
        self.save_lag(node, None);
        if node.lag >= 0 {
            return;
        }
        let mut shadow = node.shadow.take().expect("missing sleep record");
        shadow.key = (node.deadline, node.key.1);
        shadow.vruntime = node.vruntime;
        shadow.weight = node.weight;
        self.delayed.insert(shadow);
    }

    pub fn wake(&mut self, node: &mut Node<V>, current: Option<&Node<V>>) {
        let key = (node.deadline, node.key.1);
        let v = self.virtual_time(current);
        if let Some(record) = self.delayed.remove(key) {
            // DELAY_ZERO: an early wake retains debt but never earns
            // positive credit while waiting for final dequeue.
            node.lag = (v - node.vruntime).clamp(node.lag, 0);
            node.shadow = Some(record);
        } else {
            node.lag = 0;
            node.shadow = Some(self.completed.remove(key).expect("lost sleep record"));
        }
    }

    /// Use runnable demand (including time waiting for a CPU) so contention
    /// alone cannot make a CPU-bound task look like a short sleeper. Shorten
    /// only the unconsumed part of this request. The next renewal restores
    /// the normal slice, and neither lag nor vruntime receives a bonus.
    pub fn wake_request(node: &mut Node<V>) {
        let demand = u64::from(node.pelt.runnable_avg).clamp(256, 1024);
        let budget = node.slice_ns * demand / 1024;
        if budget < node.remaining_ns {
            node.wake_request = true;
            node.remaining_ns = budget;
            node.deadline = node.vruntime
                + i128::from(budget) * i128::from(NICE_0_WEIGHT) / i128::from(node.weight);
            node.key.0 = node.deadline;
        }
    }

    pub fn preempts(&self, waking: &Node<V>, current: &mut Node<V>) -> bool {
        let v = self.virtual_time(Some(current));
        if waking.vruntime > v {
            return false;
        }
        if (waking.slice_ns < current.slice_ns
            || (waking.wake_request && waking.remaining_ns < current.remaining_ns))
            && (waking.deadline < current.deadline || current.vruntime > v)
        {
            current.protected = false;
        }
        (current.vruntime > v || (!current.protected && waking.deadline < current.deadline))
            && self
                .ready
                .eligible(v)
                .is_some_and(|best| best.key == waking.key)
    }

    pub fn complete_delayed(&mut self) {
        loop {
            let v = self.virtual_time(None);
            let live = self.ready.eligible(v).map(|n| n.key);
            let delayed = self.delayed.eligible(v).map(|n| n.key);
            if let Some(key) = delayed
                && live.is_none_or(|k| key < k)
            {
                let record = self.delayed.remove(key).unwrap();
                self.completed.insert(record);
                continue;
            }
            break;
        }
    }
    pub fn pick_next(&mut self) -> Option<Box<Node<V>>> {
        self.complete_delayed();
        let key = self.ready.eligible(self.virtual_time(None))?.key;
        let mut next = self.ready.remove(key)?;
        next.protected = true;
        Some(next)
    }
}

pub fn nice_to_weight(nice: i32) -> u32 {
    const WEIGHTS: [u32; 40] = [
        88761, 71755, 56483, 46273, 36291, 29154, 23254, 18705, 14949, 11916, 9548, 7620, 6100,
        4904, 3906, 3121, 2501, 1991, 1586, 1277, 1024, 820, 655, 526, 423, 335, 272, 215, 172,
        137, 110, 87, 70, 56, 45, 36, 29, 23, 18, 15,
    ];
    WEIGHTS[(nice.clamp(-20, 19) + 20) as usize]
}

/*
 *
 *       src/sched/idle.rs
 *       Per-CPU idle loop with adaptive guest-side halt polling
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Idle loop modeled after Linux `do_idle`, `poll_idle` and the `haltpoll`
//! cpuidle governor.
//!
//! Waking a halted virtual CPU costs an IPI exit on the waker, a halt exit on
//! the target and a host scheduling round trip: several microseconds. When
//! recent halts ended quickly, the idle loop first watches the CPU's flag word
//! for a while. A waker sees `POLLING` and only sets `RESCHED`, without an IPI.
//!
//! The window adapts per CPU: it grows while halts are short and shrinks to
//! nothing within a few long ones, so an idle guest halts at once. Bare metal
//! never polls; `haltpoll=on|off` on the command line overrides detection.

use super::{Disposition, POLLING, RESCHED, dispatch, loadbalance, scheduler};
use crate::{arch, boot, smp, time};
use core::sync::atomic::Ordering;

/// Linux `guest_halt_poll_ns`: longest window, and the halt length above which
/// polling was not worth it.
const POLL_MAX_US: u64 = 200;
/// Linux `guest_halt_poll_grow_start`.
const POLL_START_US: u64 = 50;
/// Linux `POLL_IDLE_RELAX_COUNT`: flag checks between two clock reads.
const RELAX_COUNT: u32 = 200;

struct HaltPoll {
    enabled: bool,
    limit_us: u64,
}

impl HaltPoll {
    fn new() -> Self {
        let choice = boot::cmdline()
            .split_whitespace()
            .filter_map(|argument| argument.strip_prefix("haltpoll="))
            .next_back();
        Self {
            enabled: match choice {
                Some("on") => true,
                Some("off") => false,
                _ => crate::cpuid::has(crate::cpuid::Feature::Hypervisor),
            },
            limit_us: 0,
        }
    }

    /// Linux `adjust_poll_limit`, fed with the length of each halt.
    fn halted_for(&mut self, block_us: u64) {
        if !self.enabled {
            return;
        }
        if block_us > POLL_MAX_US {
            self.limit_us /= 2;
            if self.limit_us < POLL_START_US {
                self.limit_us = 0;
            }
        } else if block_us > self.limit_us {
            self.limit_us = (self.limit_us * 2).clamp(POLL_START_US, POLL_MAX_US);
        }
    }

    /// Watch for work for up to the current window. Enter and leave with
    /// interrupts masked; they are enabled in between.
    fn poll(&self, cpu: &super::Cpu) {
        if self.limit_us == 0 || cpu.flags.fetch_or(POLLING, Ordering::AcqRel) & RESCHED != 0 {
            cpu.flags.fetch_and(!POLLING, Ordering::AcqRel);
            return;
        }
        arch::enable_interrupts();
        let start = time::uptime_micros();
        let mut spins = 0;
        while cpu.flags.load(Ordering::Acquire) == POLLING {
            core::hint::spin_loop();
            spins += 1;
            if spins == RELAX_COUNT {
                spins = 0;
                if time::uptime_micros().saturating_sub(start) > self.limit_us {
                    break;
                }
            }
        }
        arch::disable_interrupts();
        // From here on a waker has to send an interrupt, which stays pending
        // until the halt; one that saw POLLING left RESCHED behind.
        cpu.flags.fetch_and(!POLLING, Ordering::AcqRel);
    }
}

pub(crate) fn idle_loop() -> ! {
    let mut haltpoll = HaltPoll::new();
    arch::disable_interrupts();
    let index = smp::current_cpu();
    let cpu = &scheduler().cpus[index];
    cpu.idle_loop.store(true, Ordering::Release);
    loop {
        arch::disable_interrupts();
        loadbalance::balance(scheduler(), index, true);
        if !cpu.need_resched() {
            haltpoll.poll(cpu);
        }
        if cpu.need_resched() {
            dispatch(cpu.queue.lock(), Disposition::Runnable, false);
            continue;
        }
        let start = time::uptime_micros();
        // Unmasks interrupts and halts atomically, so nothing is lost since
        // the check above. Handlers return here rather than rescheduling.
        arch::idle_wait();
        haltpoll.halted_for(time::uptime_micros().saturating_sub(start));
    }
}

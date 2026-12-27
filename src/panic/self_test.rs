/*
 *
 *       src/panic/self_test.rs
 *       Deliberate crashes that test the panic report
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! `selftest=crash-<kind>` ends the kernel in one of the ways it must be able
//! to report (Linux LKDTM). `tools/panic_test.py` boots each and checks what
//! reaches the serial port and the screen.

use super::{STEP, trace};
use crate::{arch, sched, smp, time};
use core::{
    hint::black_box,
    sync::atomic::{AtomicBool, Ordering},
};

static BROKEN_STEP: AtomicBool = AtomicBool::new(false);
static STUCK: AtomicBool = AtomicBool::new(false);

/// Fail while the calls are gathered, if asked to.
pub(super) fn before_step() {
    if STEP.load(Ordering::Relaxed) == 5 && BROKEN_STEP.load(Ordering::Relaxed) {
        crash_null();
    }
}

#[inline(never)]
fn crash_null() {
    // SAFETY: none, the address is not mapped. That is the point.
    unsafe { black_box(0x10 as *mut u64).write_volatile(1) }
}

#[inline(never)]
#[allow(unconditional_recursion)]
fn crash_overflow(depth: u64) -> u64 {
    let block = black_box([depth; 32]);
    crash_overflow(depth + 1) + block[(depth % 32) as usize]
}

pub fn run(kind: &str) {
    // Symbols and page tables answer questions without a lock.
    let mut name = super::Text::<160>::new();
    trace::describe(crash_null as *const () as u64 + 1, &mut name);
    #[cfg(feature = "kallsyms")]
    assert_eq!(name.as_str(), "panic::self_test::crash_null+0x1");
    assert!(crate::mm::vmm::mapped_lockless(&raw const STUCK as u64));
    assert!(!crate::mm::vmm::mapped_lockless(u64::MAX - 4095 - 7));

    match kind {
        "panic" => panic!("deliberate panic"),
        "null" => crash_null(),
        "nested" => {
            BROKEN_STEP.store(true, Ordering::Relaxed);
            panic!("deliberate panic with a broken report")
        }
        "overflow" => {
            black_box(crash_overflow(0));
        }
        "stuck" => {
            let other = (0..crate::boot::cpu_count())
                .find(|&cpu| cpu != smp::current_cpu() && smp::online(cpu))
                .expect("needs a second CPU");
            let _ = sched::spawn_on(
                other,
                || {
                    arch::disable_interrupts();
                    STUCK.store(true, Ordering::Release);
                    loop {
                        core::hint::spin_loop();
                    }
                },
                0,
            );
            let deadline = time::uptime_micros() + 5_000_000;
            while !STUCK.load(Ordering::Acquire) {
                assert!(
                    time::uptime_micros() < deadline,
                    "the other CPU is not stuck"
                );
                sched::sleep_micros(1000);
            }
            panic!("deliberate panic while a CPU is stuck")
        }
        other => panic!("unknown crash '{other}'"),
    }
}

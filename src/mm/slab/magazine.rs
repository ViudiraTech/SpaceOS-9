/*
 *
 *       src/mm/slab/magazine.rs
 *       Per-CPU object caches in front of the size classes
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Per-CPU object caches in front of the size classes.
//!
//! Each CPU keeps a small stack of free objects for every class (Bonwick's
//! magazines, Linux SLAB's `array_cache`). Allocating and freeing normally
//! touches only that stack; objects move to and from the class in batches. A
//! magazine has its own lock, uncontended in normal use, so that any CPU can
//! empty all of them when memory runs out.

use super::class::{self, CLASS_COUNT};
use crate::{arch, mm::pmm, smp::MAX_CPUS, sync::RawSpinLock};
use core::{
    mem::size_of,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
};

const SLOTS: usize = 32;
const BATCH: usize = 8;

/// Objects a magazine may hold: fewer large ones, to bound idle memory.
const LIMIT: [u8; CLASS_COUNT] = [32, 32, 32, 32, 32, 32, 32, 32, 16, 16, 16];

struct Stack {
    count: usize,
    objects: [*mut u8; SLOTS],
}

#[repr(align(64))]
struct Magazine(RawSpinLock<Stack>);

type CpuMagazines = [Magazine; CLASS_COUNT];
const _: () = assert!(size_of::<CpuMagazines>() <= pmm::PAGE_SIZE as usize);

static MAGAZINES: [AtomicPtr<CpuMagazines>; MAX_CPUS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS];
/// Set once CPU-local state can tell which magazines are ours.
static READY: AtomicBool = AtomicBool::new(false);

/// Create the magazines of every CPU. Call once the boot CPU knows its index;
/// other CPUs learn theirs before they first allocate. A CPU for which there
/// is no memory works without.
pub fn enable() {
    for slot in MAGAZINES.iter().take(crate::boot::cpu_count()) {
        let Some(physical) = pmm::alloc(1) else {
            break;
        };
        let magazines = pmm::phys_to_virt(physical) as *mut CpuMagazines;
        // SAFETY: a fresh frame, large and aligned enough, kept forever.
        unsafe {
            for index in 0..CLASS_COUNT {
                (&raw mut (*magazines)[index]).write(Magazine(RawSpinLock::new(Stack {
                    count: 0,
                    objects: [ptr::null_mut(); SLOTS],
                })));
            }
        }
        slot.store(magazines, Ordering::Release);
    }
    READY.store(true, Ordering::Release);
}

fn magazine(cpu: usize, index: usize) -> Option<&'static Magazine> {
    let magazines = MAGAZINES[cpu].load(Ordering::Acquire);
    // SAFETY: a published page of magazines is permanent.
    (!magazines.is_null()).then(|| unsafe { &(*magazines)[index] })
}

/// Run `operation` on this CPU's magazine with interrupts masked, or return
/// `None` where there is none.
#[inline]
fn with_local<T>(index: usize, operation: impl FnOnce(&mut Stack) -> T) -> Option<T> {
    if !READY.load(Ordering::Relaxed) {
        return None;
    }
    let flags = arch::irq_save();
    let result = arch::current_cpu_index()
        .and_then(|cpu| magazine(cpu, index))
        .map(|magazine| operation(&mut magazine.0.lock()));
    arch::irq_restore(flags);
    result
}

/// Allocate an object of class `index`, or null when memory ran out.
#[inline]
pub(super) fn alloc(index: usize) -> *mut u8 {
    let object = with_local(index, |stack| {
        if stack.count == 0 {
            stack.count = class::take(index, &mut stack.objects[..BATCH]);
        }
        stack.count = stack.count.checked_sub(1)?;
        Some(stack.objects[stack.count])
    });
    match object.flatten() {
        Some(object) => object,
        None => alloc_slow(index),
    }
}

#[cold]
fn alloc_slow(index: usize) -> *mut u8 {
    let mut object = [ptr::null_mut()];
    if class::take(index, &mut object) == 0 {
        shrink();
        class::take(index, &mut object);
    }
    object[0]
}

/// Free an object of class `index`.
#[inline]
pub(super) fn free(pointer: *mut u8, index: usize) {
    #[cfg(any(debug_assertions, feature = "boot-self-test"))]
    class::check_object(pointer, index);
    let mut cold = [ptr::null_mut(); BATCH];
    let mut full = false;
    let cached = with_local(index, |stack| {
        #[cfg(any(debug_assertions, feature = "boot-self-test"))]
        assert!(
            !stack.objects[..stack.count].contains(&pointer),
            "slab: double free of {pointer:p}"
        );
        if stack.count == LIMIT[index] as usize {
            // The lowest slots were freed longest ago and are cache cold.
            cold.copy_from_slice(&stack.objects[..BATCH]);
            stack.objects.copy_within(BATCH..stack.count, 0);
            stack.count -= BATCH;
            full = true;
        }
        stack.objects[stack.count] = pointer;
        stack.count += 1;
    });
    if cached.is_none() {
        class::put(index, &[pointer]);
    } else if full {
        class::put(index, &cold);
    }
}

/// Empty every magazine and return all empty slabs to the PMM. Returns the
/// number of frames.
pub fn shrink() -> usize {
    for cpu in 0..crate::boot::cpu_count() {
        for index in 0..CLASS_COUNT {
            let Some(magazine) = magazine(cpu, index) else {
                continue;
            };
            let mut objects = [ptr::null_mut(); SLOTS];
            let flags = arch::irq_save();
            let count = {
                let mut stack = magazine.0.lock();
                objects = core::mem::replace(&mut stack.objects, objects);
                core::mem::take(&mut stack.count)
            };
            arch::irq_restore(flags);
            if count != 0 {
                class::put(index, &objects[..count]);
            }
        }
    }
    class::shrink()
}

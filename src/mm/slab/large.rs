/*
 *
 *       src/mm/slab/large.rs
 *       Direct PMM backing for allocations larger than a slab slot
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Direct PMM backing for allocations larger than a slab slot.
//!
//! Such an allocation is a run of whole frames. The tag of its first frame
//! records the length, so the memory itself needs no header and stays page
//! aligned.

use crate::mm::pmm::{self, PAGE_SIZE};
use core::{alloc::Layout, ptr};

/// Marks a tag as the length of a large allocation, not the frame of a slab.
const LARGE: u32 = 1 << 31;

fn pages_for(size: usize) -> usize {
    size.div_ceil(PAGE_SIZE as usize)
}

fn alloc_run(pages: usize) -> Option<u64> {
    pmm::alloc(pages).or_else(|| {
        // Empty slabs may be what splits the free memory.
        super::shrink();
        pmm::alloc(pages)
    })
}

pub(super) fn alloc_large(layout: Layout) -> *mut u8 {
    let pages = pages_for(layout.size().max(1));
    // Extra frames to find an aligned start in; the unused ones go back.
    let slack = layout.align().div_ceil(PAGE_SIZE as usize) - 1;
    let Some(base) = pages
        .checked_add(slack)
        .filter(|&total| total < LARGE as usize)
        .and_then(alloc_run)
    else {
        return ptr::null_mut();
    };
    let align = (layout.align() as u64).max(PAGE_SIZE);
    // The direct map offset is aligned at least as much as any layout asks.
    let virtual_base = pmm::phys_to_virt(base) as u64;
    let head = ((virtual_base.next_multiple_of(align) - virtual_base) / PAGE_SIZE) as usize;
    let first = base + head as u64 * PAGE_SIZE;
    if head != 0 {
        pmm::free(base, head).expect("large allocation trim failed");
    }
    if slack != head {
        pmm::free(first + pages as u64 * PAGE_SIZE, slack - head)
            .expect("large allocation trim failed");
    }
    pmm::set_tag(first, LARGE | pages as u32);
    pmm::phys_to_virt(first) as *mut u8
}

/// Physical address and frame count of a live large allocation.
fn describe(pointer: *mut u8) -> (u64, usize) {
    let physical = (pointer as u64)
        .checked_sub(pmm::hhdm())
        .expect("large allocation outside the direct map");
    let tag = pmm::tag(physical);
    assert!(
        tag & LARGE != 0 && physical.is_multiple_of(PAGE_SIZE),
        "{pointer:p} is not a live large allocation"
    );
    (physical, (tag & !LARGE) as usize)
}

pub(super) fn free_large(pointer: *mut u8) {
    let (physical, pages) = describe(pointer);
    pmm::set_tag(physical, 0);
    pmm::free(physical, pages).expect("large PMM free failed");
}

/// Whether the allocation can take `size` bytes where it is without keeping
/// frames it no longer needs.
pub(super) fn fits(pointer: *mut u8, size: usize) -> bool {
    describe(pointer).1 == pages_for(size)
}

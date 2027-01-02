/*
 *
 *       src/mm/slab/mod.rs
 *       Kernel global allocator and slab class dispatch
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Kernel heap: per-CPU magazines over size-class slabs, and whole frames for
//! large allocations.
//!
//! Lock order: magazine, class, then the PMM's locks.

mod class;
mod large;
mod magazine;

use core::alloc::{GlobalAlloc, Layout};
pub use magazine::{enable as enable_magazines, shrink};

pub(crate) use class::payload_size;
pub struct KernelHeap;

#[global_allocator]
pub static HEAP: KernelHeap = KernelHeap;

// SAFETY: magazines and classes have IRQ-safe locks; the PMM owns the frames.
// Slabs and large allocations are disjoint runs of frames.
unsafe impl GlobalAlloc for KernelHeap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match class::class_for(layout) {
            Some(index) => magazine::alloc(index),
            None => large::alloc_large(layout),
        }
    }

    #[inline]
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        match class::class_for(layout) {
            Some(index) => magazine::free(pointer, index),
            None => large::free_large(pointer),
        }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller guarantees a valid new size for this alignment.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        let in_place = match (class::class_for(layout), class::class_for(new_layout)) {
            (Some(old), Some(new)) => old == new,
            (None, None) => large::fits(pointer, new_size),
            _ => false,
        };
        if in_place {
            return pointer;
        }
        // SAFETY: both blocks are live and distinct for the whole copy.
        unsafe {
            let fresh = self.alloc(new_layout);
            if !fresh.is_null() {
                core::ptr::copy_nonoverlapping(pointer, fresh, layout.size().min(new_size));
                self.dealloc(pointer, layout);
            }
            fresh
        }
    }
}

/*
 *
 *       src/mm/mod.rs
 *       Memory management subsystem organization
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

/// Free frames once the heap has returned what it only caches, for tests that
/// compare the count before and after.
pub fn settled_free_frames() -> usize {
    slab::shrink();
    pmm::stats().free
}

pub(crate) mod commit;
pub mod dma;
pub mod page_cache;
pub mod pmm;
#[cfg(feature = "boot-self-test")]
pub mod self_test;
pub mod slab;
pub mod vmm;

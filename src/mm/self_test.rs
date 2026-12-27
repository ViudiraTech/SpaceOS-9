/*
 *
 *       src/mm/self_test.rs
 *       Frame allocator and heap checks, single-threaded and under SMP load
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Frame allocator and heap checks, single-threaded and under SMP load.

use super::{pmm, settled_free_frames, slab};
use crate::{sched, sync::SpinLock, time};
use alloc::{alloc::alloc, alloc::dealloc, alloc::realloc, sync::Arc, vec::Vec};
use core::{
    alloc::Layout,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Runs on the boot CPU before other tasks exist, so frame counts are exact.
pub fn run_early() {
    frames();
    heap();
    crate::verbose::log(format_args!("mm: PMM and slab self-test passed"));
}

fn frames() {
    let before = settled_free_frames();
    // More than a CPU cache holds, so that it refills and drains.
    let mut held: Vec<u64> = (0..300).map(|_| pmm::alloc(1).unwrap()).collect();
    held.sort_unstable();
    assert!(
        held.windows(2).all(|pair| pair[0] != pair[1]),
        "frame allocated twice"
    );
    for &frame in &held {
        assert_eq!(pmm::refcount(frame), Ok(1));
    }
    for &frame in &held {
        pmm::free(frame, 1).unwrap();
        assert!(pmm::free(frame, 1).is_err(), "double free accepted");
        assert!(pmm::retain(frame, 1).is_err(), "free frame retained");
        assert!(pmm::release(frame, 1).is_err(), "free frame released");
    }
    drop(held);

    let shared = pmm::alloc(3).unwrap();
    pmm::retain(shared + pmm::PAGE_SIZE, 1).unwrap();
    assert!(pmm::free(shared, 3).is_err(), "partly shared span freed");
    assert_eq!(pmm::refcount(shared), Ok(1), "failed free changed a frame");
    assert!(pmm::pin(shared, 3));
    assert_eq!(pmm::refcount(shared), Ok(1), "pin counts as a reference");
    pmm::unpin(shared, 3);
    pmm::release(shared + pmm::PAGE_SIZE, 1).unwrap();
    pmm::free(shared, 3).unwrap();

    // Only PCs have memory at the bottom of the address space.
    let isa = pmm::alloc_below(2, 16 << 20);
    assert_eq!(isa.is_some(), cfg!(target_arch = "x86_64"));
    let low = pmm::alloc_below(2, 4 << 30).expect("no memory below 4 GiB");
    assert!(low + 2 * pmm::PAGE_SIZE <= 4 << 30);
    pmm::free(low, 2).unwrap();
    if let Some(isa) = isa {
        assert!(isa + 2 * pmm::PAGE_SIZE <= 16 << 20);
        pmm::free(isa, 2).unwrap();
    }
    // No block is this large: the allocator takes back the CPU caches, walks
    // all of memory and gives up. It used to do so with the pool still locked.
    assert!(pmm::alloc(pmm::stats().frames).is_none());
    assert_eq!(settled_free_frames(), before, "PMM leaked frames");
}

fn heap() {
    let before = settled_free_frames();
    let mut blocks: Vec<(usize, Layout)> = Vec::new();
    for size in [
        1, 8, 16, 17, 32, 33, 64, 65, 96, 97, 128, 129, 192, 193, 256, 257, 512, 1000, 1024, 2048,
        2049, 4096, 4097, 8192, 20000,
    ] {
        for align in [1, 8, 16, 32, 64, 128, 256, 512, 4096, 16384] {
            let layout = Layout::from_size_align(size, align).unwrap();
            for _ in 0..3 {
                // SAFETY: nonzero size.
                let pointer = unsafe { alloc(layout) };
                assert!(!pointer.is_null());
                assert_eq!(pointer as usize % align, 0, "misaligned {layout:?}");
                // SAFETY: the block has `size` bytes.
                unsafe { pointer.write_bytes(blocks.len() as u8, size) };
                blocks.push((pointer as usize, layout));
            }
        }
    }
    for (index, &(address, layout)) in blocks.iter().enumerate() {
        // SAFETY: a live block filled above.
        let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, layout.size()) };
        assert!(
            bytes.iter().all(|&byte| byte == index as u8),
            "blocks overlap at {layout:?}"
        );
    }
    // Free every other block first, so slabs go through partial states.
    for start in 0..2 {
        for &(address, layout) in blocks.iter().skip(start).step_by(2) {
            // SAFETY: each block is freed once with its layout.
            unsafe { dealloc(address as *mut u8, layout) };
        }
    }
    drop(blocks);

    // Contents survive moves between classes and into large allocations.
    let mut layout = Layout::from_size_align(24, 8).unwrap();
    // SAFETY: sizes are nonzero and each layout is the current one.
    unsafe {
        let mut pointer = alloc(layout);
        pointer.write_bytes(0x5a, 24);
        assert_eq!(realloc(pointer, layout, 32), pointer, "same class moved");
        layout = Layout::from_size_align(32, 8).unwrap();
        for size in [100, 4000, 5000, 8000, 60000, 3000, 24] {
            pointer = realloc(pointer, layout, size);
            layout = Layout::from_size_align(size, 8).unwrap();
            assert!((0..24).all(|index| *pointer.add(index) == 0x5a));
        }
        dealloc(pointer, layout);
    }
    assert_eq!(settled_free_frames(), before, "heap leaked frames");
}

const ROUNDS: usize = 4000;

struct Exchange {
    /// Blocks handed from one CPU to be freed by another: address, size, seed.
    blocks: SpinLock<Vec<(usize, usize, u8)>>,
    /// Frames every worker retains and releases concurrently.
    frames: Vec<u64>,
    done: AtomicUsize,
}

/// Every CPU allocates, checks and frees blocks and frames, half of them
/// allocated by another CPU, while the caches are drained under them.
pub fn run_late() {
    let workers = sched::cpu_count();
    let exchange = Arc::new(Exchange {
        blocks: SpinLock::new(Vec::with_capacity(256)),
        frames: (0..8).map(|_| pmm::alloc(1).unwrap()).collect(),
        done: AtomicUsize::new(0),
    });
    for cpu in 0..workers {
        let exchange = exchange.clone();
        sched::spawn_on(cpu, move || worker(&exchange, cpu as u32), 0).unwrap();
    }
    let end = time::uptime_micros() + 120_000_000;
    while exchange.done.load(Ordering::Acquire) != workers {
        assert!(time::uptime_micros() < end, "mm stress test timed out");
        slab::shrink();
        sched::sleep_micros(500);
    }
    for (address, size, seed) in core::mem::take(&mut *exchange.blocks.lock()) {
        check_and_free(address, size, seed);
    }
    for &frame in &exchange.frames {
        assert_eq!(pmm::refcount(frame), Ok(1), "lost or extra reference");
        pmm::free(frame, 1).unwrap();
    }
    crate::verbose::log(format_args!("mm: SMP allocator stress passed"));
}

fn check_and_free(address: usize, size: usize, seed: u8) {
    // SAFETY: the block was allocated and filled by `worker` with this size,
    // and taking it out of the exchange made it ours.
    unsafe {
        let bytes = core::slice::from_raw_parts(address as *const u8, size);
        assert!(bytes.iter().all(|&byte| byte == seed), "heap block damaged");
        dealloc(
            address as *mut u8,
            Layout::from_size_align(size, 8).unwrap(),
        );
    }
}

fn worker(exchange: &Exchange, cpu: u32) {
    let mut random = 0x9e37_79b9u32.wrapping_mul(cpu + 1);
    let mut frames = Vec::with_capacity(100);
    for round in 0..ROUNDS {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        let size = 1 + random as usize % if round % 16 == 0 { 20000 } else { 1500 };
        let seed = random as u8;
        // SAFETY: nonzero size; the block is filled before it is shared.
        let address = unsafe {
            let pointer = alloc(Layout::from_size_align(size, 8).unwrap());
            assert!(!pointer.is_null());
            pointer.write_bytes(seed, size);
            pointer as usize
        };
        let other = {
            let mut blocks = exchange.blocks.lock();
            // Reserved capacity: pushing must not allocate under this lock.
            if blocks.len() < blocks.capacity() {
                blocks.push((address, size, seed));
            } else {
                drop(blocks);
                check_and_free(address, size, seed);
                blocks = exchange.blocks.lock();
            }
            let pick = random as usize % blocks.len().max(1);
            (blocks.len() > 32).then(|| blocks.swap_remove(pick))
        };
        if let Some((address, size, seed)) = other {
            check_and_free(address, size, seed);
        }
        let shared = exchange.frames[random as usize % exchange.frames.len()];
        pmm::retain(shared, 1).unwrap();
        if frames.len() == frames.capacity() {
            for frame in frames.drain(..) {
                pmm::release(frame, 1).unwrap();
            }
        }
        let frame = pmm::alloc(1).unwrap();
        assert_eq!(pmm::refcount(frame), Ok(1), "frame has another owner");
        frames.push(frame);
        pmm::release(shared, 1).unwrap();
    }
    for frame in frames {
        pmm::release(frame, 1).unwrap();
    }
    exchange.done.fetch_add(1, Ordering::Release);
}

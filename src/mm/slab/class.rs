/*
 *
 *       src/mm/slab/class.rs
 *       Size classes: slab pages, partial lists and slot accounting
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Size classes: slab pages, partial lists and slot accounting.
//!
//! A slab is a run of frames with a header, followed by equally sized objects
//! that a bitmap in the header tracks, so free objects hold no allocator data
//! a stray write could corrupt. Each class lists its slabs that have a free
//! object; full ones are on no list and return with their first free. Every
//! step is O(1).

use crate::{
    mm::pmm::{self, PAGE_SIZE},
    sync::SpinLock,
};
use core::{alloc::Layout, mem::size_of, ptr};

pub(super) const CLASS_COUNT: usize = 11;
/// Largest object served from slabs, and largest alignment.
pub(super) const MAX_SMALL: usize = 4096;
const SLAB_MAGIC: u64 = 0x534c_4142_5041_4745;
/// Slabs with free objects a class keeps before it returns an empty one, so
/// that a workload around a slab boundary does not allocate and free pages
/// all the time (Linux `MIN_PARTIAL`).
const MIN_PARTIAL: usize = 5;

struct ClassInfo {
    size: usize,
    /// Preferred frames per slab, leaving at least 7 objects in each.
    pages: usize,
    /// Fewest frames that hold an object, for when memory is fragmented.
    min_pages: usize,
}

const fn class(size: usize, pages: usize, min_pages: usize) -> ClassInfo {
    ClassInfo {
        size,
        pages,
        min_pages,
    }
}

static CLASSES: [ClassInfo; CLASS_COUNT] = [
    class(16, 1, 1),
    class(32, 1, 1),
    class(64, 1, 1),
    class(96, 1, 1),
    class(128, 1, 1),
    class(192, 1, 1),
    class(256, 1, 1),
    class(512, 2, 1),
    class(1024, 4, 1),
    class(2048, 8, 1),
    class(4096, 8, 2),
];

/// Class of `(needed - 1) / 16` up to 192 bytes, where the sizes are not all
/// powers of two (Linux `size_index`).
const SMALL_CLASS: [u8; 12] = [0, 1, 2, 2, 3, 3, 4, 4, 5, 5, 5, 5];

/// Header at the start of a slab. The class lock protects it once the slab is
/// published by handing out an object.
#[repr(C)]
struct Slab {
    magic: u64,
    next: *mut Slab,
    previous: *mut Slab,
    /// Bit `i` is set while object `i` is free.
    free: [u64; 4],
    class: u16,
    live: u16,
    capacity: u16,
    pages: u16,
    physical: u64,
}

struct Partial {
    head: *mut Slab,
    count: usize,
}

// SAFETY: the pointers name slabs in the direct map, reachable from any CPU,
// and the lock around `Partial` serializes their use.
unsafe impl Send for Partial {}

static PARTIAL: [SpinLock<Partial>; CLASS_COUNT] = [const {
    SpinLock::new(Partial {
        head: ptr::null_mut(),
        count: 0,
    })
}; CLASS_COUNT];

/// Class serving `layout`, or `None` for a large allocation. Depends on the
/// layout alone, so that freeing finds the same class.
#[inline]
pub(super) fn class_for(layout: Layout) -> Option<usize> {
    let needed = layout.size().max(1);
    if needed > MAX_SMALL || layout.align() > MAX_SMALL {
        return None;
    }
    let mut index = if needed <= 192 {
        SMALL_CLASS[(needed - 1) / 16] as usize
    } else {
        // 256 is class 6 and each following class doubles.
        (needed.next_power_of_two().trailing_zeros() as usize).max(8) - 2
    };
    // Objects are aligned to the lowest set bit of their size.
    while CLASSES[index].size & (layout.align() - 1) != 0 {
        index += 1;
    }
    Some(index)
}

#[inline]
pub(crate) fn payload_size(layout: Layout) -> usize {
    class_for(layout).map_or_else(|| layout.size().div_ceil(4096) * 4096, |i| CLASSES[i].size)
}
fn object_offset(size: usize) -> usize {
    size_of::<Slab>().next_multiple_of(size)
}

impl Partial {
    /// # Safety
    /// `slab` is live, of this class and on no list.
    unsafe fn push(&mut self, slab: *mut Slab) {
        // SAFETY: listed slabs stay live until removed under this lock.
        unsafe {
            (*slab).previous = ptr::null_mut();
            (*slab).next = self.head;
            if !self.head.is_null() {
                (*self.head).previous = slab;
            }
        }
        self.head = slab;
        self.count += 1;
    }

    /// # Safety
    /// `slab` is on this list.
    unsafe fn remove(&mut self, slab: *mut Slab) {
        // SAFETY: as in `push`.
        unsafe {
            let (previous, next) = ((*slab).previous, (*slab).next);
            if previous.is_null() {
                debug_assert!(self.head == slab);
                self.head = next;
            } else {
                (*previous).next = next;
            }
            if !next.is_null() {
                (*next).previous = previous;
            }
            (*slab).previous = ptr::null_mut();
            (*slab).next = ptr::null_mut();
        }
        self.count -= 1;
    }
}

impl Slab {
    /// Move free objects into `out` and return how many.
    fn take(&mut self, out: &mut [*mut u8]) -> usize {
        assert_eq!(self.magic, SLAB_MAGIC, "slab header overwritten");
        let size = CLASSES[self.class as usize].size;
        let base = ptr::from_mut(self) as usize + object_offset(size);
        let mut taken = 0;
        for (word, free) in self.free.iter_mut().enumerate() {
            while *free != 0 && taken < out.len() {
                let index = word * 64 + free.trailing_zeros() as usize;
                *free &= *free - 1;
                out[taken] = (base + index * size) as *mut u8;
                taken += 1;
            }
        }
        self.live += taken as u16;
        taken
    }

    fn is_full(&self) -> bool {
        self.live == self.capacity
    }

    /// Mark the object at `pointer` free.
    fn put(&mut self, pointer: *mut u8) {
        let size = CLASSES[self.class as usize].size;
        let base = ptr::from_mut(self) as usize + object_offset(size);
        let index = (pointer as usize).wrapping_sub(base) / size;
        assert!(
            index < self.capacity as usize && base + index * size == pointer as usize,
            "slab: {pointer:p} is not an object of size {size}"
        );
        let bit = 1u64 << (index % 64);
        assert!(
            self.free[index / 64] & bit == 0,
            "slab: double free of {pointer:p}"
        );
        self.free[index / 64] |= bit;
        self.live -= 1;
    }
}

/// Slab holding `pointer`, verified to be of class `index`.
fn slab_of(pointer: *mut u8, index: usize) -> *mut Slab {
    let physical = (pointer as u64)
        .checked_sub(pmm::hhdm())
        .expect("slab: pointer outside the direct map");
    let head = u64::from(pmm::tag(physical)) * PAGE_SIZE;
    assert!(
        head != 0 && head <= physical,
        "slab: {pointer:p} is not a heap object"
    );
    let slab = pmm::phys_to_virt(head) as *mut Slab;
    // SAFETY: the tag names the first frame of a live slab. Its magic and
    // class do not change while it has live objects, `pointer` being one.
    unsafe {
        assert_eq!((*slab).magic, SLAB_MAGIC, "slab: header overwritten");
        assert_eq!(
            (*slab).class as usize,
            index,
            "slab: {pointer:p} freed with a wrong layout"
        );
    }
    slab
}

fn new_slab(index: usize) -> Option<*mut Slab> {
    let info = &CLASSES[index];
    let (physical, pages) = match pmm::alloc_opportunistic(info.pages) {
        Some(physical) => (physical, info.pages),
        None => (pmm::alloc(info.min_pages)?, info.min_pages),
    };
    let capacity = (pages * PAGE_SIZE as usize - object_offset(info.size)) / info.size;
    let mut free = [0u64; 4];
    assert!(capacity <= free.len() * 64);
    for (word, bits) in free.iter_mut().enumerate() {
        *bits = match capacity.saturating_sub(word * 64) {
            0 => 0,
            count @ 1..64 => (1 << count) - 1,
            _ => u64::MAX,
        };
    }
    let slab = pmm::phys_to_virt(physical) as *mut Slab;
    // SAFETY: the PMM gave us these frames exclusively.
    unsafe {
        slab.write(Slab {
            magic: SLAB_MAGIC,
            next: ptr::null_mut(),
            previous: ptr::null_mut(),
            free,
            class: index as u16,
            live: 0,
            capacity: capacity as u16,
            pages: pages as u16,
            physical,
        });
    }
    for page in 0..pages as u64 {
        pmm::set_tag(physical + page * PAGE_SIZE, (physical / PAGE_SIZE) as u32);
    }
    Some(slab)
}

/// Return an empty, unlisted slab to the PMM.
fn delete_slab(slab: *mut Slab) {
    // SAFETY: nothing refers to the slab any more.
    let (physical, pages) = unsafe {
        debug_assert_eq!((*slab).live, 0);
        (*slab).magic = 0;
        ((*slab).physical, (*slab).pages as usize)
    };
    for page in 0..pages as u64 {
        pmm::set_tag(physical + page * PAGE_SIZE, 0);
    }
    pmm::free(physical, pages).expect("slab PMM free failed");
}

/// Delete slabs chained through `next`.
fn delete_chain(mut slab: *mut Slab) -> usize {
    let mut pages = 0;
    while !slab.is_null() {
        // SAFETY: the caller unlisted these empty slabs.
        let next = unsafe {
            pages += (*slab).pages as usize;
            (*slab).next
        };
        delete_slab(slab);
        slab = next;
    }
    pages
}

/// Take objects of class `index` into `out`. Returns how many, at least one
/// unless memory ran out.
pub(super) fn take(index: usize, out: &mut [*mut u8]) -> usize {
    let mut taken = 0;
    {
        let mut partial = PARTIAL[index].lock();
        while taken < out.len() && !partial.head.is_null() {
            let slab = partial.head;
            // SAFETY: listed slabs are live and the lock is held.
            unsafe {
                taken += (*slab).take(&mut out[taken..]);
                if (*slab).is_full() {
                    partial.remove(slab);
                }
            }
        }
    }
    if taken != 0 {
        return taken;
    }
    let Some(slab) = new_slab(index) else {
        return 0;
    };
    // SAFETY: no other CPU knows this slab yet.
    unsafe {
        taken = (*slab).take(out);
        if !(*slab).is_full() {
            PARTIAL[index].lock().push(slab);
        }
    }
    taken
}

/// Return `objects` of class `index`.
pub(super) fn put(index: usize, objects: &[*mut u8]) {
    let mut empty: *mut Slab = ptr::null_mut();
    {
        let mut partial = PARTIAL[index].lock();
        for &object in objects {
            let slab = slab_of(object, index);
            // SAFETY: a slab with a live object is live, and the lock is held.
            unsafe {
                let was_full = (*slab).is_full();
                (*slab).put(object);
                if was_full {
                    partial.push(slab);
                }
                if (*slab).live == 0 && partial.count > MIN_PARTIAL {
                    partial.remove(slab);
                    (*slab).next = empty;
                    empty = slab;
                }
            }
        }
    }
    delete_chain(empty);
}

/// Return every empty slab to the PMM. Returns the number of frames.
pub(super) fn shrink() -> usize {
    let mut pages = 0;
    for list in &PARTIAL {
        let mut empty: *mut Slab = ptr::null_mut();
        {
            let mut partial = list.lock();
            let mut slab = partial.head;
            while !slab.is_null() {
                // SAFETY: listed slabs are live and the lock is held.
                unsafe {
                    let next = (*slab).next;
                    if (*slab).live == 0 {
                        partial.remove(slab);
                        (*slab).next = empty;
                        empty = slab;
                    }
                    slab = next;
                }
            }
        }
        pages += delete_chain(empty);
    }
    pages
}

/// Whether `pointer` is a live object of class `index`, for debug checks.
#[cfg(any(debug_assertions, feature = "boot-self-test"))]
pub(super) fn check_object(pointer: *mut u8, index: usize) {
    slab_of(pointer, index);
}

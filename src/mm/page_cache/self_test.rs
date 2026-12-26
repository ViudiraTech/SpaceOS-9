/*
 *
 *       src/mm/page_cache/self_test.rs
 *       Page cache tests over a file system in memory
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{reclaim::reclaim_pages, *};
use core::sync::atomic::AtomicUsize;

const DEVICE: u64 = 0x7061_6765_5445_5354;

/// A file whose unwritten byte `i` of page `p` is `pattern(p, i)`.
struct Disk {
    reads: AtomicUsize,
    pages_read: AtomicUsize,
    failing: AtomicBool,
    /// Pages written, in order.
    log: SpinLock<Vec<u64>>,
    data: SpinLock<BTreeMap<u64, Vec<u8>>>,
}

fn pattern(page: u64, offset: usize) -> u8 {
    (page as u8).wrapping_mul(17).wrapping_add(3) ^ offset as u8
}

impl PageBacking for Arc<Disk> {
    fn read_pages(&self, index: u64, frames: &[u64]) -> Result<(), VfsError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.pages_read.fetch_add(frames.len(), Ordering::Relaxed);
        if self.failing.load(Ordering::Relaxed) {
            return Err(VfsError::IoError);
        }
        let data = self.data.lock();
        for (page, &frame) in (index..).zip(frames) {
            // SAFETY: the cache lends the frame for reading into it.
            let target = unsafe { frame_slice(frame) };
            match data.get(&page) {
                Some(bytes) => target.copy_from_slice(bytes),
                None => (0..PAGE_SIZE).for_each(|i| target[i] = pattern(page, i)),
            }
        }
        Ok(())
    }

    fn write_pages(&self, index: u64, frames: &[u64]) -> Result<(), VfsError> {
        if self.failing.load(Ordering::Relaxed) {
            return Err(VfsError::NoSpace);
        }
        for (page, &frame) in (index..).zip(frames) {
            // SAFETY: nobody writes the page during this test.
            let source = unsafe { frame_slice(frame) };
            self.data.lock().insert(page, source.to_vec());
            self.log.lock().push(page);
        }
        Ok(())
    }
}

fn file(ino: u64) -> (Arc<Mapping>, Arc<Disk>) {
    let disk = Arc::new(Disk {
        reads: AtomicUsize::new(0),
        pages_read: AtomicUsize::new(0),
        failing: AtomicBool::new(false),
        log: SpinLock::new(Vec::new()),
        data: SpinLock::new(BTreeMap::new()),
    });
    let backing = disk.clone();
    (Mapping::open(DEVICE, ino, || backing), disk)
}

fn read(mapping: &Arc<Mapping>, size: u64, offset: u64, length: usize) -> Vec<u8> {
    let mut buffer = alloc::vec![0xEE; length];
    let count = mapping
        .read(offset, &IoBuffer::output(&mut buffer), length, || size)
        .expect("page_cache: read failed");
    buffer.truncate(count);
    buffer
}

pub fn self_test() {
    // Pages of mounted file systems would be reclaimed in place of ours.
    while reclaim_pages(1024) > 0 {}
    let before = stats();
    crate::verbose::log(format_args!(
        "mm: page cache self-test starts with {} pages cached",
        before.cached_pages
    ));
    reading();
    writing();
    truncation();
    ranges();
    reclaim();
    let after = stats();
    assert_eq!(after.cached_pages, before.cached_pages, "page_cache: leak");
    assert_eq!(after.dirty_pages, before.dirty_pages);
    assert_eq!(
        REGISTRY
            .lock()
            .range((DEVICE, 0)..=(DEVICE, u64::MAX))
            .count(),
        0
    );
    crate::verbose::log(format_args!("mm: page cache self-test passed"));
}

fn reading() {
    let (mapping, disk) = file(1);
    let size = 200 * PAGE + 100;
    // Unaligned, across pages, a batch and a node.
    for (offset, length) in [(5, 10), (4090, 20), (60 * PAGE + 7, 20 * PAGE_SIZE)] {
        let data = read(&mapping, size, offset, length);
        assert_eq!(data.len(), length);
        for (i, &byte) in data.iter().enumerate() {
            let at = offset + i as u64;
            assert_eq!(byte, pattern(at / PAGE, (at % PAGE) as usize));
        }
    }
    assert_eq!(read(&mapping, size, size - 10, 50).len(), 10);
    assert_eq!(read(&mapping, size, size, 50).len(), 0);
    // A held page is the cache's own frame.
    let page = mapping.page(0).expect("cached page");
    assert_eq!(pmm::refcount(page.phys()), Ok(2));
    drop(page);
    mapping.destroy();

    // A sequential reader needs few requests, each larger than the last.
    let (mapping, disk_two) = file(2);
    for index in 0..128 {
        read(&mapping, 128 * PAGE, index * PAGE, PAGE_SIZE);
    }
    assert!(disk_two.reads.load(Ordering::Relaxed) <= 8);
    assert_eq!(disk_two.pages_read.load(Ordering::Relaxed), 128);
    mapping.destroy();

    // Random reads bring in just what they ask for.
    let (mapping, disk_three) = file(3);
    for index in [900, 100, 500, 300, 700] {
        read(&mapping, 1000 * PAGE, index * PAGE, PAGE_SIZE);
    }
    assert_eq!(disk_three.pages_read.load(Ordering::Relaxed), 5);
    // Errors are reported and leave nothing behind.
    disk_three.failing.store(true, Ordering::Relaxed);
    let mut byte = [0];
    assert_eq!(
        mapping.read(0, &IoBuffer::output(&mut byte), 1, || PAGE),
        Err(VfsError::IoError)
    );
    disk_three.failing.store(false, Ordering::Relaxed);
    assert_eq!(read(&mapping, PAGE, 0, 1), [pattern(0, 0)]);
    mapping.destroy();
    assert!(disk.reads.load(Ordering::Relaxed) > 0);
}

fn writing() {
    let (mapping, disk) = file(4);
    let mut size = 3 * PAGE;
    let mut ends = Vec::new();
    let mut write = |mapping: &Arc<Mapping>, offset: u64, data: &[u8]| {
        let result = mapping.write(offset, &IoBuffer::input(data), data.len(), size, |end| {
            ends.push(end);
            Ok(())
        });
        size = size.max(offset + data.len() as u64);
        result
    };
    // Partial pages keep what surrounds the write; whole pages are not read.
    assert_eq!(write(&mapping, 1024, &[0x5A; 6000]), Ok(6000));
    assert_eq!(disk.pages_read.load(Ordering::Relaxed), 2);
    assert_eq!(write(&mapping, 2 * PAGE, &[0x77; PAGE_SIZE]), Ok(PAGE_SIZE));
    // Beyond the end nothing is read either, and the gap is zero.
    assert_eq!(write(&mapping, 3 * PAGE + 10, &[0x11; 5]), Ok(5));
    assert_eq!(disk.pages_read.load(Ordering::Relaxed), 2);
    assert_eq!(ends, [3 * PAGE + 15]);
    assert_eq!(mapping.dirty.load(Ordering::Relaxed), 4);
    assert!(disk.log.lock().is_empty());

    assert_eq!(mapping.sync(), Ok(()));
    assert_eq!(*disk.log.lock(), [0, 1, 2, 3]);
    assert_eq!(mapping.dirty.load(Ordering::Relaxed), 0);
    {
        let data = disk.data.lock();
        assert_eq!(data[&0][1023], pattern(0, 1023));
        assert_eq!(data[&0][1024], 0x5A);
        assert_eq!(data[&1][2927], 0x5A);
        assert_eq!(data[&1][2928], pattern(1, 2928));
        assert_eq!(data[&2][4095], 0x77);
        assert_eq!(data[&3][9..16], [0, 0x11, 0x11, 0x11, 0x11, 0x11, 0]);
    }
    // Nothing is written twice.
    assert_eq!(mapping.sync(), Ok(()));
    assert_eq!(disk.log.lock().len(), 4);

    // A failed write is reported once, and the page is tried again.
    disk.failing.store(true, Ordering::Relaxed);
    mapping.mark_dirty(1, 1);
    flush_device(DEVICE);
    disk.failing.store(false, Ordering::Relaxed);
    assert_eq!(mapping.sync(), Err(VfsError::NoSpace));
    assert_eq!(mapping.sync(), Ok(()));
    assert_eq!(*disk.log.lock(), [0, 1, 2, 3, 1]);
    mapping.destroy();
}

fn truncation() {
    let (mapping, _) = file(5);
    read(&mapping, 70 * PAGE, 0, 70 * PAGE_SIZE);
    mapping.mark_dirty(0, 70);
    let size = PAGE + 100;
    let boundary = mapping.boundary(size).expect("boundary page");
    mapping.truncate(size);
    drop(boundary);
    assert_eq!(mapping.dirty.load(Ordering::Relaxed), 2);
    assert!(mapping.is_cached(1) && !mapping.is_cached(2) && !mapping.is_cached(69));
    let data = read(&mapping, 2 * PAGE, PAGE, PAGE_SIZE);
    assert_eq!(data[99], pattern(1, 99));
    assert!(data[100..].iter().all(|&byte| byte == 0));
    mapping.truncate(0);
    mapping.close();
}

fn ranges() {
    const WAIT_BEFORE: u32 = 1;
    const WRITE: u32 = 2;
    const WAIT_AFTER: u32 = 4;
    let (mapping, disk) = file(6);
    read(&mapping, 2 * PAGE, 0, 2 * PAGE_SIZE);
    mapping.mark_dirty(0, 2);
    // Unaligned, and only the first page.
    assert_eq!(mapping.sync_range(4095, 4095, WAIT_BEFORE), Ok(()));
    assert!(disk.log.lock().is_empty());
    assert_eq!(mapping.sync_range(4095, 4095, WRITE | WAIT_AFTER), Ok(()));
    assert_eq!(*disk.log.lock(), [0]);
    assert!(mapping.has_dirty(1) && !mapping.has_dirty(0));
    disk.failing.store(true, Ordering::Relaxed);
    assert_eq!(mapping.sync_range(4096, u64::MAX, WRITE), Ok(()));
    disk.failing.store(false, Ordering::Relaxed);
    assert_eq!(
        mapping.sync_range(4096, u64::MAX, WAIT_BEFORE),
        Err(VfsError::NoSpace)
    );
    assert_eq!(mapping.sync_range(0, u64::MAX, 7), Ok(()));
    assert_eq!(*disk.log.lock(), [0, 1]);
    mapping.destroy();
}

fn reclaim() {
    let (mapping, disk) = file(7);
    read(&mapping, 16 * PAGE, 0, 16 * PAGE_SIZE);
    // A page that someone uses stays; the rest goes.
    let held = mapping.page(0).expect("cached page");
    let free = pmm::stats().free;
    assert_eq!(reclaim_pages(15), 15);
    assert!(pmm::stats().free >= free + 15);
    assert!(mapping.is_cached(0));
    // A dirty page is written before it goes.
    mapping.mark_dirty(0, 1);
    drop(held);
    assert_eq!(reclaim_pages(1), 1);
    assert_eq!(*disk.log.lock(), [0]);
    assert!(!mapping.is_cached(0));
    mapping.close();
}

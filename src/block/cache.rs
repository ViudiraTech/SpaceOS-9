/*
 *
 *       src/block/cache.rs
 *       Write-through sector cache for block devices
 *
 *       2026/10/23 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Small cache for the metadata sectors that FAT and raw device access touch
//! over and over. File data belongs in the page cache instead.
//!
//! Writes go to the device first, so the cache never holds anything the device
//! does not, and dropping an entry loses nothing. Sectors are found through a
//! hash index and replaced by a clock. The cache is split in shards by sector
//! number; I/O happens without their locks. A write that overlaps a read from
//! the device could leave the older data in the cache; a per-shard count of
//! writes detects that, and the data read is then not cached.

use super::{BlockDevice, BlockError, SECTOR_SIZE};
use crate::{
    hashmap::{HashMap, Key, mix},
    sync::SpinLock,
};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

const SHARDS: usize = 16;
/// 512 KiB in all.
const SHARD_SECTORS: usize = 64;

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub writes: u64,
    pub flushes: u64,
    pub evictions: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Sector {
    dev_id: usize,
    lba: u64,
}

impl Key for Sector {
    fn hash(&self) -> u64 {
        mix((self.dev_id as u64).rotate_left(48) ^ self.lba)
    }
}

impl Sector {
    fn shard(&self) -> &'static SpinLock<Shard> {
        &CACHE[(self.hash() >> 32) as usize % SHARDS]
    }
}

struct Slot {
    sector: Sector,
    referenced: bool,
    data: [u8; SECTOR_SIZE],
}

struct Shard {
    index: HashMap<Sector, u32>,
    slots: Vec<Slot>,
    hand: usize,
    /// Writes that began or ended, for `read_sector`.
    writes: u64,
    stats: CacheStats,
}

impl Shard {
    const fn new() -> Self {
        Self {
            index: HashMap::new(),
            slots: Vec::new(),
            hand: 0,
            writes: 0,
            stats: CacheStats {
                hits: 0,
                misses: 0,
                writes: 0,
                flushes: 0,
                evictions: 0,
            },
        }
    }

    fn find(&mut self, sector: Sector) -> Option<&mut Slot> {
        let slot = *self.index.get(&sector)?;
        Some(&mut self.slots[slot as usize])
    }

    fn store(&mut self, sector: Sector, data: &[u8; SECTOR_SIZE]) {
        if let Some(slot) = self.find(sector) {
            slot.data = *data;
            return;
        }
        let slot = Slot {
            sector,
            referenced: false,
            data: *data,
        };
        let position = if self.slots.len() < SHARD_SECTORS {
            self.slots.push(slot);
            self.slots.len() - 1
        } else {
            // Ends at the latest when the hand comes round again.
            while core::mem::take(&mut self.slots[self.hand].referenced) {
                self.hand = (self.hand + 1) % SHARD_SECTORS;
            }
            let victim = self.hand;
            self.hand = (self.hand + 1) % SHARD_SECTORS;
            self.index.remove(&self.slots[victim].sector);
            self.slots[victim] = slot;
            self.stats.evictions += 1;
            victim
        };
        self.index.insert(sector, position as u32);
    }

    fn remove(&mut self, sector: Sector) {
        let Some(position) = self.index.remove(&sector) else {
            return;
        };
        self.slots.swap_remove(position as usize);
        if let Some(moved) = self.slots.get(position as usize) {
            self.index.insert(moved.sector, position);
        }
        if self.hand >= self.slots.len() {
            self.hand = 0;
        }
    }
}

static CACHE: [SpinLock<Shard>; SHARDS] = [const { SpinLock::new(Shard::new()) }; SHARDS];
static FLUSHES: AtomicU64 = AtomicU64::new(0);

/// Read a sector of a device with 512-byte blocks.
pub fn read_sector(
    dev_id: usize,
    dev: &Arc<dyn BlockDevice>,
    lba: u64,
    out: &mut [u8; SECTOR_SIZE],
) -> Result<(), BlockError> {
    let sector = Sector { dev_id, lba };
    let writes = {
        let mut shard = sector.shard().lock();
        if let Some(slot) = shard.find(sector) {
            slot.referenced = true;
            out.copy_from_slice(&slot.data);
            shard.stats.hits += 1;
            return Ok(());
        }
        shard.stats.misses += 1;
        shard.writes
    };
    dev.read_blocks(lba, 1, out)?;
    let mut shard = sector.shard().lock();
    if shard.writes == writes {
        shard.store(sector, out);
    }
    Ok(())
}

/// Read one block of any size; only sectors are cached.
pub fn read_block(
    dev_id: usize,
    dev: &Arc<dyn BlockDevice>,
    lba: u64,
    out: &mut [u8],
) -> Result<(), BlockError> {
    match <&mut [u8; SECTOR_SIZE]>::try_from(&mut *out) {
        Ok(sector) => read_sector(dev_id, dev, lba, sector),
        Err(_) => dev.read_blocks(lba, 1, out),
    }
}

/// Write a sector to a device with 512-byte blocks, and cache it.
pub fn write_sector(
    dev_id: usize,
    dev: &Arc<dyn BlockDevice>,
    lba: u64,
    data: &[u8; SECTOR_SIZE],
) -> Result<(), BlockError> {
    let sector = Sector { dev_id, lba };
    let begun = begin_write(sector);
    let result = dev.write_blocks(lba, 1, data);
    let mut shard = sector.shard().lock();
    // With an overlapping write, which data the device kept is unknown.
    if result.is_ok() && shard.writes == begun {
        shard.store(sector, data);
    }
    shard.writes += 1;
    shard.stats.writes += 1;
    result
}

/// From here on, what is on the device is uncertain: forget the sector, and
/// keep readers from caching it. Returns the shard's new count of writes.
fn begin_write(sector: Sector) -> u64 {
    let mut shard = sector.shard().lock();
    shard.writes += 1;
    shard.remove(sector);
    shard.writes
}

/// Write blocks of file data or other bulk past the cache, dropping what it has
/// of them.
pub fn write_blocks(
    dev_id: usize,
    dev: &Arc<dyn BlockDevice>,
    lba: u64,
    count: usize,
    data: &[u8],
) -> Result<(), BlockError> {
    bypass(dev_id, lba, count, || dev.write_blocks(lba, count, data))
}

/// Run `write`, which writes `count` sectors from `lba` on without the cache.
pub fn bypass<T>(dev_id: usize, lba: u64, count: usize, write: impl FnOnce() -> T) -> T {
    let sectors = lba..lba + count as u64;
    for lba in sectors.clone() {
        begin_write(Sector { dev_id, lba });
    }
    let result = write();
    for lba in sectors {
        // A read that started during the write must not be cached.
        begin_write(Sector { dev_id, lba });
    }
    result
}

/// Forget the sectors of a device.
pub fn invalidate_device(dev_id: usize) {
    for shard in &CACHE {
        let mut shard = shard.lock();
        shard.writes += 1;
        let gone: Vec<_> = shard
            .slots
            .iter()
            .map(|slot| slot.sector)
            .filter(|sector| sector.dev_id == dev_id)
            .collect();
        for sector in gone {
            shard.remove(sector);
        }
    }
}

pub fn record_flush() {
    FLUSHES.fetch_add(1, Ordering::Relaxed);
}

pub fn stats() -> CacheStats {
    let mut total = CacheStats {
        flushes: FLUSHES.load(Ordering::Relaxed),
        ..CacheStats::default()
    };
    for shard in &CACHE {
        let stats = shard.lock().stats;
        total.hits += stats.hits;
        total.misses += stats.misses;
        total.writes += stats.writes;
        total.evictions += stats.evictions;
    }
    total
}

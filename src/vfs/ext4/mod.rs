/*
 *
 *       src/vfs/ext4/mod.rs
 *       Read-write ext4 filesystem with extents, metadata checksums and jbd2
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! ext4 driver.
//!
//! Supported on disk: 4 KiB or smaller blocks, extents, 64bit, flex_bg,
//! metadata_csum (including the seed feature), huge_file, dir_nlink,
//! extra_isize, the jbd2 journal and the orphan list. Unknown INCOMPAT features
//! refuse the mount, unknown RO_COMPAT features force read-only.
//!
//! Directories created with `dir_index` (htree) support hash-indexed lookup
//! (`DX_HASH_HALF_MD4`, `DX_HASH_TEA`, `DX_HASH_LEGACY`) and cleanly convert
//! to e2fsck-clean linear directories on the first write mutation (including
//! multi-level `dx_node` trees and `metadata_csum` tail checksums). Extended
//! attributes (`xattr`) are stored both in-inode (ibody) and in external xattr
//! blocks (`i_file_acl`), with full `crc32c` checksums and journaling.
//!
//! Locking: one `Mutex` serializes all filesystem state. Journal commit runs
//! under it, in `data=ordered` mode. A filesystem operation may not fail after
//! it has started mutating metadata unless the mutation is self-consistent,
//! because the running transaction always commits as a whole.

mod format;
mod journal;

use self::format::*;
use self::journal::{Journal, JournalMap};
use crate::{
    block::{BlockDevice, SECTOR_SIZE},
    kinfo, kwarn,
    mm::page_cache,
    sync::{Mutex, MutexGuard, SpinLock},
    vfs::{DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static NEXT_EXT4_DEV_ID: AtomicU64 = AtomicU64::new(0xE400_0000_0000_0000);

const EXT4_SUPER_MAGIC: u64 = 0xEF53;
const READAHEAD_BLOCKS: u64 = 32;
const MAX_NAME: usize = 255;
/// Metadata blocks one operation may dirty before the transaction must commit.
const MAX_WRITE_CHUNK_BLOCKS: u64 = 2048;
const COMMIT_INTERVAL_MICROS: u64 = 5_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Extent {
    logical: u32,
    physical: u64,
    length: u32,
    unwritten: bool,
}

struct CacheEntry {
    data: alloc::boxed::Box<[u8]>,
    tick: u64,
    /// Modified by the running transaction: must not reach its final location.
    running: bool,
    /// Committed to the log: must reach its final location before a checkpoint.
    checkpoint: bool,
    /// File data waiting for write-out (`data=ordered`).
    data_dirty: bool,
}

struct BlockCache {
    entries: BTreeMap<u64, CacheEntry>,
    lru: BTreeMap<u64, u64>,
    tick: u64,
    limit: usize,
    hits: u64,
    misses: u64,
}

struct MemInode {
    raw: Vec<u8>,
    extents: Option<Vec<Extent>>,
    tree_blocks: Vec<u64>,
}

struct State {
    dev_id: u64,
    device: Arc<dyn BlockDevice>,
    geometry: Geometry,
    read_only: bool,
    aborted: bool,
    cache: BlockCache,
    journal: Option<Journal>,
    /// Metadata blocks of the running transaction.
    tx_blocks: BTreeSet<u64>,
    /// Committed metadata not yet written to its final location.
    checkpoint_blocks: BTreeSet<u64>,
    /// Dirty file data that must reach disk before the next commit.
    ordered: BTreeSet<u64>,
    revokes: BTreeSet<u64>,
    /// Blocks freed by the running transaction. Reusing one before commit could
    /// overwrite data a crash would still need.
    pending_free: BTreeSet<u64>,
    dirty_block_bitmaps: BTreeSet<u32>,
    dirty_inode_bitmaps: BTreeSet<u32>,
    dirty_groups: BTreeSet<u32>,
    super_dirty: bool,
    inodes: BTreeMap<u32, MemInode>,
    free_blocks: u64,
    free_inodes: u32,
    last_group: u32,
    tx_started_micros: u64,
    commits: u64,
}

pub struct Ext4Fs {
    st_dev: u64,
    dev_id: u64,
    read_only: bool,
    state: Mutex<State>,
    geometry: Geometry,
    handles: SpinLock<BTreeMap<u32, Weak<Ext4Inode>>>,
    /// Inodes whose final handle dropped with no links left. Freed from task
    /// context because `Drop` may run where sleeping is not allowed.
    reap: SpinLock<Vec<u32>>,
    self_ref: SpinLock<Weak<Ext4Fs>>,
    flusher_started: AtomicBool,
}

impl Drop for Ext4Fs {
    fn drop(&mut self) {
        page_cache::invalidate_device(self.dev_id);
    }
}

struct Ext4PageWriteback {
    fs: Weak<Ext4Fs>,
    ino: u32,
}

impl page_cache::PageWriteback for Ext4PageWriteback {
    fn write_page(&self, index: u64, data: &[u8; page_cache::PAGE_SIZE]) -> Result<(), VfsError> {
        let Some(fs) = self.fs.upgrade() else {
            return Ok(());
        };
        fs.write_page_raw(self.ino, index, data)
    }
}

// Hold both the inode and a cache pin for the lifetime of a shared PTE.
// Cloning a mapping on fork clones the Arc, so the last unmap releases it.
struct SharedPage {
    inode: Arc<Ext4Inode>,
    page: page_cache::CachedPage,
}
impl Drop for SharedPage {
    fn drop(&mut self) {
        page_cache::unpin_page(self.page.key());
    }
}
impl Inode for SharedPage {
    fn metadata(&self) -> Result<Stat, VfsError> {
        self.inode.metadata()
    }
}

impl Ext4Inode {
    /// Called before reacquiring the address space lock; disk I/O can sleep.
    pub(crate) fn shared_read_page(
        self: &Arc<Self>,
        offset: u64,
    ) -> Result<(u64, Arc<dyn Inode>), VfsError> {
        if offset >= self.metadata()?.size {
            return Err(VfsError::Fault);
        }
        let index = offset / page_cache::PAGE_SIZE as u64;
        let key = page_cache::PageKey::new(self.fs.device_id(), self.ino.into(), index);
        loop {
            let page = page_cache::get_or_load_retained(key, |buf| {
                self.fs.read_page_raw(self.ino, index, buf)
            })?;
            if !page_cache::pin_page(key) {
                continue;
            }
            if page_cache::lookup(key) == Some(page.phys()) {
                return Ok((
                    page.phys(),
                    Arc::new(SharedPage {
                        inode: self.clone(),
                        page,
                    }),
                ));
            }
            page_cache::unpin_page(key);
        }
    }
}

pub struct Ext4Inode {
    fs: Arc<Ext4Fs>,
    ino: u32,
    kind: InodeKind,
    wb_registered: AtomicBool,
}

fn now_seconds() -> u64 {
    crate::time::realtime_micros() / 1_000_000
}

fn file_type_of(kind: InodeKind) -> u8 {
    match kind {
        InodeKind::Regular => FT_REG,
        InodeKind::Directory => FT_DIR,
        InodeKind::CharDevice => FT_CHR,
        InodeKind::BlockDevice => FT_BLK,
        InodeKind::Fifo => FT_FIFO,
        InodeKind::Socket => FT_SOCK,
        InodeKind::Symlink => FT_SYMLINK,
    }
}

fn kind_from_mode(mode: u16) -> Result<InodeKind, VfsError> {
    Ok(match mode & S_IFMT {
        S_IFREG => InodeKind::Regular,
        S_IFDIR => InodeKind::Directory,
        S_IFCHR => InodeKind::CharDevice,
        S_IFBLK => InodeKind::BlockDevice,
        S_IFIFO => InodeKind::Fifo,
        S_IFSOCK => InodeKind::Socket,
        S_IFLNK => InodeKind::Symlink,
        _ => return Err(VfsError::IoError),
    })
}

fn mode_type(kind: InodeKind) -> u16 {
    match kind {
        InodeKind::Regular => S_IFREG,
        InodeKind::Directory => S_IFDIR,
        InodeKind::CharDevice => S_IFCHR,
        InodeKind::BlockDevice => S_IFBLK,
        InodeKind::Fifo => S_IFIFO,
        InodeKind::Socket => S_IFSOCK,
        InodeKind::Symlink => S_IFLNK,
    }
}

impl BlockCache {
    fn touch(&mut self, block: u64) {
        if let Some(entry) = self.entries.get_mut(&block) {
            self.lru.remove(&entry.tick);
            self.tick += 1;
            entry.tick = self.tick;
            self.lru.insert(self.tick, block);
        }
    }

    fn insert_clean(&mut self, block: u64, data: alloc::boxed::Box<[u8]>) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(old) = self.entries.insert(
            block,
            CacheEntry {
                data,
                tick,
                running: false,
                checkpoint: false,
                data_dirty: false,
            },
        ) {
            self.lru.remove(&old.tick);
        }
        self.lru.insert(tick, block);
    }

    fn remove(&mut self, block: u64) {
        if let Some(entry) = self.entries.remove(&block) {
            self.lru.remove(&entry.tick);
        }
    }
}

impl State {
    fn sectors_per_block(&self) -> usize {
        self.geometry.block_size / SECTOR_SIZE
    }

    fn device_read(&self, block: u64, count: usize, buffer: &mut [u8]) -> Result<(), VfsError> {
        let per = self.sectors_per_block();
        self.device
            .read_blocks(block * per as u64, count * per, buffer)
            .map_err(|_| VfsError::IoError)
    }

    fn device_write(&self, block: u64, count: usize, buffer: &[u8]) -> Result<(), VfsError> {
        let per = self.sectors_per_block();
        self.device
            .write_blocks(block * per as u64, count * per, buffer)
            .map_err(|_| VfsError::IoError)
    }

    fn check_block(&self, block: u64) -> Result<(), VfsError> {
        if block >= self.geometry.blocks_count {
            kwarn!("ext4: block {} beyond device", block);
            return Err(VfsError::IoError);
        }
        Ok(())
    }

    /// Drop clean blocks until the cache is back under its limit, writing dirty
    /// file data out where necessary. Metadata pinned by the journal stays.
    fn evict(&mut self) -> Result<(), VfsError> {
        while self.cache.entries.len() > self.cache.limit {
            let mut victim = None;
            let mut scanned = 0;
            for (&tick, &block) in self.cache.lru.iter() {
                scanned += 1;
                let entry = &self.cache.entries[&block];
                if !entry.running && !entry.checkpoint {
                    victim = Some((tick, block, entry.data_dirty));
                    break;
                }
                if scanned > 4096 {
                    break;
                }
            }
            let Some((_, block, dirty)) = victim else {
                return Ok(());
            };
            if dirty {
                let data = self.cache.entries[&block].data.clone();
                self.device_write(block, 1, &data)?;
                self.ordered.remove(&block);
            }
            self.cache.remove(block);
        }
        Ok(())
    }

    fn load(&mut self, block: u64) -> Result<(), VfsError> {
        self.check_block(block)?;
        if self.cache.entries.contains_key(&block) {
            self.cache.hits += 1;
            self.cache.touch(block);
            return Ok(());
        }
        self.cache.misses += 1;
        self.evict()?;
        let mut data = vec![0u8; self.geometry.block_size].into_boxed_slice();
        self.device_read(block, 1, &mut data)?;
        self.cache.insert_clean(block, data);
        Ok(())
    }

    /// Load a run of file blocks in one device request where possible.
    fn load_run(&mut self, block: u64, count: u64) -> Result<(), VfsError> {
        self.check_block(block)?;
        if self.cache.entries.contains_key(&block) {
            self.cache.hits += 1;
            self.cache.touch(block);
            return Ok(());
        }
        self.cache.misses += 1;
        self.evict()?;
        let mut run = 1;
        while run < count
            && block + run < self.geometry.blocks_count
            && !self.cache.entries.contains_key(&(block + run))
        {
            run += 1;
        }
        let size = self.geometry.block_size;
        let mut buffer = vec![0u8; size * run as usize];
        self.device_read(block, run as usize, &mut buffer)?;
        for index in 0..run as usize {
            let slice = &buffer[index * size..(index + 1) * size];
            self.cache
                .insert_clean(block + index as u64, slice.to_vec().into_boxed_slice());
        }
        Ok(())
    }

    fn read_block(&mut self, block: u64) -> Result<&[u8], VfsError> {
        self.load(block)?;
        Ok(&self.cache.entries[&block].data)
    }

    /// Writable view of a metadata block that joins the running transaction.
    fn modify(&mut self, block: u64) -> Result<&mut [u8], VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        self.load(block)?;
        self.pin(block);
        Ok(&mut self.cache.entries.get_mut(&block).unwrap().data)
    }

    /// Like `modify` for a newly allocated block whose old contents are garbage.
    fn modify_fresh(&mut self, block: u64) -> Result<&mut [u8], VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        self.check_block(block)?;
        self.cache.remove(block);
        let data = vec![0u8; self.geometry.block_size].into_boxed_slice();
        self.cache.insert_clean(block, data);
        self.pin(block);
        Ok(&mut self.cache.entries.get_mut(&block).unwrap().data)
    }

    fn pin(&mut self, block: u64) {
        let entry = self.cache.entries.get_mut(&block).unwrap();
        entry.running = true;
        // Journaling a block supersedes any previous revocation of it.
        self.revokes.remove(&block);
        if self.tx_blocks.is_empty() {
            self.tx_started_micros = crate::time::uptime_micros();
        }
        self.tx_blocks.insert(block);
    }

    // ------------------------------------------------------------------ groups

    fn desc_location(&self, group: u32) -> (u64, usize) {
        let geometry = &self.geometry;
        let block = geometry.first_data_block + 1 + u64::from(group / geometry.desc_per_block);
        let offset = (group % geometry.desc_per_block) as usize * geometry.desc_size;
        (block, offset)
    }

    fn desc(&mut self, group: u32) -> Result<Vec<u8>, VfsError> {
        let (block, offset) = self.desc_location(group);
        let size = self.geometry.desc_size;
        let raw = self.read_block(block)?;
        Ok(raw[offset..offset + size].to_vec())
    }

    fn desc_store(&mut self, group: u32, record: &[u8]) -> Result<(), VfsError> {
        let (block, offset) = self.desc_location(group);
        let raw = self.modify(block)?;
        raw[offset..offset + record.len()].copy_from_slice(record);
        self.dirty_groups.insert(group);
        Ok(())
    }

    fn desc_hi(&self) -> bool {
        self.geometry.desc_size >= 64
    }

    fn block_bitmap_of(&self, record: &[u8]) -> u64 {
        let high = if self.desc_hi() {
            le32(record, 0x20)
        } else {
            0
        };
        (u64::from(high) << 32) | u64::from(le32(record, 0))
    }

    fn inode_bitmap_of(&self, record: &[u8]) -> u64 {
        let high = if self.desc_hi() {
            le32(record, 0x24)
        } else {
            0
        };
        (u64::from(high) << 32) | u64::from(le32(record, 4))
    }

    fn inode_table_of(&self, record: &[u8]) -> u64 {
        let high = if self.desc_hi() {
            le32(record, 0x28)
        } else {
            0
        };
        (u64::from(high) << 32) | u64::from(le32(record, 8))
    }

    fn free_blocks_of(&self, record: &[u8]) -> u32 {
        let high = if self.desc_hi() {
            le16(record, 0x2C)
        } else {
            0
        };
        (u32::from(high) << 16) | u32::from(le16(record, 0x0C))
    }

    fn set_free_blocks(&self, record: &mut [u8], value: u32) {
        put16(record, 0x0C, value as u16);
        if self.desc_hi() {
            put16(record, 0x2C, (value >> 16) as u16);
        }
    }

    fn free_inodes_of(&self, record: &[u8]) -> u32 {
        let high = if self.desc_hi() {
            le16(record, 0x2E)
        } else {
            0
        };
        (u32::from(high) << 16) | u32::from(le16(record, 0x0E))
    }

    fn set_free_inodes(&self, record: &mut [u8], value: u32) {
        put16(record, 0x0E, value as u16);
        if self.desc_hi() {
            put16(record, 0x2E, (value >> 16) as u16);
        }
    }

    fn used_dirs_of(&self, record: &[u8]) -> u32 {
        let high = if self.desc_hi() {
            le16(record, 0x30)
        } else {
            0
        };
        (u32::from(high) << 16) | u32::from(le16(record, 0x10))
    }

    fn set_used_dirs(&self, record: &mut [u8], value: u32) {
        put16(record, 0x10, value as u16);
        if self.desc_hi() {
            put16(record, 0x30, (value >> 16) as u16);
        }
    }

    fn itable_unused_of(&self, record: &[u8]) -> u32 {
        let high = if self.desc_hi() {
            le16(record, 0x32)
        } else {
            0
        };
        (u32::from(high) << 16) | u32::from(le16(record, 0x1C))
    }

    fn set_itable_unused(&self, record: &mut [u8], value: u32) {
        put16(record, 0x1C, value as u16);
        if self.desc_hi() {
            put16(record, 0x32, (value >> 16) as u16);
        }
    }

    /// Synthesize the bitmap of a `BLOCK_UNINIT` group: only the superblock
    /// backup, group descriptors and this group's own metadata are in use.
    fn init_block_bitmap(&mut self, group: u32, record: &[u8], bitmap: &mut [u8]) {
        bitmap.fill(0);
        let geometry = self.geometry.clone();
        let first = geometry.group_first_block(group);
        let count = geometry.group_block_count(group);
        let set = |block: u64, map: &mut [u8]| {
            if block >= first && block < first + u64::from(count) {
                let bit = (block - first) as usize;
                map[bit / 8] |= 1 << (bit % 8);
            }
        };
        if geometry.group_has_super(group) {
            let mut block = first;
            set(block, bitmap);
            block += 1;
            for _ in 0..geometry.gdt_blocks() + u64::from(geometry.reserved_gdt) {
                set(block, bitmap);
                block += 1;
            }
        }
        set(self.block_bitmap_of(record), bitmap);
        set(self.inode_bitmap_of(record), bitmap);
        let table = self.inode_table_of(record);
        let table_blocks = (u64::from(geometry.inodes_per_group) * geometry.inode_size as u64)
            .div_ceil(geometry.block_size as u64);
        for index in 0..table_blocks {
            set(table + index, bitmap);
        }
        for bit in count as usize..geometry.block_size * 8 {
            bitmap[bit / 8] |= 1 << (bit % 8);
        }
    }

    fn block_bitmap(&mut self, group: u32) -> Result<(u64, Vec<u8>), VfsError> {
        let mut record = self.desc(group)?;
        let location = self.block_bitmap_of(&record);
        if le16(&record, 0x12) & BG_BLOCK_UNINIT != 0 {
            let mut fresh = vec![0u8; self.geometry.block_size];
            self.init_block_bitmap(group, &record, &mut fresh);
            let flags = le16(&record, 0x12) & !BG_BLOCK_UNINIT;
            put16(&mut record, 0x12, flags);
            self.desc_store(group, &record)?;
            self.modify_fresh(location)?.copy_from_slice(&fresh);
            self.dirty_block_bitmaps.insert(group);
            return Ok((location, fresh));
        }
        let data = self.read_block(location)?.to_vec();
        Ok((location, data))
    }

    fn inode_bitmap(&mut self, group: u32) -> Result<(u64, Vec<u8>), VfsError> {
        let mut record = self.desc(group)?;
        let location = self.inode_bitmap_of(&record);
        if le16(&record, 0x12) & BG_INODE_UNINIT != 0 {
            let size = self.geometry.block_size;
            let mut fresh = vec![0u8; size];
            for bit in self.geometry.inodes_per_group as usize..size * 8 {
                fresh[bit / 8] |= 1 << (bit % 8);
            }
            let flags = le16(&record, 0x12) & !BG_INODE_UNINIT;
            put16(&mut record, 0x12, flags);
            self.desc_store(group, &record)?;
            self.modify_fresh(location)?.copy_from_slice(&fresh);
            self.dirty_inode_bitmaps.insert(group);
            return Ok((location, fresh));
        }
        let data = self.read_block(location)?.to_vec();
        Ok((location, data))
    }

    /// Allocate up to `want` contiguous blocks close to `goal`.
    fn alloc_blocks(&mut self, goal: u64, want: u32) -> Result<(u64, u32), VfsError> {
        if self.free_blocks == 0 {
            return Err(VfsError::NoSpace);
        }
        let geometry = self.geometry.clone();
        let goal = goal
            .max(geometry.first_data_block)
            .min(geometry.blocks_count - 1);
        let start_group =
            ((goal - geometry.first_data_block) / u64::from(geometry.blocks_per_group)) as u32;
        for attempt in 0..geometry.group_count {
            let group = (start_group + attempt) % geometry.group_count;
            let record = self.desc(group)?;
            if self.free_blocks_of(&record) == 0 {
                continue;
            }
            let (location, bitmap) = self.block_bitmap(group)?;
            let first = geometry.group_first_block(group);
            let count = geometry.group_block_count(group) as usize;
            let begin = if attempt == 0 {
                (goal - first) as usize
            } else {
                0
            };
            for pass in 0..2 {
                let (low, high) = if pass == 0 {
                    (begin, count)
                } else {
                    (0, begin)
                };
                let mut bit = low;
                while bit < high {
                    if bitmap[bit / 8] == 0xFF && bit % 8 == 0 {
                        bit += 8;
                        continue;
                    }
                    let block = first + bit as u64;
                    if bitmap[bit / 8] & (1 << (bit % 8)) != 0 || self.pending_free.contains(&block)
                    {
                        bit += 1;
                        continue;
                    }
                    let mut run = 1u32;
                    while run < want
                        && bit + (run as usize) < count
                        && bitmap[(bit + run as usize) / 8] & (1 << ((bit + run as usize) % 8)) == 0
                        && !self.pending_free.contains(&(block + u64::from(run)))
                    {
                        run += 1;
                    }
                    let map = self.modify(location)?;
                    for index in bit..bit + run as usize {
                        map[index / 8] |= 1 << (index % 8);
                    }
                    self.dirty_block_bitmaps.insert(group);
                    let mut record = self.desc(group)?;
                    let free = self.free_blocks_of(&record) - run;
                    self.set_free_blocks(&mut record, free);
                    self.desc_store(group, &record)?;
                    self.free_blocks -= u64::from(run);
                    self.super_dirty = true;
                    for index in 0..u64::from(run) {
                        self.cache.remove(block + index);
                        self.ordered.remove(&(block + index));
                    }
                    return Ok((block, run));
                }
            }
        }
        Err(VfsError::NoSpace)
    }

    /// Return blocks to the allocator inside the running transaction.
    ///
    /// `metadata` blocks may have journaled copies, so a revoke record prevents
    /// replay from clobbering their next use.
    fn free_blocks_range(
        &mut self,
        start: u64,
        count: u32,
        metadata: bool,
    ) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let mut remaining = u64::from(count);
        let mut block = start;
        while remaining > 0 {
            if block < geometry.first_data_block || block >= geometry.blocks_count {
                return Err(VfsError::IoError);
            }
            let group =
                ((block - geometry.first_data_block) / u64::from(geometry.blocks_per_group)) as u32;
            let first = geometry.group_first_block(group);
            let bit = (block - first) as usize;
            let here = (u64::from(geometry.group_block_count(group)) - bit as u64).min(remaining);
            let (location, _) = self.block_bitmap(group)?;
            let map = self.modify(location)?;
            let mut freed = 0u32;
            for index in bit..bit + here as usize {
                if map[index / 8] & (1 << (index % 8)) != 0 {
                    map[index / 8] &= !(1 << (index % 8));
                    freed += 1;
                }
            }
            self.dirty_block_bitmaps.insert(group);
            let mut record = self.desc(group)?;
            let free = self.free_blocks_of(&record) + freed;
            self.set_free_blocks(&mut record, free);
            self.desc_store(group, &record)?;
            self.free_blocks += u64::from(freed);
            self.super_dirty = true;
            for index in 0..here {
                let target = block + index;
                self.pending_free.insert(target);
                self.ordered.remove(&target);
                self.tx_blocks.remove(&target);
                self.checkpoint_blocks.remove(&target);
                self.cache.remove(target);
                if metadata {
                    self.revokes.insert(target);
                }
            }
            block += here;
            remaining -= here;
        }
        Ok(())
    }

    fn alloc_inode(&mut self, parent: u32, directory: bool) -> Result<u32, VfsError> {
        if self.free_inodes == 0 {
            return Err(VfsError::NoSpace);
        }
        let geometry = self.geometry.clone();
        let start = (parent.max(1) - 1) / geometry.inodes_per_group;
        for attempt in 0..geometry.group_count {
            let group = (start + attempt) % geometry.group_count;
            let record = self.desc(group)?;
            if self.free_inodes_of(&record) == 0 {
                continue;
            }
            let (location, bitmap) = self.inode_bitmap(group)?;
            let reserved = if group == 0 {
                // First non-reserved inode is s_first_ino, always within group 0.
                self.first_ino()
            } else {
                0
            };
            for bit in reserved as usize..geometry.inodes_per_group as usize {
                if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
                    continue;
                }
                self.modify(location)?[bit / 8] |= 1 << (bit % 8);
                self.dirty_inode_bitmaps.insert(group);
                let mut record = self.desc(group)?;
                let free = self.free_inodes_of(&record) - 1;
                self.set_free_inodes(&mut record, free);
                if directory {
                    let used = self.used_dirs_of(&record) + 1;
                    self.set_used_dirs(&mut record, used);
                }
                // Inodes past "unused" are assumed uninitialized by fsck.
                let high_water = geometry.inodes_per_group - self.itable_unused_of(&record);
                if bit as u32 >= high_water {
                    let unused = geometry.inodes_per_group - bit as u32 - 1;
                    self.set_itable_unused(&mut record, unused);
                }
                self.desc_store(group, &record)?;
                self.free_inodes -= 1;
                self.super_dirty = true;
                return Ok(group * geometry.inodes_per_group + bit as u32 + 1);
            }
        }
        Err(VfsError::NoSpace)
    }

    fn first_ino(&mut self) -> u32 {
        let (block, offset) = self.super_location();
        match self.read_block(block) {
            Ok(raw) => le32(raw, offset + 0x54).max(11) - 1,
            Err(_) => 10,
        }
    }

    fn free_inode_bit(&mut self, ino: u32, directory: bool) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let group = (ino - 1) / geometry.inodes_per_group;
        let bit = ((ino - 1) % geometry.inodes_per_group) as usize;
        let (location, _) = self.inode_bitmap(group)?;
        let map = self.modify(location)?;
        if map[bit / 8] & (1 << (bit % 8)) == 0 {
            return Err(VfsError::IoError);
        }
        map[bit / 8] &= !(1 << (bit % 8));
        self.dirty_inode_bitmaps.insert(group);
        let mut record = self.desc(group)?;
        let free = self.free_inodes_of(&record) + 1;
        self.set_free_inodes(&mut record, free);
        if directory {
            let used = self.used_dirs_of(&record).saturating_sub(1);
            self.set_used_dirs(&mut record, used);
        }
        self.desc_store(group, &record)?;
        self.free_inodes += 1;
        self.super_dirty = true;
        Ok(())
    }

    fn super_location(&self) -> (u64, usize) {
        let size = self.geometry.block_size as u64;
        (SUPER_OFFSET / size, (SUPER_OFFSET % size) as usize)
    }

    // ------------------------------------------------------------------ inodes

    fn inode_location(&mut self, ino: u32) -> Result<(u64, usize), VfsError> {
        let geometry = self.geometry.clone();
        if ino == 0 || ino > geometry.inodes_count {
            return Err(VfsError::IoError);
        }
        let group = (ino - 1) / geometry.inodes_per_group;
        let index = ((ino - 1) % geometry.inodes_per_group) as usize;
        let record = self.desc(group)?;
        let table = self.inode_table_of(&record);
        let byte = index * geometry.inode_size;
        Ok((
            table + (byte / geometry.block_size) as u64,
            byte % geometry.block_size,
        ))
    }

    fn inode_mut(&mut self, ino: u32) -> Result<&mut MemInode, VfsError> {
        if !self.inodes.contains_key(&ino) {
            let (block, offset) = self.inode_location(ino)?;
            let size = self.geometry.inode_size;
            let raw = self.read_block(block)?[offset..offset + size].to_vec();
            self.inodes.insert(
                ino,
                MemInode {
                    raw,
                    extents: None,
                    tree_blocks: Vec::new(),
                },
            );
        }
        Ok(self.inodes.get_mut(&ino).unwrap())
    }

    fn inode_raw(&mut self, ino: u32) -> Result<&[u8], VfsError> {
        Ok(&self.inode_mut(ino)?.raw)
    }

    /// Persist an inode's raw record into the running transaction.
    fn inode_store(&mut self, ino: u32) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let (block, offset) = self.inode_location(ino)?;
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        inode_checksum_set(&geometry, ino, &mut memory.raw);
        let record = memory.raw.clone();
        let table = self.modify(block)?;
        table[offset..offset + record.len()].copy_from_slice(&record);
        Ok(())
    }

    fn inode_size(raw: &[u8]) -> u64 {
        (u64::from(le32(raw, 0x6C)) << 32) | u64::from(le32(raw, 4))
    }

    fn set_inode_size(raw: &mut [u8], size: u64) {
        put32(raw, 4, size as u32);
        put32(raw, 0x6C, (size >> 32) as u32);
    }

    /// `i_blocks` in filesystem-independent 512-byte units.
    fn inode_sectors(&self, raw: &[u8]) -> u64 {
        let value = (u64::from(le16(raw, 0x74)) << 32) | u64::from(le32(raw, 0x1C));
        if le32(raw, 0x20) & FL_HUGE_FILE != 0 {
            value * (self.geometry.block_size as u64 / 512)
        } else {
            value
        }
    }

    fn adjust_blocks(&mut self, ino: u32, delta_blocks: i64) -> Result<(), VfsError> {
        let per = (self.geometry.block_size / 512) as i64;
        let raw_view = self.inode_raw(ino)?.to_vec();
        let current = self.inode_sectors(&raw_view) as i64;
        let next = (current + delta_blocks * per).max(0) as u64;
        let raw = &mut self.inode_mut(ino)?.raw;
        let flags = le32(raw, 0x20) & !FL_HUGE_FILE;
        put32(raw, 0x20, flags);
        put32(raw, 0x1C, next as u32);
        put16(raw, 0x74, (next >> 32) as u16);
        Ok(())
    }

    fn set_times(raw: &mut [u8], atime: bool, mtime: bool, ctime: bool, now: u64) {
        let extra = (now >> 32) as u32 & 3;
        let has_extra = raw.len() > 128 && usize::from(le16(raw, 0x80)) + 128 >= 0x90;
        if atime {
            put32(raw, 0x08, now as u32);
            if has_extra {
                put32(raw, 0x8C, extra);
            }
        }
        if ctime {
            put32(raw, 0x0C, now as u32);
            if has_extra {
                put32(raw, 0x84, extra);
            }
        }
        if mtime {
            put32(raw, 0x10, now as u32);
            if has_extra {
                put32(raw, 0x88, extra);
            }
        }
    }

    fn decode_time(raw: &[u8], base: usize, extra: usize) -> (i64, i64) {
        let seconds = i64::from(le32(raw, base) as i32);
        if raw.len() > 128 && usize::from(le16(raw, 0x80)) + 128 >= extra + 4 {
            let bits = le32(raw, extra);
            (seconds + (i64::from(bits & 3) << 32), i64::from(bits >> 2))
        } else {
            (seconds, 0)
        }
    }

    fn stat(&mut self, ino: u32, dev: u64) -> Result<Stat, VfsError> {
        let raw = self.inode_raw(ino)?.to_vec();
        let mode = le16(&raw, 0);
        let kind = kind_from_mode(mode)?;
        let mut rdev = 0;
        if matches!(kind, InodeKind::CharDevice | InodeKind::BlockDevice) {
            let old = le32(&raw, INODE_BLOCK_OFFSET);
            let new = le32(&raw, INODE_BLOCK_OFFSET + 4);
            let encoded = if old != 0 { old } else { new };
            let major = u64::from((encoded >> 8) & 0xFFF);
            let minor = u64::from((encoded & 0xFF) | ((encoded >> 12) & 0xFFF00));
            rdev = crate::vfs::abi::makedev(major, minor);
        }
        let uid = u32::from(le16(&raw, 0x02)) | (u32::from(le16(&raw, 0x78)) << 16);
        let gid = u32::from(le16(&raw, 0x18)) | (u32::from(le16(&raw, 0x7A)) << 16);
        let (mtime, mtime_nsec) = Self::decode_time(&raw, 0x10, 0x88);
        let (atime, atime_nsec) = Self::decode_time(&raw, 0x08, 0x8C);
        let (ctime, ctime_nsec) = Self::decode_time(&raw, 0x0C, 0x84);
        Ok(Stat {
            dev,
            ino: u64::from(ino),
            kind,
            mode: u32::from(mode & 0o7777),
            nlink: u32::from(le16(&raw, 0x1A)),
            uid,
            gid,
            rdev,
            size: Self::inode_size(&raw),
            blksize: self.geometry.block_size as u64,
            blocks: self.inode_sectors(&raw),
            mtime,
            mtime_nsec,
            atime,
            atime_nsec,
            ctime,
            ctime_nsec,
        })
    }

    // ----------------------------------------------------------------- extents

    /// Parse the extent tree of `ino` into a sorted in-memory list.
    fn load_extents(&mut self, ino: u32) -> Result<(), VfsError> {
        let memory = self.inode_mut(ino)?;
        if memory.extents.is_some() {
            return Ok(());
        }
        let raw = memory.raw.clone();
        let flags = le32(&raw, 0x20);
        if flags & FL_INLINE_DATA != 0 {
            return Err(VfsError::NotSupported);
        }
        let mut extents = Vec::new();
        let mut tree_blocks = Vec::new();
        if flags & FL_EXTENTS != 0 {
            let root = raw[INODE_BLOCK_OFFSET..INODE_BLOCK_OFFSET + INODE_BLOCK_LEN].to_vec();
            self.walk_extents(&root, 0, &mut extents, &mut tree_blocks)?;
        } else {
            // Legacy block map from ext2/ext3 images: read-only access.
            self.load_block_map(&raw, &mut extents)?;
        }
        let memory = self.inode_mut(ino)?;
        memory.extents = Some(extents);
        memory.tree_blocks = tree_blocks;
        Ok(())
    }

    fn walk_extents(
        &mut self,
        node: &[u8],
        depth_guard: u32,
        extents: &mut Vec<Extent>,
        tree_blocks: &mut Vec<u64>,
    ) -> Result<(), VfsError> {
        if depth_guard > 5 || le16(node, 0) != EXTENT_MAGIC {
            kwarn!("ext4: corrupt extent node");
            return Err(VfsError::IoError);
        }
        let entries = usize::from(le16(node, 2));
        let depth = le16(node, 6);
        if 12 + entries * 12 > node.len() {
            return Err(VfsError::IoError);
        }
        for index in 0..entries {
            let offset = 12 + index * 12;
            if depth == 0 {
                let logical = le32(node, offset);
                let raw_length = u32::from(le16(node, offset + 4));
                let high = u64::from(le16(node, offset + 6));
                let low = u64::from(le32(node, offset + 8));
                let unwritten = raw_length > 32768;
                extents.push(Extent {
                    logical,
                    physical: (high << 32) | low,
                    length: if unwritten {
                        raw_length - 32768
                    } else {
                        raw_length
                    },
                    unwritten,
                });
            } else {
                let low = u64::from(le32(node, offset + 4));
                let high = u64::from(le16(node, offset + 8));
                let child = (high << 32) | low;
                tree_blocks.push(child);
                let block = self.read_block(child)?.to_vec();
                self.walk_extents(&block, depth_guard + 1, extents, tree_blocks)?;
            }
        }
        Ok(())
    }

    fn load_block_map(&mut self, raw: &[u8], extents: &mut Vec<Extent>) -> Result<(), VfsError> {
        let size = self.geometry.block_size;
        let per = size / 4;
        let total = Self::inode_size(raw).div_ceil(size as u64);
        let mut logical = 0u64;
        let push = |extents: &mut Vec<Extent>, logical: u64, physical: u64| {
            if physical == 0 {
                return;
            }
            if let Some(last) = extents.last_mut()
                && u64::from(last.logical) + u64::from(last.length) == logical
                && last.physical + u64::from(last.length) == physical
                && last.length < 32768
            {
                last.length += 1;
                return;
            }
            extents.push(Extent {
                logical: logical as u32,
                physical,
                length: 1,
                unwritten: false,
            });
        };
        for index in 0..12 {
            if logical >= total {
                return Ok(());
            }
            push(
                extents,
                logical,
                u64::from(le32(raw, INODE_BLOCK_OFFSET + index * 4)),
            );
            logical += 1;
        }
        fn descend(
            state: &mut State,
            block: u64,
            level: u32,
            logical: &mut u64,
            total: u64,
            per: usize,
            out: &mut dyn FnMut(u64, u64),
        ) -> Result<(), VfsError> {
            let span = (per as u64).pow(level);
            if block == 0 {
                *logical += span * per as u64;
                return Ok(());
            }
            let table = state.read_block(block)?.to_vec();
            for index in 0..per {
                if *logical >= total {
                    return Ok(());
                }
                let child = u64::from(le32(&table, index * 4));
                if level == 0 {
                    out(*logical, child);
                    *logical += 1;
                } else {
                    descend(state, child, level - 1, logical, total, per, out)?;
                }
            }
            Ok(())
        }
        for (slot, level) in [(12, 0u32), (13, 1), (14, 2)] {
            if logical >= total {
                break;
            }
            let root = u64::from(le32(raw, INODE_BLOCK_OFFSET + slot * 4));
            let mut sink = |at: u64, physical: u64| push(extents, at, physical);
            descend(self, root, level, &mut logical, total, per, &mut sink)?;
        }
        Ok(())
    }

    /// Map a logical block: `(physical start, blocks left in the extent)`.
    /// Holes and unwritten extents return `None` with the hole's known length.
    fn map_block(&mut self, ino: u32, logical: u32) -> Result<(Option<u64>, u32), VfsError> {
        self.load_extents(ino)?;
        let extents = self.inodes[&ino].extents.as_ref().unwrap();
        let index = extents.partition_point(|extent| extent.logical <= logical);
        if index > 0 {
            let extent = &extents[index - 1];
            let delta = logical - extent.logical;
            if delta < extent.length {
                let left = extent.length - delta;
                return Ok(if extent.unwritten {
                    (None, left)
                } else {
                    (Some(extent.physical + u64::from(delta)), left)
                });
            }
        }
        let gap = extents
            .get(index)
            .map(|extent| extent.logical - logical)
            .unwrap_or(u32::MAX);
        Ok((None, gap))
    }

    /// Serialize the in-memory extent list back into the inode and tree blocks.
    ///
    /// The tree is rebuilt whole and reuses its existing blocks, which keeps
    /// the code path for splits, merges and collapses single. Contiguous
    /// allocation keeps the extent count, and so the cost, small in practice.
    fn store_extents(&mut self, ino: u32) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let size = geometry.block_size;
        let tail = if geometry.metadata_csum() { 4 } else { 0 };
        let leaf_capacity = (size - 12 - tail) / 12;
        let index_capacity = leaf_capacity;
        let memory = self.inodes.get(&ino).ok_or(VfsError::IoError)?;
        let extents = memory.extents.clone().ok_or(VfsError::IoError)?;
        let generation = le32(&memory.raw, 0x64);
        let mut old_blocks = memory.tree_blocks.clone();
        let seed = inode_seed(&geometry, ino, generation);

        // Levels from the leaves upward: each entry is (first logical, block).
        let mut new_blocks: Vec<u64> = Vec::new();
        let mut root = vec![0u8; INODE_BLOCK_LEN];

        let write_header = |node: &mut [u8], entries: usize, max: usize, depth: u16| {
            put16(node, 0, EXTENT_MAGIC);
            put16(node, 2, entries as u16);
            put16(node, 4, max as u16);
            put16(node, 6, depth);
            put32(node, 8, 0);
        };
        let put_extent = |node: &mut [u8], index: usize, extent: &Extent| {
            let offset = 12 + index * 12;
            put32(node, offset, extent.logical);
            let length = if extent.unwritten {
                extent.length + 32768
            } else {
                extent.length
            };
            put16(node, offset + 4, length as u16);
            put16(node, offset + 6, (extent.physical >> 32) as u16);
            put32(node, offset + 8, extent.physical as u32);
        };

        if extents.len() <= 4 {
            write_header(&mut root, extents.len(), 4, 0);
            for (index, extent) in extents.iter().enumerate() {
                put_extent(&mut root, index, extent);
            }
        } else {
            let mut level: Vec<(u32, u64)> = Vec::new();
            for chunk in extents.chunks(leaf_capacity) {
                let block = self.tree_block(ino, &mut old_blocks, &mut new_blocks)?;
                let mut node = vec![0u8; size];
                write_header(&mut node, chunk.len(), leaf_capacity, 0);
                for (index, extent) in chunk.iter().enumerate() {
                    put_extent(&mut node, index, extent);
                }
                extent_checksum_set(&geometry, seed, &mut node);
                self.modify_fresh(block)?.copy_from_slice(&node);
                level.push((chunk[0].logical, block));
            }
            let mut depth = 1u16;
            while level.len() > 4 {
                let mut upper = Vec::new();
                for chunk in level.chunks(index_capacity) {
                    let block = self.tree_block(ino, &mut old_blocks, &mut new_blocks)?;
                    let mut node = vec![0u8; size];
                    write_header(&mut node, chunk.len(), index_capacity, depth);
                    for (index, &(logical, child)) in chunk.iter().enumerate() {
                        let offset = 12 + index * 12;
                        put32(&mut node, offset, logical);
                        put32(&mut node, offset + 4, child as u32);
                        put16(&mut node, offset + 8, (child >> 32) as u16);
                    }
                    extent_checksum_set(&geometry, seed, &mut node);
                    self.modify_fresh(block)?.copy_from_slice(&node);
                    upper.push((chunk[0].0, block));
                }
                level = upper;
                depth += 1;
            }
            write_header(&mut root, level.len(), 4, depth);
            for (index, &(logical, child)) in level.iter().enumerate() {
                let offset = 12 + index * 12;
                put32(&mut root, offset, logical);
                put32(&mut root, offset + 4, child as u32);
                put16(&mut root, offset + 8, (child >> 32) as u16);
            }
        }
        for block in old_blocks {
            self.free_blocks_range(block, 1, true)?;
            self.adjust_blocks(ino, -1)?;
        }
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        memory.raw[INODE_BLOCK_OFFSET..INODE_BLOCK_OFFSET + INODE_BLOCK_LEN].copy_from_slice(&root);
        memory.tree_blocks = new_blocks;
        Ok(())
    }

    fn tree_block(
        &mut self,
        ino: u32,
        old: &mut Vec<u64>,
        new: &mut Vec<u64>,
    ) -> Result<u64, VfsError> {
        let block = if let Some(block) = old.pop() {
            block
        } else {
            let goal = self.inode_goal(ino);
            let (block, _) = self.alloc_blocks(goal, 1)?;
            self.adjust_blocks(ino, 1)?;
            block
        };
        new.push(block);
        Ok(block)
    }

    fn inode_goal(&self, ino: u32) -> u64 {
        let geometry = &self.geometry;
        let group = (ino.max(1) - 1) / geometry.inodes_per_group;
        geometry.group_first_block(group)
    }

    /// Insert a mapping for a hole, merging with its neighbours where possible.
    fn extent_insert(&mut self, ino: u32, extent: Extent) -> Result<(), VfsError> {
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        let list = memory.extents.as_mut().ok_or(VfsError::IoError)?;
        let index = list.partition_point(|other| other.logical < extent.logical);
        list.insert(index, extent);
        let mut position = index.saturating_sub(1);
        while position + 1 < list.len() {
            let next = list[position + 1];
            let current = list[position];
            let total = current.length + next.length;
            if current.logical + current.length == next.logical
                && current.physical + u64::from(current.length) == next.physical
                && current.unwritten == next.unwritten
                && total <= 32768
            {
                list[position].length = total;
                list.remove(position + 1);
            } else if position >= index {
                break;
            } else {
                position += 1;
            }
        }
        Ok(())
    }

    /// Release every mapped block at or past logical block `from`.
    fn extent_truncate(&mut self, ino: u32, from: u32) -> Result<(), VfsError> {
        self.load_extents(ino)?;
        // Directory data blocks are journaled metadata. Freeing one without a
        // revoke lets a stale directory block be replayed over its next user.
        let metadata = le16(self.inode_raw(ino)?, 0) & S_IFMT == S_IFDIR;
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        let list = memory.extents.as_mut().ok_or(VfsError::IoError)?;
        let mut freed: Vec<(u64, u32)> = Vec::new();
        let mut kept = Vec::with_capacity(list.len());
        for extent in list.iter() {
            if extent.logical >= from {
                freed.push((extent.physical, extent.length));
            } else if extent.logical + extent.length > from {
                let keep = from - extent.logical;
                freed.push((extent.physical + u64::from(keep), extent.length - keep));
                let mut trimmed = *extent;
                trimmed.length = keep;
                kept.push(trimmed);
            } else {
                kept.push(*extent);
            }
        }
        *list = kept;
        let mut total = 0i64;
        for (start, count) in freed {
            self.free_blocks_range(start, count, metadata)?;
            total += i64::from(count);
        }
        self.adjust_blocks(ino, -total)?;
        self.store_extents(ino)
    }

    // ----------------------------------------------------------------- file I/O

    fn read_file(&mut self, ino: u32, offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        let size = Self::inode_size(self.inode_raw(ino)?);
        if offset >= size || buffer.is_empty() {
            return Ok(0);
        }
        let want = (size - offset).min(buffer.len() as u64) as usize;
        let block_size = self.geometry.block_size;
        let mut done = 0;
        while done < want {
            let position = offset + done as u64;
            let logical =
                u32::try_from(position / block_size as u64).map_err(|_| VfsError::IoError)?;
            let within = (position % block_size as u64) as usize;
            let chunk = (block_size - within).min(want - done);
            let (physical, left) = self.map_block(ino, logical)?;
            if let Some(physical) = physical {
                self.load_run(physical, u64::from(left).min(READAHEAD_BLOCKS))?;
                let data = &self.cache.entries[&physical].data;
                buffer[done..done + chunk].copy_from_slice(&data[within..within + chunk]);
            } else {
                buffer[done..done + chunk].fill(0);
            }
            done += chunk;
        }
        Ok(done)
    }

    fn write_file(&mut self, ino: u32, offset: u64, buffer: &[u8]) -> Result<usize, VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        let block_size = self.geometry.block_size;
        let chunk_limit = MAX_WRITE_CHUNK_BLOCKS as usize * block_size;
        let want = buffer.len().min(chunk_limit);
        let end = offset.checked_add(want as u64).ok_or(VfsError::NoSpace)?;
        let last_logical = (end - 1) / block_size as u64;
        if last_logical >= u64::from(u32::MAX) {
            return Err(VfsError::NoSpace);
        }
        self.load_extents(ino)?;
        let flags = le32(self.inode_raw(ino)?, 0x20);
        if flags & FL_EXTENTS == 0 {
            return Err(VfsError::NotSupported);
        }
        let old_size = Self::inode_size(self.inode_raw(ino)?);

        // Reserve all blocks first so ENOSPC leaves no half-applied write. A
        // short allocation still yields a valid, shorter write.
        let mut logical = (offset / block_size as u64) as u32;
        let mut allocated_any = false;
        let mut allocated_up_to = last_logical as u32 + 1;
        while u64::from(logical) <= last_logical {
            let (physical, left) = self.map_block(ino, logical)?;
            let remaining = (last_logical - u64::from(logical) + 1) as u32;
            if physical.is_some() {
                logical = logical.saturating_add(left.min(remaining).max(1));
                continue;
            }
            if self.extent_at(ino, logical).is_some() {
                self.split_unwritten(ino, logical)?;
                continue;
            }
            let want_run = left.min(remaining).min(32768).max(1);
            let goal = self.write_goal(ino, logical);
            let (block, got) = match self.alloc_blocks(goal, want_run) {
                Ok(value) => value,
                Err(VfsError::NoSpace) if u64::from(logical) * block_size as u64 > offset => {
                    allocated_up_to = logical;
                    break;
                }
                Err(error) => return Err(error),
            };
            self.extent_insert(
                ino,
                Extent {
                    logical,
                    physical: block,
                    length: got,
                    unwritten: false,
                },
            )?;
            self.adjust_blocks(ino, i64::from(got))?;
            for index in 0..u64::from(got) {
                // A partial first or last write must not expose old disk data,
                // even if this block is evicted before the copy below.
                let fresh = vec![0u8; block_size].into_boxed_slice();
                self.evict()?;
                self.cache.insert_clean(block + index, fresh);
                self.cache
                    .entries
                    .get_mut(&(block + index))
                    .unwrap()
                    .data_dirty = true;
                self.ordered.insert(block + index);
            }
            allocated_any = true;
            logical += got;
        }
        if allocated_any {
            self.store_extents(ino)?;
        }

        let writable_end = (u64::from(allocated_up_to) * block_size as u64).min(end);
        let total = (writable_end - offset) as usize;
        let mut done = 0;
        while done < total {
            let position = offset + done as u64;
            let logical = (position / block_size as u64) as u32;
            let within = (position % block_size as u64) as usize;
            let chunk = (block_size - within).min(total - done);
            let (physical, _) = self.map_block(ino, logical)?;
            let physical = physical.ok_or(VfsError::IoError)?;
            if chunk == block_size && !self.cache.entries.contains_key(&physical) {
                self.evict()?;
                self.cache
                    .insert_clean(physical, vec![0u8; block_size].into_boxed_slice());
            } else {
                self.load(physical)?;
            }
            self.cache.touch(physical);
            let entry = self.cache.entries.get_mut(&physical).unwrap();
            entry.data[within..within + chunk].copy_from_slice(&buffer[done..done + chunk]);
            entry.data_dirty = true;
            self.ordered.insert(physical);
            done += chunk;
        }
        let new_size = old_size.max(offset + done as u64);
        let now = now_seconds();
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        Self::set_inode_size(&mut memory.raw, new_size);
        Self::set_times(&mut memory.raw, false, true, true, now);
        self.inode_store(ino)?;
        Ok(done)
    }

    fn extent_at(&self, ino: u32, logical: u32) -> Option<Extent> {
        let extents = self.inodes.get(&ino)?.extents.as_ref()?;
        let index = extents.partition_point(|extent| extent.logical <= logical);
        (index > 0)
            .then(|| extents[index - 1])
            .filter(|extent| logical - extent.logical < extent.length)
    }

    /// Convert one block of a preallocated extent to written, zeroing it.
    fn split_unwritten(&mut self, ino: u32, logical: u32) -> Result<(), VfsError> {
        let extent = self.extent_at(ino, logical).ok_or(VfsError::IoError)?;
        let delta = logical - extent.logical;
        let list = self
            .inodes
            .get_mut(&ino)
            .ok_or(VfsError::IoError)?
            .extents
            .as_mut()
            .ok_or(VfsError::IoError)?;
        let index = list
            .iter()
            .position(|e| *e == extent)
            .ok_or(VfsError::IoError)?;
        list.remove(index);
        let mut insert_at = index;
        if delta > 0 {
            list.insert(
                insert_at,
                Extent {
                    length: delta,
                    ..extent
                },
            );
            insert_at += 1;
        }
        let physical = extent.physical + u64::from(delta);
        list.insert(
            insert_at,
            Extent {
                logical,
                physical,
                length: 1,
                unwritten: false,
            },
        );
        insert_at += 1;
        if delta + 1 < extent.length {
            list.insert(
                insert_at,
                Extent {
                    logical: logical + 1,
                    physical: physical + 1,
                    length: extent.length - delta - 1,
                    unwritten: true,
                },
            );
        }
        let size = self.geometry.block_size;
        self.evict()?;
        self.cache
            .insert_clean(physical, vec![0u8; size].into_boxed_slice());
        self.store_extents(ino)
    }

    fn write_goal(&self, ino: u32, logical: u32) -> u64 {
        if let Some(memory) = self.inodes.get(&ino)
            && let Some(extents) = memory.extents.as_ref()
        {
            let index = extents.partition_point(|extent| extent.logical < logical);
            if index > 0 {
                let previous = &extents[index - 1];
                return previous.physical + u64::from(previous.length);
            }
        }
        self.inode_goal(ino)
    }

    fn truncate_file(&mut self, ino: u32, size: u64) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        let block_size = self.geometry.block_size as u64;
        let old = Self::inode_size(self.inode_raw(ino)?);
        let flags = le32(self.inode_raw(ino)?, 0x20);
        if size < old {
            if flags & FL_EXTENTS == 0 {
                return Err(VfsError::NotSupported);
            }
            let within = (size % block_size) as usize;
            if within != 0 {
                let (physical, _) = self.map_block(ino, (size / block_size) as u32)?;
                if let Some(physical) = physical {
                    self.load(physical)?;
                    let entry = self.cache.entries.get_mut(&physical).unwrap();
                    entry.data[within..].fill(0);
                    entry.data_dirty = true;
                    self.ordered.insert(physical);
                }
            }
            self.extent_truncate(ino, size.div_ceil(block_size) as u32)?;
        }
        let now = now_seconds();
        let memory = self.inode_mut(ino)?;
        Self::set_inode_size(&mut memory.raw, size);
        Self::set_times(&mut memory.raw, false, true, true, now);
        self.inode_store(ino)
    }

    // -------------------------------------------------------------- directories

    /// Calls `visit(block index, physical, offset, inode, rec_len, name_len, ftype, name)`.
    fn dir_scan(
        &mut self,
        ino: u32,
        mut visit: impl FnMut(u32, u64, usize, u32, usize, u8, &[u8]) -> bool,
    ) -> Result<(), VfsError> {
        let block_size = self.geometry.block_size as u64;
        let size = Self::inode_size(self.inode_raw(ino)?);
        for index in 0..size / block_size {
            let (physical, _) = self.map_block(ino, index as u32)?;
            let Some(physical) = physical else {
                continue;
            };
            let raw = self.read_block(physical)?;
            let mut offset = 0usize;
            while offset + 8 <= raw.len() {
                let inode = le32(raw, offset);
                let rec_len = usize::from(le16(raw, offset + 4));
                if rec_len < 8 || rec_len % 4 != 0 || offset + rec_len > raw.len() {
                    kwarn!("ext4: corrupt directory {} block {}", ino, index);
                    return Err(VfsError::IoError);
                }
                let name_len = usize::from(raw[offset + 6]);
                let ftype = raw[offset + 7];
                if inode != 0
                    && ftype != FT_DIR_CSUM
                    && offset + 8 + name_len <= raw.len()
                    && visit(
                        index as u32,
                        physical,
                        offset,
                        inode,
                        rec_len,
                        ftype,
                        &raw[offset + 8..offset + 8 + name_len],
                    )
                {
                    return Ok(());
                }
                offset += rec_len;
            }
        }
        Ok(())
    }

    fn dir_lookup_block(
        &mut self,
        physical: u64,
        name: &[u8],
    ) -> Result<Option<(u32, u8)>, VfsError> {
        let raw = self.read_block(physical)?;
        let mut offset = 0usize;
        while offset + 8 <= raw.len() {
            let inode = le32(raw, offset);
            let rec_len = usize::from(le16(raw, offset + 4));
            if rec_len < 8 || rec_len % 4 != 0 || offset + rec_len > raw.len() {
                return Err(VfsError::IoError);
            }
            let name_len = usize::from(raw[offset + 6]);
            let ftype = raw[offset + 7];
            if inode != 0
                && ftype != FT_DIR_CSUM
                && offset + 8 + name_len <= raw.len()
                && &raw[offset + 8..offset + 8 + name_len] == name
            {
                return Ok(Some((inode, ftype)));
            }
            offset += rec_len;
        }
        Ok(None)
    }

    /// Hash-indexed lookup on an htree (`FL_INDEX`) directory.
    ///
    /// Returns `Ok(Some(result))` when the htree index resolved the query, or
    /// `Ok(None)` if the htree header is unsupported/malformed so the caller
    /// may safely fall back to a linear scan.
    fn dx_lookup(&mut self, ino: u32, name: &str) -> Result<Option<Option<(u32, u8)>>, VfsError> {
        let block_size = self.geometry.block_size;
        let size = Self::inode_size(self.inode_raw(ino)?);
        let num_blocks = size / block_size as u64;
        if num_blocks == 0 {
            return Ok(Some(None));
        }
        let (phys0, _) = self.map_block(ino, 0)?;
        let Some(phys0) = phys0 else {
            return Ok(None);
        };
        if name == "." || name == ".." {
            return Ok(Some(self.dir_lookup_block(phys0, name.as_bytes())?));
        }
        let root = self.read_block(phys0)?.to_vec();
        if root.len() < 40 {
            return Ok(None);
        }
        let dot_len = usize::from(le16(&root, 4));
        let dotdot_len = usize::from(le16(&root, 16));
        if dot_len != 12 || dotdot_len != block_size - 12 || le32(&root, 24) != 0 {
            return Ok(None);
        }
        let hash_version = root[28];
        let info_len = usize::from(root[29]);
        let indirect_levels = usize::from(root[30]);
        let root_entries_off = 24 + info_len;
        if info_len < 8 || indirect_levels > 2 || root_entries_off + 8 > block_size {
            return Ok(None);
        }
        let Some((target_hash, _)) = dx_hash(
            hash_version,
            &self.geometry.hash_seed,
            name.as_bytes(),
            self.geometry.sb_flags,
        ) else {
            return Ok(None);
        };

        struct DxFrame {
            block: Vec<u8>,
            entries_off: usize,
            count: usize,
            idx: usize,
        }

        let search_entries = |blk: &[u8], off: usize, hash: u32| -> Option<(usize, usize)> {
            if off + 8 > blk.len() {
                return None;
            }
            let limit = usize::from(le16(blk, off));
            let count = usize::from(le16(blk, off + 2));
            if count == 0 || count > limit || off + count * 8 > blk.len() {
                return None;
            }
            let mut lo = 1usize;
            let mut hi = count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let mid_hash = le32(blk, off + mid * 8);
                if hash < mid_hash {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            Some((lo - 1, count))
        };

        let mut frames: Vec<DxFrame> = Vec::with_capacity(indirect_levels + 1);
        let mut cur_block = root;
        let mut cur_off = root_entries_off;
        for level in 0..=indirect_levels {
            let Some((idx, count)) = search_entries(&cur_block, cur_off, target_hash) else {
                return Ok(None);
            };
            let child_logical = le32(&cur_block, cur_off + idx * 8 + 4) & 0x0FFF_FFFF;
            frames.push(DxFrame {
                block: cur_block,
                entries_off: cur_off,
                count,
                idx,
            });
            if level < indirect_levels {
                if u64::from(child_logical) >= num_blocks {
                    return Ok(None);
                }
                let Some(phys) = self.map_block(ino, child_logical)?.0 else {
                    return Ok(None);
                };
                cur_block = self.read_block(phys)?.to_vec();
                cur_off = 8;
            } else {
                cur_block = Vec::new();
            }
        }

        // Probe the selected leaf block, and any hash-collision continuation
        // blocks whose index entry has LSB == 1.
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 4096 {
                return Ok(None);
            }
            let leaf_logical = {
                let top = frames.last().unwrap();
                le32(&top.block, top.entries_off + top.idx * 8 + 4) & 0x0FFF_FFFF
            };
            if u64::from(leaf_logical) < num_blocks
                && let Some(phys) = self.map_block(ino, leaf_logical)?.0
                && let Some(hit) = self.dir_lookup_block(phys, name.as_bytes())?
            {
                return Ok(Some(Some(hit)));
            }

            // Advance to next entry if it carries the collision-continuation bit.
            let mut advanced = false;
            while let Some(mut frame) = frames.pop() {
                if frame.idx + 1 < frame.count {
                    let next_hash = le32(&frame.block, frame.entries_off + (frame.idx + 1) * 8);
                    if next_hash & 1 == 0 {
                        return Ok(Some(None));
                    }
                    frame.idx += 1;
                    let mut next_logical =
                        le32(&frame.block, frame.entries_off + frame.idx * 8 + 4) & 0x0FFF_FFFF;
                    frames.push(frame);
                    while frames.len() <= indirect_levels {
                        if u64::from(next_logical) >= num_blocks {
                            return Ok(None);
                        }
                        let Some(phys) = self.map_block(ino, next_logical)?.0 else {
                            return Ok(None);
                        };
                        let blk = self.read_block(phys)?.to_vec();
                        if blk.len() < 16 {
                            return Ok(None);
                        }
                        let limit = usize::from(le16(&blk, 8));
                        let count = usize::from(le16(&blk, 10));
                        if count == 0 || count > limit || 8 + count * 8 > blk.len() {
                            return Ok(None);
                        }
                        next_logical = le32(&blk, 12) & 0x0FFF_FFFF;
                        frames.push(DxFrame {
                            block: blk,
                            entries_off: 8,
                            count,
                            idx: 0,
                        });
                    }
                    advanced = true;
                    break;
                }
            }
            if !advanced {
                return Ok(Some(None));
            }
        }
    }

    fn dir_lookup(&mut self, ino: u32, name: &str) -> Result<Option<(u32, u8)>, VfsError> {
        if le32(self.inode_raw(ino)?, 0x20) & FL_INDEX != 0
            && let Some(result) = self.dx_lookup(ino, name)?
        {
            return Ok(result);
        }
        let mut found = None;
        self.dir_scan(ino, |_, _, _, inode, _, ftype, entry| {
            if entry == name.as_bytes() {
                found = Some((inode, ftype));
                true
            } else {
                false
            }
        })?;
        Ok(found)
    }

    fn dir_seed(&mut self, ino: u32) -> Result<u32, VfsError> {
        let generation = le32(self.inode_raw(ino)?, 0x64);
        Ok(inode_seed(&self.geometry, ino, generation))
    }

    /// Ensure `dir` is writable as a linear directory. If it carries
    /// `FL_INDEX` (htree), convert it in-place into an e2fsck-clean linear
    /// directory preserving all existing entries and updating checksums.
    fn ensure_dir_linear(&mut self, dir: u32) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        if le32(self.inode_raw(dir)?, 0x20) & FL_INDEX == 0 {
            return Ok(());
        }
        self.convert_htree_to_linear(dir)
    }

    fn convert_htree_to_linear(&mut self, dir: u32) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let block_size = geometry.block_size;
        let tail = if geometry.metadata_csum() { 12 } else { 0 };
        let usable = block_size - tail;
        let seed = self.dir_seed(dir)?;
        let size = Self::inode_size(self.inode_raw(dir)?);
        let num_blocks = size / block_size as u64;
        if num_blocks == 0 {
            let flags = le32(self.inode_raw(dir)?, 0x20) & !FL_INDEX;
            put32(&mut self.inode_mut(dir)?.raw, 0x20, flags);
            return self.inode_store(dir);
        }

        let (phys0, _) = self.map_block(dir, 0)?;
        let phys0 = phys0.ok_or(VfsError::IoError)?;
        let root = self.read_block(phys0)?.to_vec();

        // Collect all interior `dx_node` blocks before wiping `dx_root` on block 0.
        let mut node_blocks: BTreeSet<u32> = BTreeSet::new();
        if root.len() >= 40
            && usize::from(le16(&root, 4)) == 12
            && usize::from(le16(&root, 16)) == block_size - 12
            && le32(&root, 24) == 0
        {
            let info_len = usize::from(root[29]);
            let indirect_levels = usize::from(root[30]);
            let entries_off = 24 + info_len;
            if info_len >= 8 && indirect_levels >= 1 && indirect_levels <= 2 {
                let mut frontier: Vec<(Vec<u8>, usize)> = vec![(root.clone(), entries_off)];
                for _level in 0..indirect_levels {
                    let mut next_frontier = Vec::new();
                    for (blk, off) in frontier {
                        if off + 8 > blk.len() {
                            continue;
                        }
                        let limit = usize::from(le16(&blk, off));
                        let count = usize::from(le16(&blk, off + 2));
                        if count == 0 || count > limit || off + count * 8 > blk.len() {
                            continue;
                        }
                        for entry in 0..count {
                            let child = le32(&blk, off + entry * 8 + 4) & 0x0FFF_FFFF;
                            if child == 0 || u64::from(child) >= num_blocks {
                                continue;
                            }
                            if node_blocks.insert(child)
                                && let Some(phys) = self.map_block(dir, child)?.0
                            {
                                let child_blk = self.read_block(phys)?.to_vec();
                                next_frontier.push((child_blk, 8));
                            }
                        }
                    }
                    frontier = next_frontier;
                }
            }
        }

        // Convert every interior `dx_node` block into a valid empty linear dir block.
        for logical in &node_blocks {
            if let Some(phys) = self.map_block(dir, *logical)?.0 {
                let raw = self.modify(phys)?;
                raw.fill(0);
                put32(raw, 0, 0);
                put16(raw, 4, usable as u16);
                if tail != 0 {
                    dirblock_tail_init(raw);
                    dirblock_checksum_set(&geometry, seed, raw);
                }
            }
        }

        // Ensure leaf blocks are valid linear directory blocks with checksum tails.
        if tail != 0 {
            for logical in 1..num_blocks as u32 {
                if node_blocks.contains(&logical) {
                    continue;
                }
                let Some(phys) = self.map_block(dir, logical)?.0 else {
                    continue;
                };
                let existing = self.read_block(phys)?;
                let has_tail = le32(existing, usable) == 0
                    && usize::from(le16(existing, usable + 4)) == 12
                    && existing[usable + 6] == 0
                    && existing[usable + 7] == FT_DIR_CSUM;
                if has_tail {
                    continue;
                }
                // Empty fake block (`inode=0, rec_len=block_size`) from an unlinked dx_node.
                if le32(existing, 0) == 0 && usize::from(le16(existing, 4)) == block_size {
                    let raw = self.modify(phys)?;
                    raw.fill(0);
                    put32(raw, 0, 0);
                    put16(raw, 4, usable as u16);
                    dirblock_tail_init(raw);
                    dirblock_checksum_set(&geometry, seed, raw);
                }
            }
        }

        // Rewrite block 0: keep `.` and `..`, clear old `dx_root_info` / `dx_entry[]`,
        // adjust `..` `rec_len`, and initialize the linear checksum tail.
        {
            let raw = self.modify(phys0)?;
            let dot_len = usize::from(le16(raw, 4));
            if dot_len != 12
                || dot_len + 12 > usable
                || raw[dot_len + 6] != 2
                || &raw[dot_len + 8..dot_len + 10] != b".."
            {
                return Err(VfsError::IoError);
            }
            put16(raw, dot_len + 4, (usable - dot_len) as u16);
            raw[dot_len + 12..usable].fill(0);
            if tail != 0 {
                dirblock_tail_init(raw);
                dirblock_checksum_set(&geometry, seed, raw);
            }
        }

        // Clear FL_INDEX and persist inode with updated checksum.
        let flags = le32(self.inode_raw(dir)?, 0x20) & !FL_INDEX;
        put32(&mut self.inode_mut(dir)?.raw, 0x20, flags);
        self.inode_store(dir)
    }

    fn dir_add(&mut self, dir: u32, name: &str, target: u32, ftype: u8) -> Result<(), VfsError> {
        self.ensure_dir_linear(dir)?;
        let block_size = self.geometry.block_size;
        let tail = if self.geometry.metadata_csum() { 12 } else { 0 };
        let usable = block_size - tail;
        let need = (8 + name.len() + 3) & !3;
        let seed = self.dir_seed(dir)?;
        let geometry = self.geometry.clone();
        let size = Self::inode_size(self.inode_raw(dir)?);
        for index in 0..size / block_size as u64 {
            let (physical, _) = self.map_block(dir, index as u32)?;
            let Some(physical) = physical else {
                continue;
            };
            let raw = self.read_block(physical)?;
            let mut offset = 0usize;
            let mut slot = None;
            while offset < usable {
                let inode = le32(raw, offset);
                let rec_len = usize::from(le16(raw, offset + 4));
                if rec_len < 8 || offset + rec_len > usable {
                    return Err(VfsError::IoError);
                }
                let name_len = usize::from(raw[offset + 6]);
                let used = if inode == 0 {
                    0
                } else {
                    (8 + name_len + 3) & !3
                };
                if rec_len - used >= need {
                    slot = Some((offset, used, rec_len));
                    break;
                }
                offset += rec_len;
            }
            if let Some((offset, used, rec_len)) = slot {
                let raw = self.modify(physical)?;
                let mut entry_offset = offset;
                let mut entry_len = rec_len;
                if used != 0 {
                    put16(raw, offset + 4, used as u16);
                    entry_offset += used;
                    entry_len -= used;
                }
                put32(raw, entry_offset, target);
                put16(raw, entry_offset + 4, entry_len as u16);
                raw[entry_offset + 6] = name.len() as u8;
                raw[entry_offset + 7] = ftype;
                raw[entry_offset + 8..entry_offset + 8 + name.len()]
                    .copy_from_slice(name.as_bytes());
                dirblock_checksum_set(&geometry, seed, raw);
                return Ok(());
            }
        }
        // No room: extend the directory by one block.
        let logical = (size / block_size as u64) as u32;
        let goal = self.write_goal(dir, logical);
        let (physical, _) = self.alloc_blocks(goal, 1)?;
        self.extent_insert(
            dir,
            Extent {
                logical,
                physical,
                length: 1,
                unwritten: false,
            },
        )?;
        self.adjust_blocks(dir, 1)?;
        self.store_extents(dir)?;
        let raw = self.modify_fresh(physical)?;
        put32(raw, 0, target);
        put16(raw, 4, usable as u16);
        raw[6] = name.len() as u8;
        raw[7] = ftype;
        raw[8..8 + name.len()].copy_from_slice(name.as_bytes());
        if tail != 0 {
            dirblock_tail_init(raw);
            dirblock_checksum_set(&geometry, seed, raw);
        }
        let memory = self.inode_mut(dir)?;
        Self::set_inode_size(&mut memory.raw, size + block_size as u64);
        Ok(())
    }

    fn dir_remove(&mut self, dir: u32, name: &str) -> Result<(), VfsError> {
        self.ensure_dir_linear(dir)?;
        let block_size = self.geometry.block_size;
        let tail = if self.geometry.metadata_csum() { 12 } else { 0 };
        let usable = block_size - tail;
        let seed = self.dir_seed(dir)?;
        let geometry = self.geometry.clone();
        let size = Self::inode_size(self.inode_raw(dir)?);
        for index in 0..size / block_size as u64 {
            let (physical, _) = self.map_block(dir, index as u32)?;
            let Some(physical) = physical else {
                continue;
            };
            let raw = self.read_block(physical)?;
            let mut offset = 0usize;
            let mut previous = None;
            let mut hit = None;
            while offset < usable {
                let inode = le32(raw, offset);
                let rec_len = usize::from(le16(raw, offset + 4));
                if rec_len < 8 || offset + rec_len > usable {
                    return Err(VfsError::IoError);
                }
                let name_len = usize::from(raw[offset + 6]);
                if inode != 0 && &raw[offset + 8..offset + 8 + name_len] == name.as_bytes() {
                    hit = Some((offset, rec_len));
                    break;
                }
                previous = Some(offset);
                offset += rec_len;
            }
            if let Some((offset, rec_len)) = hit {
                let raw = self.modify(physical)?;
                if let Some(previous) = previous {
                    let merged = usize::from(le16(raw, previous + 4)) + rec_len;
                    put16(raw, previous + 4, merged as u16);
                } else {
                    put32(raw, offset, 0);
                }
                dirblock_checksum_set(&geometry, seed, raw);
                return Ok(());
            }
        }
        Err(VfsError::NotFound)
    }

    fn dir_is_empty(&mut self, ino: u32) -> Result<bool, VfsError> {
        let mut empty = true;
        self.dir_scan(ino, |_, _, _, _, _, _, name| {
            if name != b"." && name != b".." {
                empty = false;
                true
            } else {
                false
            }
        })?;
        Ok(empty)
    }

    /// Rewrite the `..` entry of `dir`, used when a directory changes parent.
    fn dir_set_parent(&mut self, dir: u32, parent: u32) -> Result<(), VfsError> {
        self.ensure_dir_linear(dir)?;
        let seed = self.dir_seed(dir)?;
        let geometry = self.geometry.clone();
        let (physical, _) = self.map_block(dir, 0)?;
        let physical = physical.ok_or(VfsError::IoError)?;
        let raw = self.modify(physical)?;
        let dot_len = usize::from(le16(raw, 4));
        if dot_len + 12 > raw.len()
            || raw[dot_len + 6] != 2
            || &raw[dot_len + 8..dot_len + 10] != b".."
        {
            return Err(VfsError::IoError);
        }
        put32(raw, dot_len, parent);
        dirblock_checksum_set(&geometry, seed, raw);
        Ok(())
    }

    fn links(&mut self, ino: u32) -> Result<u16, VfsError> {
        Ok(le16(self.inode_raw(ino)?, 0x1A))
    }

    fn set_links(&mut self, ino: u32, links: u16) -> Result<(), VfsError> {
        put16(&mut self.inode_mut(ino)?.raw, 0x1A, links);
        Ok(())
    }

    /// `dir_nlink`: a count of 1 means "too many to track", and stays there.
    fn dir_links_inc(&mut self, ino: u32) -> Result<(), VfsError> {
        let links = self.links(ino)?;
        if links >= 64999 {
            self.set_links(ino, 1)?;
        } else if links != 1 {
            self.set_links(ino, links + 1)?;
        }
        Ok(())
    }

    fn dir_links_dec(&mut self, ino: u32) -> Result<(), VfsError> {
        let links = self.links(ino)?;
        if links > 2 {
            self.set_links(ino, links - 1)?;
        }
        Ok(())
    }

    fn touch_dir(&mut self, ino: u32) -> Result<(), VfsError> {
        let now = now_seconds();
        Self::set_times(&mut self.inode_mut(ino)?.raw, false, true, true, now);
        self.inode_store(ino)
    }

    /// Allocate and initialize a new inode record, still without links.
    fn new_inode(
        &mut self,
        parent: u32,
        kind: InodeKind,
        permissions: u32,
    ) -> Result<u32, VfsError> {
        let directory = kind == InodeKind::Directory;
        let ino = self.alloc_inode(parent, directory)?;
        let size = self.geometry.inode_size;
        let now = now_seconds();
        let (uid, gid) = crate::syscall::identity::fs_ids();
        let mut raw = vec![0u8; size];
        let mode = mode_type(kind) | (permissions & 0o7777) as u16;
        put16(&mut raw, 0x00, mode);
        put16(&mut raw, 0x02, uid as u16);
        put16(&mut raw, 0x78, (uid >> 16) as u16);
        put16(&mut raw, 0x18, gid as u16);
        put16(&mut raw, 0x7A, (gid >> 16) as u16);
        if size > 128 {
            put16(&mut raw, 0x80, 32);
        }
        put32(&mut raw, 0x64, (crate::time::uptime_micros() as u32) ^ ino);
        let uses_extents = matches!(
            kind,
            InodeKind::Regular | InodeKind::Directory | InodeKind::Symlink
        );
        if uses_extents {
            put32(&mut raw, 0x20, FL_EXTENTS);
            put16(&mut raw, INODE_BLOCK_OFFSET, EXTENT_MAGIC);
            put16(&mut raw, INODE_BLOCK_OFFSET + 4, 4);
        }
        Self::set_times(&mut raw, true, true, true, now);
        if size >= 0x98 {
            put32(&mut raw, 0x90, now as u32);
            put32(&mut raw, 0x94, (now >> 32) as u32 & 3);
        }
        self.inodes.insert(
            ino,
            MemInode {
                raw,
                extents: Some(Vec::new()),
                tree_blocks: Vec::new(),
            },
        );
        Ok(ino)
    }

    /// Add `ino` to the on-disk orphan list; a crash then cannot leak it.
    fn orphan_add(&mut self, ino: u32) -> Result<(), VfsError> {
        let (block, offset) = self.super_location();
        let head = le32(self.read_block(block)?, offset + 0xE8);
        put32(&mut self.inode_mut(ino)?.raw, 0x14, head);
        self.inode_store(ino)?;
        let raw = self.modify(block)?;
        put32(raw, offset + 0xE8, ino);
        self.super_dirty = true;
        Ok(())
    }

    fn orphan_remove(&mut self, ino: u32) -> Result<(), VfsError> {
        let (block, offset) = self.super_location();
        let next = le32(self.inode_raw(ino)?, 0x14);
        let head = le32(self.read_block(block)?, offset + 0xE8);
        if head == ino {
            let raw = self.modify(block)?;
            put32(raw, offset + 0xE8, next);
            self.super_dirty = true;
            return Ok(());
        }
        let mut cursor = head;
        let mut guard = 0;
        while cursor != 0 && guard < 1_000_000 {
            let following = le32(self.inode_raw(cursor)?, 0x14);
            if following == ino {
                put32(&mut self.inode_mut(cursor)?.raw, 0x14, next);
                return self.inode_store(cursor);
            }
            cursor = following;
            guard += 1;
        }
        Err(VfsError::IoError)
    }

    /// Free an unlinked inode: data, extent tree, record and bitmap bit.
    fn destroy_inode(&mut self, ino: u32) -> Result<(), VfsError> {
        let raw = self.inode_raw(ino)?.to_vec();
        let mode = le16(&raw, 0);
        let directory = mode & S_IFMT == S_IFDIR;
        self.orphan_remove(ino)?;
        let uses_blocks = le32(&raw, 0x20) & FL_EXTENTS != 0;
        if uses_blocks {
            self.extent_truncate(ino, 0)?;
            for block in core::mem::take(&mut self.inode_mut(ino)?.tree_blocks) {
                self.free_blocks_range(block, 1, true)?;
            }
        }
        let acl_block = Self::inode_file_acl(&raw);
        if acl_block != 0 {
            self.release_xattr_block(ino, acl_block, false)?;
            Self::set_inode_file_acl(&mut self.inode_mut(ino)?.raw, 0);
        }
        let now = now_seconds() as u32;
        let memory = self.inode_mut(ino)?;
        put32(&mut memory.raw, 0x14, now);
        Self::set_inode_size(&mut memory.raw, 0);
        put32(&mut memory.raw, 0x1C, 0);
        put16(&mut memory.raw, 0x74, 0);
        self.inode_store(ino)?;
        self.free_inode_bit(ino, directory)?;
        self.inodes.remove(&ino);
        page_cache::unregister_writeback(self.dev_id, u64::from(ino));
        page_cache::invalidate_inode(self.dev_id, u64::from(ino));
        Ok(())
    }

    // ------------------------------------------------------------------ xattrs

    fn inode_file_acl(raw: &[u8]) -> u64 {
        u64::from(le32(raw, 0x68)) | (u64::from(le16(raw, 0x76)) << 32)
    }

    fn set_inode_file_acl(raw: &mut [u8], block: u64) {
        put32(raw, 0x68, block as u32);
        put16(raw, 0x76, (block >> 32) as u16);
    }

    fn xattr_encode_name(name: &str) -> Result<(u8, Vec<u8>), VfsError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > XATTR_NAME_MAX {
            return Err(VfsError::Range);
        }
        if name == "system.posix_acl_access" {
            return Ok((XATTR_INDEX_POSIX_ACL_ACCESS, Vec::new()));
        }
        if name == "system.posix_acl_default" {
            return Ok((XATTR_INDEX_POSIX_ACL_DEFAULT, Vec::new()));
        }
        for (prefix, index) in [
            ("user.", XATTR_INDEX_USER),
            ("trusted.", XATTR_INDEX_TRUSTED),
            ("security.", XATTR_INDEX_SECURITY),
            ("system.", XATTR_INDEX_SYSTEM),
        ] {
            if let Some(suffix) = name.strip_prefix(prefix) {
                if suffix.is_empty() {
                    return Err(VfsError::InvalidArgument);
                }
                return Ok((index, suffix.as_bytes().to_vec()));
            }
        }
        Err(VfsError::NotSupported)
    }

    fn xattr_decode_name(index: u8, suffix: &[u8]) -> Option<String> {
        let prefix = xattr_prefix(index)?;
        let suffix_str = core::str::from_utf8(suffix).ok()?;
        let mut full = String::with_capacity(prefix.len() + suffix_str.len());
        full.push_str(prefix);
        full.push_str(suffix_str);
        Some(full)
    }

    fn ibody_xattr_offset(raw: &[u8]) -> Option<usize> {
        if raw.len() <= 128 {
            return None;
        }
        let extra = usize::from(le16(raw, 0x80));
        let start = 128 + extra;
        if start + 4 <= raw.len() {
            Some(start)
        } else {
            None
        }
    }

    fn parse_xattr_area(
        buf: &[u8],
        entries_start: usize,
        value_base: usize,
    ) -> Result<BTreeMap<(u8, Vec<u8>), Vec<u8>>, VfsError> {
        let mut map = BTreeMap::new();
        let mut pos = entries_start;
        while pos + 4 <= buf.len() {
            if le32(buf, pos) == 0 {
                break;
            }
            if pos + 16 > buf.len() {
                return Err(VfsError::IoError);
            }
            let name_len = usize::from(buf[pos]);
            let name_index = buf[pos + 1];
            let value_offs = usize::from(le16(buf, pos + 2));
            let value_inum = le32(buf, pos + 4);
            let value_size = le32(buf, pos + 8) as usize;
            let entry_len = (16 + name_len + 3) & !3;
            if pos + entry_len > buf.len() {
                return Err(VfsError::IoError);
            }
            if value_inum != 0 {
                return Err(VfsError::NotSupported);
            }
            let suffix = buf[pos + 16..pos + 16 + name_len].to_vec();
            let value = if value_size == 0 {
                Vec::new()
            } else {
                let start = value_base
                    .checked_add(value_offs)
                    .ok_or(VfsError::IoError)?;
                let end = start.checked_add(value_size).ok_or(VfsError::IoError)?;
                if end > buf.len() {
                    return Err(VfsError::IoError);
                }
                buf[start..end].to_vec()
            };
            map.insert((name_index, suffix), value);
            pos += entry_len;
        }
        Ok(map)
    }

    fn xattr_serialized_size(entries: &BTreeMap<(u8, Vec<u8>), Vec<u8>>) -> usize {
        if entries.is_empty() {
            return 0;
        }
        let mut total = 4usize; // 4-byte zero terminator
        for ((_, name), val) in entries {
            total += (16 + name.len() + 3) & !3;
            total += (val.len() + 3) & !3;
        }
        total
    }

    fn serialize_xattr_area(
        buf: &mut [u8],
        entries_start: usize,
        value_base: usize,
        compute_hashes: bool,
        entries: &BTreeMap<(u8, Vec<u8>), Vec<u8>>,
    ) -> Result<u32, VfsError> {
        let mut sorted: Vec<(u8, &[u8], &[u8])> = entries
            .iter()
            .map(|((idx, name), val)| (*idx, name.as_slice(), val.as_slice()))
            .collect();
        sorted.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(b.1))
        });

        let mut entry_pos = entries_start;
        let mut value_end = buf.len();
        let mut hashes = Vec::with_capacity(sorted.len());

        for (name_index, name, value) in sorted {
            let entry_len = (16 + name.len() + 3) & !3;
            let padded_val = (value.len() + 3) & !3;
            if padded_val > value_end || entry_pos + entry_len + 4 > value_end - padded_val {
                return Err(VfsError::NoSpace);
            }
            let value_offs = if value.is_empty() {
                0u16
            } else {
                value_end -= padded_val;
                buf[value_end..value_end + padded_val].fill(0);
                buf[value_end..value_end + value.len()].copy_from_slice(value);
                u16::try_from(value_end - value_base).map_err(|_| VfsError::NoSpace)?
            };
            let entry_hash = if compute_hashes {
                let h = xattr_entry_hash(name, value);
                hashes.push(h);
                h
            } else {
                0
            };
            buf[entry_pos..entry_pos + entry_len].fill(0);
            buf[entry_pos] = name.len() as u8;
            buf[entry_pos + 1] = name_index;
            put16(buf, entry_pos + 2, value_offs);
            put32(buf, entry_pos + 4, 0); // e_value_inum
            put32(buf, entry_pos + 8, value.len() as u32);
            put32(buf, entry_pos + 12, entry_hash);
            buf[entry_pos + 16..entry_pos + 16 + name.len()].copy_from_slice(name);
            entry_pos += entry_len;
        }
        put32(buf, entry_pos, 0);
        Ok(if compute_hashes {
            xattr_block_hash(&hashes)
        } else {
            0
        })
    }

    fn load_inode_xattrs(
        &mut self,
        ino: u32,
    ) -> Result<
        (
            BTreeMap<(u8, Vec<u8>), Vec<u8>>,
            BTreeMap<(u8, Vec<u8>), Vec<u8>>,
            u64,
        ),
        VfsError,
    > {
        let raw = self.inode_raw(ino)?.to_vec();
        let ibody = if let Some(start) = Self::ibody_xattr_offset(&raw)
            && le32(&raw, start) == XATTR_MAGIC
        {
            Self::parse_xattr_area(&raw, start + 4, start + 4)?
        } else {
            BTreeMap::new()
        };
        let acl_block = Self::inode_file_acl(&raw);
        let external = if acl_block != 0 {
            let blk = self.read_block(acl_block)?.to_vec();
            if blk.len() < 36 || le32(&blk, 0) != XATTR_MAGIC || le32(&blk, 8) != 1 {
                return Err(VfsError::IoError);
            }
            Self::parse_xattr_area(&blk, 32, 0)?
        } else {
            BTreeMap::new()
        };
        Ok((ibody, external, acl_block))
    }

    fn release_xattr_block(
        &mut self,
        ino: u32,
        block: u64,
        adjust_inode_blocks: bool,
    ) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let refcount = le32(self.read_block(block)?, 4);
        if refcount <= 1 {
            self.free_blocks_range(block, 1, true)?;
        } else {
            let raw = self.modify(block)?;
            put32(raw, 4, refcount - 1);
            xattr_block_checksum_set(&geometry, block, raw);
        }
        if adjust_inode_blocks {
            self.adjust_blocks(ino, -1)?;
        }
        Ok(())
    }

    fn xattr_get(&mut self, ino: u32, name: &str) -> Result<Vec<u8>, VfsError> {
        let key = Self::xattr_encode_name(name)?;
        let (ibody, external, _) = self.load_inode_xattrs(ino)?;
        if let Some(val) = ibody.get(&key) {
            return Ok(val.clone());
        }
        if let Some(val) = external.get(&key) {
            return Ok(val.clone());
        }
        Err(VfsError::NoData)
    }

    fn xattr_list(&mut self, ino: u32) -> Result<Vec<String>, VfsError> {
        let (ibody, external, _) = self.load_inode_xattrs(ino)?;
        let mut names = BTreeSet::new();
        for (idx, suffix) in ibody.keys().chain(external.keys()) {
            if let Some(full) = Self::xattr_decode_name(*idx, suffix) {
                names.insert(full);
            }
        }
        Ok(names.into_iter().collect())
    }

    fn xattr_commit(
        &mut self,
        ino: u32,
        ibody: &BTreeMap<(u8, Vec<u8>), Vec<u8>>,
        external: &BTreeMap<(u8, Vec<u8>), Vec<u8>>,
        old_acl: u64,
    ) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let block_size = geometry.block_size;

        // Pre-validate external block fit before mutating any blocks.
        if !external.is_empty() && Self::xattr_serialized_size(external) > block_size - 32 {
            return Err(VfsError::NoSpace);
        }

        // Write external block first (may allocate/free blocks).
        let new_acl = if external.is_empty() {
            if old_acl != 0 {
                self.release_xattr_block(ino, old_acl, true)?;
            }
            0u64
        } else {
            let reuse_old = old_acl != 0 && le32(self.read_block(old_acl)?, 4) <= 1;
            let target_block = if reuse_old {
                old_acl
            } else {
                let goal = self.inode_goal(ino);
                let (blk, _) = self.alloc_blocks(goal, 1)?;
                if old_acl != 0 {
                    // Shared external block: release our reference; i_blocks net delta is 0.
                    self.release_xattr_block(ino, old_acl, false)?;
                } else {
                    self.adjust_blocks(ino, 1)?;
                }
                blk
            };
            let raw = if reuse_old {
                let r = self.modify(target_block)?;
                r.fill(0);
                r
            } else {
                self.modify_fresh(target_block)?
            };
            put32(raw, 0, XATTR_MAGIC);
            put32(raw, 4, 1); // h_refcount
            put32(raw, 8, 1); // h_blocks
            let h_hash = Self::serialize_xattr_area(raw, 32, 0, true, external)?;
            put32(raw, 12, h_hash);
            xattr_block_checksum_set(&geometry, target_block, raw);
            target_block
        };

        // Write ibody xattrs and update inode record.
        let now = now_seconds();
        let memory = self.inode_mut(ino)?;
        if let Some(start) = Self::ibody_xattr_offset(&memory.raw) {
            memory.raw[start..].fill(0);
            if !ibody.is_empty() {
                put32(&mut memory.raw, start, XATTR_MAGIC);
                Self::serialize_xattr_area(&mut memory.raw, start + 4, start + 4, false, ibody)?;
            }
        }
        Self::set_inode_file_acl(&mut memory.raw, new_acl);
        Self::set_times(&mut memory.raw, false, false, true, now);
        self.inode_store(ino)
    }

    fn xattr_set(
        &mut self,
        ino: u32,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0
            || (flags & XATTR_CREATE != 0 && flags & XATTR_REPLACE != 0)
        {
            return Err(VfsError::InvalidArgument);
        }
        let key = Self::xattr_encode_name(name)?;
        let (mut ibody, mut external, old_acl) = self.load_inode_xattrs(ino)?;
        let exists = ibody.contains_key(&key) || external.contains_key(&key);
        if flags & XATTR_CREATE != 0 && exists {
            return Err(VfsError::AlreadyExists);
        }
        if flags & XATTR_REPLACE != 0 && !exists {
            return Err(VfsError::NoData);
        }

        ibody.remove(&key);
        external.remove(&key);

        let ibody_cap = {
            let raw = self.inode_raw(ino)?;
            Self::ibody_xattr_offset(raw).map_or(0, |start| raw.len().saturating_sub(start + 4))
        };
        let block_cap = self.geometry.block_size.saturating_sub(32);

        // Prefer in-inode storage when it fits; otherwise place in external block.
        ibody.insert(key.clone(), value.to_vec());
        if Self::xattr_serialized_size(&ibody) > ibody_cap {
            ibody.remove(&key);
            external.insert(key, value.to_vec());
            if Self::xattr_serialized_size(&external) > block_cap {
                return Err(VfsError::NoSpace);
            }
        }

        self.xattr_commit(ino, &ibody, &external, old_acl)
    }

    fn xattr_remove(&mut self, ino: u32, name: &str) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        let key = Self::xattr_encode_name(name)?;
        let (mut ibody, mut external, old_acl) = self.load_inode_xattrs(ino)?;
        let removed_ibody = ibody.remove(&key).is_some();
        let removed_ext = external.remove(&key).is_some();
        if !removed_ibody && !removed_ext {
            return Err(VfsError::NoData);
        }
        self.xattr_commit(ino, &ibody, &external, old_acl)
    }

    /// Walk the crash-time orphan list and finish its deletions.
    fn process_orphans(&mut self) -> Result<u32, VfsError> {
        let (block, offset) = self.super_location();
        let mut cursor = le32(self.read_block(block)?, offset + 0xE8);
        let mut count = 0;
        while cursor != 0 && count < 1_000_000 {
            let next = le32(self.inode_raw(cursor)?, 0x14);
            if self.links(cursor)? == 0 {
                self.destroy_inode(cursor)?;
            } else {
                self.orphan_remove(cursor)?;
                put32(&mut self.inode_mut(cursor)?.raw, 0x14, 0);
                self.inode_store(cursor)?;
            }
            cursor = next;
            count += 1;
        }
        Ok(count)
    }

    // -------------------------------------------------------------- transactions

    /// Compute every deferred checksum so the running transaction is final.
    fn finalize_metadata(&mut self) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        for group in core::mem::take(&mut self.dirty_block_bitmaps) {
            let mut record = self.desc(group)?;
            let location = self.block_bitmap_of(&record);
            if geometry.metadata_csum() {
                let bytes = geometry.blocks_per_group as usize / 8;
                let bitmap = self.read_block(location)?;
                let crc = crc32c(geometry.csum_seed, &bitmap[..bytes]);
                put16(&mut record, 0x18, crc as u16);
                if self.desc_hi() {
                    put16(&mut record, 0x38, (crc >> 16) as u16);
                }
                self.desc_store(group, &record)?;
            }
        }
        for group in core::mem::take(&mut self.dirty_inode_bitmaps) {
            let mut record = self.desc(group)?;
            let location = self.inode_bitmap_of(&record);
            if geometry.metadata_csum() {
                let bytes = geometry.inodes_per_group as usize / 8;
                let bitmap = self.read_block(location)?;
                let crc = crc32c(geometry.csum_seed, &bitmap[..bytes]);
                put16(&mut record, 0x1A, crc as u16);
                if self.desc_hi() {
                    put16(&mut record, 0x3A, (crc >> 16) as u16);
                }
                self.desc_store(group, &record)?;
            }
        }
        for group in core::mem::take(&mut self.dirty_groups) {
            let (block, offset) = self.desc_location(group);
            let size = geometry.desc_size;
            let raw = self.modify(block)?;
            desc_checksum_set(&geometry, group, &mut raw[offset..offset + size]);
        }
        if self.super_dirty {
            self.super_dirty = false;
            let (block, offset) = self.super_location();
            let free_blocks = self.free_blocks;
            let free_inodes = self.free_inodes;
            let raw = self.modify(block)?;
            let record = &mut raw[offset..offset + 1024];
            put32(record, 0x0C, free_blocks as u32);
            put32(record, 0x158, (free_blocks >> 32) as u32);
            put32(record, 0x10, free_inodes);
            super_checksum_set(&geometry, record);
        }
        Ok(())
    }

    fn write_ordered(&mut self) -> Result<(), VfsError> {
        let blocks: Vec<u64> = self.ordered.iter().copied().collect();
        self.write_data_blocks(&blocks)
    }

    /// Issue only the selected ordered data, leaving metadata and unrelated
    /// blocks for the journal transaction. Retain failed blocks for retry.
    fn write_data_blocks(&mut self, blocks: &[u64]) -> Result<(), VfsError> {
        let size = self.geometry.block_size;
        let mut index = 0;
        while index < blocks.len() {
            let mut end = index + 1;
            while end < blocks.len() && blocks[end] == blocks[end - 1] + 1 && end - index < 256 {
                end += 1;
            }
            let mut buffer = Vec::with_capacity((end - index) * size);
            for &block in &blocks[index..end] {
                if let Some(entry) = self.cache.entries.get(&block) {
                    buffer.extend_from_slice(&entry.data);
                } else {
                    return Err(VfsError::IoError);
                }
            }
            self.device_write(blocks[index], end - index, &buffer)?;
            for &block in &blocks[index..end] {
                if let Some(entry) = self.cache.entries.get_mut(&block) {
                    entry.data_dirty = false;
                }
                self.ordered.remove(&block);
            }
            index = end;
        }
        Ok(())
    }

    /// Commit the running transaction to the log in `data=ordered` order.
    fn commit(&mut self) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Ok(());
        }
        self.finalize_metadata()?;
        self.write_ordered()?;
        if self.tx_blocks.is_empty() && self.revokes.is_empty() {
            self.pending_free.clear();
            return Ok(());
        }
        let result = self.commit_log();
        if let Err(error) = result {
            kwarn!(
                "ext4: journal commit failed ({:?}); remounting read-only",
                error
            );
            self.aborted = true;
            return Err(error);
        }
        self.commits += 1;
        Ok(())
    }

    fn commit_log(&mut self) -> Result<(), VfsError> {
        let blocks: Vec<u64> = self.tx_blocks.iter().copied().collect();
        let revokes: Vec<u64> = self.revokes.iter().copied().collect();
        if self.journal.is_some() {
            let (cost, used, capacity, fresh) = {
                let journal = self.journal.as_ref().unwrap();
                (
                    journal.commit_cost(blocks.len(), revokes.len()),
                    journal.used(),
                    journal.capacity(),
                    journal.starting_fresh(),
                )
            };
            if used + cost >= capacity {
                return Err(VfsError::NoSpace);
            }
            if fresh {
                self.set_recover_flag(true)?;
            }
            let mut pairs: Vec<(u64, &[u8])> = Vec::with_capacity(blocks.len());
            for &block in &blocks {
                pairs.push((block, &self.cache.entries[&block].data));
            }
            self.journal
                .as_mut()
                .unwrap()
                .commit(&pairs, &revokes, now_seconds())?;
        } else {
            // No journal on this volume: write metadata straight through.
            let size = self.geometry.block_size;
            for &block in &blocks {
                let data = self.cache.entries[&block].data.clone();
                debug_assert_eq!(data.len(), size);
                self.device_write(block, 1, &data)?;
            }
            self.device.flush().map_err(|_| VfsError::IoError)?;
        }
        for &block in &blocks {
            if let Some(entry) = self.cache.entries.get_mut(&block) {
                entry.running = false;
                entry.checkpoint = self.journal.is_some();
            }
            if self.journal.is_some() {
                self.checkpoint_blocks.insert(block);
            }
        }
        self.tx_blocks.clear();
        self.revokes.clear();
        self.pending_free.clear();
        // The running transaction is empty here, so a checkpoint can always
        // drain the log. Keeping usage under half leaves room for the next
        // commit, which `operation_end` bounds to a quarter of the log.
        let drain = self
            .journal
            .as_ref()
            .is_some_and(|journal| journal.used() >= journal.capacity() / 2);
        if drain {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Write committed metadata home and empty the log.
    fn checkpoint(&mut self) -> Result<(), VfsError> {
        let blocks: Vec<u64> = core::mem::take(&mut self.checkpoint_blocks)
            .into_iter()
            .collect();
        for &block in &blocks {
            let running = self.cache.entries.get(&block).is_some_and(|e| e.running);
            if let Some(entry) = self.cache.entries.get_mut(&block) {
                entry.checkpoint = false;
            }
            if running {
                // The block holds uncommitted changes: its last committed
                // contents remain in the log until after the next commit.
                self.checkpoint_blocks.insert(block);
                continue;
            }
            if let Some(entry) = self.cache.entries.get(&block) {
                let data = entry.data.clone();
                self.device_write(block, 1, &data)?;
            }
        }
        if !self.checkpoint_blocks.is_empty() {
            // Blocks in the running transaction force a commit first, so the
            // log can only be emptied by the caller's next commit + checkpoint.
            let pending: Vec<u64> = self.checkpoint_blocks.iter().copied().collect();
            for block in pending {
                if let Some(entry) = self.cache.entries.get_mut(&block) {
                    entry.checkpoint = true;
                }
            }
            return self.device.flush().map_err(|_| VfsError::IoError);
        }
        self.device.flush().map_err(|_| VfsError::IoError)?;
        if let Some(journal) = self.journal.as_mut() {
            journal.mark_empty()?;
        }
        if self.tx_blocks.is_empty() {
            self.set_recover_flag(false)?;
        }
        Ok(())
    }

    /// Persist the needs-recovery flag out of band, as Linux does at mount.
    ///
    /// Works from the on-disk superblock: the cached copy can hold uncommitted
    /// fields such as the orphan list head, which must not reach disk early.
    fn set_recover_flag(&mut self, on: bool) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let (block, offset) = self.super_location();
        let apply = |record: &mut [u8]| {
            let incompat = le32(record, 0x60);
            let updated = if on {
                incompat | INCOMPAT_RECOVER
            } else {
                incompat & !INCOMPAT_RECOVER
            };
            put32(record, 0x60, updated);
            super_checksum_set(&geometry, record);
        };
        let mut disk = vec![0u8; geometry.block_size];
        self.device_read(block, 1, &mut disk)?;
        apply(&mut disk[offset..offset + 1024]);
        self.device_write(block, 1, &disk)?;
        self.device.flush().map_err(|_| VfsError::IoError)?;
        self.load(block)?;
        let entry = self.cache.entries.get_mut(&block).unwrap();
        apply(&mut entry.data[offset..offset + 1024]);
        Ok(())
    }

    fn sync_all(&mut self) -> Result<(), VfsError> {
        self.commit()?;
        if self.read_only || self.aborted {
            return Ok(());
        }
        self.checkpoint()?;
        Ok(())
    }

    /// Commit at operation boundaries once the transaction is big or old.
    fn operation_end(&mut self) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Ok(());
        }
        let limit = self
            .journal
            .as_ref()
            .map(|journal| (journal.capacity() / 4) as usize)
            .unwrap_or(1024);
        if self.tx_blocks.len() + self.ordered.len() / 8 >= limit
            || self.ordered.len() >= self.cache.limit / 2
        {
            self.commit()?;
        }
        Ok(())
    }

    fn operation_begin(&mut self, reap: Vec<u32>) -> Result<(), VfsError> {
        // Only safe between operations: every cached inode is stored by now.
        if self.inodes.len() >= 65536 {
            self.inodes.clear();
        }
        if self.read_only || self.aborted {
            return Ok(());
        }
        for ino in reap {
            if self.inode_raw(ino).is_ok() && self.links(ino).unwrap_or(1) == 0 {
                self.destroy_inode(ino)?;
            }
        }
        Ok(())
    }
}

impl Ext4Fs {
    fn begin(&self) -> Result<MutexGuard<'_, State>, VfsError> {
        let mut reap = core::mem::take(&mut *self.reap.lock());
        if !reap.is_empty() {
            // A new handle may have appeared after the old one queued this ino.
            let handles = self.handles.lock();
            reap.retain(|ino| !handles.get(ino).is_some_and(|weak| weak.strong_count() > 0));
            drop(handles);
            reap.sort_unstable();
            reap.dedup();
        }
        let mut state = self.state.lock();
        state.operation_begin(reap)?;
        Ok(state)
    }

    fn handle(self: &Arc<Self>, ino: u32, kind: InodeKind) -> Arc<Ext4Inode> {
        let mut handles = self.handles.lock();
        if let Some(existing) = handles.get(&ino).and_then(Weak::upgrade) {
            return existing;
        }
        let handle = Arc::new(Ext4Inode {
            fs: self.clone(),
            ino,
            kind,
            wb_registered: AtomicBool::new(false),
        });
        handles.insert(ino, Arc::downgrade(&handle));
        handle
    }

    fn strong(&self) -> Result<Arc<Ext4Fs>, VfsError> {
        self.self_ref.lock().upgrade().ok_or(VfsError::IoError)
    }

    /// Mount a volume, replaying its journal first when needed.
    pub fn mount(device: Arc<dyn BlockDevice>) -> Result<Arc<Self>, VfsError> {
        if device.info().block_size != SECTOR_SIZE {
            return Err(VfsError::InvalidArgument);
        }
        let device_ro = device.info().read_only;
        let mut geometry = read_geometry(&device)?;
        let mut read_only = device_ro;
        let (ro_only_reason, recovering) = feature_check(&device)?;
        if let Some(reason) = ro_only_reason {
            kwarn!("ext4: read-only mount: {}", reason);
            read_only = true;
        }

        // Recovery and journal setup happen before any cached metadata exists.
        let mut journal = None;
        if geometry.journal_inum != 0 {
            let map = load_journal_map(&device, &geometry)?;
            match Journal::open(
                device.clone(),
                geometry.block_size,
                map,
                geometry.metadata_csum(),
            ) {
                Ok(mut log) => {
                    if !log.is_empty() && !read_only {
                        let report = log.recover()?;
                        kinfo!(
                            "ext4: journal replayed: {} transactions, {} blocks, {} revoked",
                            report.transactions,
                            report.blocks,
                            report.revoked
                        );
                        geometry = read_geometry(&device)?;
                    } else if !log.is_empty() {
                        return Err(VfsError::ReadOnlyFs);
                    }
                    if !read_only {
                        log.adopt_features(&geometry.uuid)?;
                    }
                    journal = Some(log);
                }
                Err(VfsError::NotSupported) => {
                    if recovering {
                        return Err(VfsError::NotSupported);
                    }
                    kwarn!("ext4: journal format unsupported; read-only mount");
                    read_only = true;
                }
                Err(error) => return Err(error),
            }
        }

        let frames = crate::mm::pmm::stats().free as usize;
        let limit = (frames / 4).clamp(1024, 256 * 1024 * 1024 / geometry.block_size);
        let dev_id = NEXT_EXT4_DEV_ID.fetch_add(1, Ordering::Relaxed);
        // Keep page cache identities separate from exported Linux dev_t.
        let st_dev = crate::block::devices_with_ids()
            .into_iter()
            .find(|(_, d)| Arc::ptr_eq(d, &device))
            .map_or(dev_id, |(id, _)| crate::vfs::abi::makedev(8, id as u64));
        let mut state = State {
            dev_id,
            device,
            geometry: geometry.clone(),
            read_only,
            aborted: false,
            cache: BlockCache {
                entries: BTreeMap::new(),
                lru: BTreeMap::new(),
                tick: 0,
                limit,
                hits: 0,
                misses: 0,
            },
            journal,
            tx_blocks: BTreeSet::new(),
            checkpoint_blocks: BTreeSet::new(),
            ordered: BTreeSet::new(),
            revokes: BTreeSet::new(),
            pending_free: BTreeSet::new(),
            dirty_block_bitmaps: BTreeSet::new(),
            dirty_inode_bitmaps: BTreeSet::new(),
            dirty_groups: BTreeSet::new(),
            super_dirty: false,
            inodes: BTreeMap::new(),
            free_blocks: 0,
            free_inodes: 0,
            last_group: 0,
            tx_started_micros: 0,
            commits: 0,
        };

        // On-disk totals are advisory after a crash, so derive them from groups.
        for group in 0..geometry.group_count {
            let record = state.desc(group)?;
            state.free_blocks += u64::from(state.free_blocks_of(&record));
            state.free_inodes += state.free_inodes_of(&record);
        }
        if !read_only {
            let orphans = state.process_orphans()?;
            if orphans != 0 {
                kinfo!("ext4: cleaned up {} orphan inodes", orphans);
                state.commit()?;
            }
        }
        kinfo!(
            "ext4: mounted {} blocks of {} bytes, {} free, journal={}, csum={}, {}",
            geometry.blocks_count,
            geometry.block_size,
            state.free_blocks,
            state.journal.is_some(),
            geometry.metadata_csum(),
            if read_only { "ro" } else { "rw" }
        );
        let filesystem = Arc::new(Self {
            st_dev,
            dev_id,
            read_only,
            state: Mutex::new(state),
            geometry,
            handles: SpinLock::new(BTreeMap::new()),
            reap: SpinLock::new(Vec::new()),
            self_ref: SpinLock::new(Weak::new()),
            flusher_started: AtomicBool::new(false),
        });
        *filesystem.self_ref.lock() = Arc::downgrade(&filesystem);
        Ok(filesystem)
    }

    /// Start the periodic commit thread once the scheduler can run it.
    pub fn start_flusher(self: &Arc<Self>) {
        if self.flusher_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let filesystem = self.clone();
        let _ = crate::sched::spawn(
            move || {
                loop {
                    crate::sched::sleep_micros(COMMIT_INTERVAL_MICROS);
                    if !filesystem.read_only {
                        let _ = page_cache::sync_device(filesystem.dev_id);
                    }
                    if let Ok(mut state) = filesystem.begin() {
                        let age =
                            crate::time::uptime_micros().saturating_sub(state.tx_started_micros);
                        let idle = state.tx_blocks.is_empty() && state.ordered.is_empty();
                        if !idle && age >= COMMIT_INTERVAL_MICROS {
                            let _ = state.commit();
                        }
                    }
                }
            },
            0,
        );
    }
}

fn read_geometry(device: &Arc<dyn BlockDevice>) -> Result<Geometry, VfsError> {
    let mut raw = vec![0u8; 1024];
    device
        .read_blocks(SUPER_OFFSET / SECTOR_SIZE as u64, 2, &mut raw)
        .map_err(|_| VfsError::IoError)?;
    if le16(&raw, 0x38) != SUPER_MAGIC {
        return Err(VfsError::InvalidArgument);
    }
    let shift = le32(&raw, 0x18);
    if shift > 2 {
        return Err(VfsError::NotSupported);
    }
    let block_size = 1024usize << shift;
    let incompat = le32(&raw, 0x60);
    let ro_compat = le32(&raw, 0x64);
    let has_64 = incompat & INCOMPAT_64BIT != 0;
    let blocks_low = u64::from(le32(&raw, 0x04));
    let blocks_high = if has_64 {
        u64::from(le32(&raw, 0x150))
    } else {
        0
    };
    let blocks_count = (blocks_high << 32) | blocks_low;
    let first_data_block = u64::from(le32(&raw, 0x14));
    let blocks_per_group = le32(&raw, 0x20);
    let inodes_per_group = le32(&raw, 0x28);
    let inodes_count = le32(&raw, 0x00);
    let revision = le32(&raw, 0x4C);
    let inode_size = if revision >= 1 {
        usize::from(le16(&raw, 0x58))
    } else {
        128
    };
    let desc_size = if has_64 {
        usize::from(le16(&raw, 0xFE)).max(32)
    } else {
        32
    };
    if blocks_per_group == 0
        || inodes_per_group == 0
        || blocks_count <= first_data_block
        || inode_size < 128
        || inode_size > block_size
        || !inode_size.is_power_of_two()
        || desc_size > block_size
        || (blocks_per_group as usize) > block_size * 8
    {
        return Err(VfsError::InvalidArgument);
    }
    let group_count = (blocks_count - first_data_block).div_ceil(u64::from(blocks_per_group));
    let group_count = u32::try_from(group_count).map_err(|_| VfsError::InvalidArgument)?;
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&raw[0x68..0x78]);
    let csum_seed = if incompat & INCOMPAT_CSUM_SEED != 0 {
        le32(&raw, 0x270)
    } else {
        crc32c(!0, &uuid)
    };
    let journal_inum = if le32(&raw, 0x5C) & COMPAT_HAS_JOURNAL != 0 {
        le32(&raw, 0xE0)
    } else {
        0
    };
    let hash_seed = [
        le32(&raw, 0xEC),
        le32(&raw, 0xF0),
        le32(&raw, 0xF4),
        le32(&raw, 0xF8),
    ];
    let def_hash_version = raw[0xFC];
    let sb_flags = le32(&raw, 0x160);
    Ok(Geometry {
        block_size,
        first_data_block,
        blocks_count,
        blocks_per_group,
        inodes_per_group,
        inode_size,
        inodes_count,
        desc_size,
        group_count,
        reserved_gdt: u32::from(le16(&raw, 0xCE)),
        incompat,
        ro_compat,
        csum_seed,
        journal_inum,
        desc_per_block: (block_size / desc_size) as u32,
        sparse_super: ro_compat & RO_SPARSE_SUPER != 0,
        uuid,
        hash_seed,
        def_hash_version,
        sb_flags,
    })
}

/// Returns `(reason to force read-only, needs journal recovery)`.
fn feature_check(device: &Arc<dyn BlockDevice>) -> Result<(Option<String>, bool), VfsError> {
    let mut raw = vec![0u8; 1024];
    device
        .read_blocks(SUPER_OFFSET / SECTOR_SIZE as u64, 2, &mut raw)
        .map_err(|_| VfsError::IoError)?;
    let incompat = le32(&raw, 0x60);
    let ro_compat = le32(&raw, 0x64);
    if incompat & !INCOMPAT_SUPPORTED != 0 {
        kwarn!(
            "ext4: unsupported INCOMPAT features {:#x}",
            incompat & !INCOMPAT_SUPPORTED
        );
        return Err(VfsError::NotSupported);
    }
    let reason = (ro_compat & !RO_SUPPORTED != 0).then(|| {
        alloc::format!(
            "unsupported RO_COMPAT features {:#x}",
            ro_compat & !RO_SUPPORTED
        )
    });
    Ok((reason, incompat & INCOMPAT_RECOVER != 0))
}

/// Read the journal inode's extents directly from disk, without any cache.
fn load_journal_map(
    device: &Arc<dyn BlockDevice>,
    geometry: &Geometry,
) -> Result<JournalMap, VfsError> {
    let size = geometry.block_size;
    let per = size / SECTOR_SIZE;
    let read = |block: u64, out: &mut [u8]| -> Result<(), VfsError> {
        device
            .read_blocks(block * per as u64, per, out)
            .map_err(|_| VfsError::IoError)
    };
    let ino = geometry.journal_inum;
    let group = (ino - 1) / geometry.inodes_per_group;
    let index = ((ino - 1) % geometry.inodes_per_group) as usize;
    let mut block = vec![0u8; size];
    let desc_block = geometry.first_data_block + 1 + u64::from(group / geometry.desc_per_block);
    read(desc_block, &mut block)?;
    let record = (group % geometry.desc_per_block) as usize * geometry.desc_size;
    let table_high = if geometry.desc_size >= 64 {
        le32(&block, record + 0x28)
    } else {
        0
    };
    let table = (u64::from(table_high) << 32) | u64::from(le32(&block, record + 8));
    let byte = index * geometry.inode_size;
    read(table + (byte / size) as u64, &mut block)?;
    let offset = byte % size;
    let raw = block[offset..offset + geometry.inode_size].to_vec();
    if le32(&raw, 0x20) & FL_EXTENTS == 0 {
        return Err(VfsError::NotSupported);
    }
    let mut map = JournalMap::new();
    let root = raw[INODE_BLOCK_OFFSET..INODE_BLOCK_OFFSET + INODE_BLOCK_LEN].to_vec();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if le16(&node, 0) != EXTENT_MAGIC {
            return Err(VfsError::IoError);
        }
        let entries = usize::from(le16(&node, 2));
        let depth = le16(&node, 6);
        for entry in 0..entries {
            let at = 12 + entry * 12;
            if depth == 0 {
                let length = u32::from(le16(&node, at + 4));
                let physical =
                    (u64::from(le16(&node, at + 6)) << 32) | u64::from(le32(&node, at + 8));
                map.push((le32(&node, at), physical, length.min(32768)));
            } else {
                let child = (u64::from(le16(&node, at + 8)) << 32) | u64::from(le32(&node, at + 4));
                let mut child_block = vec![0u8; size];
                read(child, &mut child_block)?;
                stack.push(child_block);
            }
        }
    }
    Ok(map)
}

impl Drop for Ext4Inode {
    fn drop(&mut self) {
        let mut handles = self.fs.handles.lock();
        if let Some(weak) = handles.get(&self.ino)
            && weak.strong_count() == 0
        {
            handles.remove(&self.ino);
        }
        drop(handles);
        // Liveness is decided under the state lock in task context.
        self.fs.reap.lock().push(self.ino);
    }
}

impl Ext4Inode {
    fn ensure_writeback(&self) {
        if !self.wb_registered.swap(true, Ordering::AcqRel) {
            page_cache::register_writeback(
                self.fs.device_id(),
                u64::from(self.ino),
                Arc::new(Ext4PageWriteback {
                    fs: Arc::downgrade(&self.fs),
                    ino: self.ino,
                }),
            );
        }
    }

    fn name_ok(name: &str) -> Result<(), VfsError> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > MAX_NAME {
            return Err(VfsError::NameTooLong);
        }
        Ok(())
    }

    fn as_directory(&self) -> Result<(), VfsError> {
        if self.kind == InodeKind::Directory {
            Ok(())
        } else {
            Err(VfsError::NotADirectory)
        }
    }

    fn create_node(
        &self,
        name: &str,
        kind: InodeKind,
        permissions: u32,
        rdev: Option<u64>,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.as_directory()?;
        Self::name_ok(name)?;
        let mut state = self.fs.begin()?;
        if state.read_only {
            return Err(VfsError::ReadOnlyFs);
        }
        if state.dir_lookup(self.ino, name)?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        state.ensure_dir_linear(self.ino)?;
        let ino = state.new_inode(self.ino, kind, permissions)?;
        if let Some(rdev) = rdev {
            let major = crate::vfs::abi::major(rdev);
            let minor = crate::vfs::abi::minor(rdev);
            let encoded = ((minor & 0xFF) | (major << 8) | ((minor & !0xFF) << 12)) as u32;
            put32(
                &mut state.inode_mut(ino)?.raw,
                INODE_BLOCK_OFFSET + 4,
                encoded,
            );
        }
        if kind == InodeKind::Directory {
            state.set_links(ino, 2)?;
            state.init_directory(ino, self.ino)?;
            state.dir_links_inc(self.ino)?;
        } else {
            state.set_links(ino, 1)?;
        }
        state.inode_store(ino)?;
        if let Err(error) = state.dir_add(self.ino, name, ino, file_type_of(kind)) {
            state.abandon_new_inode(ino, kind, self.ino)?;
            return Err(error);
        }
        state.touch_dir(self.ino)?;
        state.operation_end()?;
        drop(state);
        let filesystem = self.fs.strong()?;
        Ok(filesystem.handle(ino, kind))
    }
}

impl State {
    /// Undo `new_inode` after the parent entry could not be added.
    fn abandon_new_inode(
        &mut self,
        ino: u32,
        kind: InodeKind,
        parent: u32,
    ) -> Result<(), VfsError> {
        if self.inode_raw(ino)?.len() >= 0x24 && le32(self.inode_raw(ino)?, 0x20) & FL_EXTENTS != 0
        {
            self.extent_truncate(ino, 0)?;
        }
        let directory = kind == InodeKind::Directory;
        if directory {
            self.dir_links_dec(parent)?;
            self.inode_store(parent)?;
        }
        let memory = self.inode_mut(ino)?;
        put16(&mut memory.raw, 0x1A, 0);
        put32(&mut memory.raw, 0x14, now_seconds() as u32);
        self.inode_store(ino)?;
        self.free_inode_bit(ino, directory)?;
        self.inodes.remove(&ino);
        Ok(())
    }

    fn init_directory(&mut self, ino: u32, parent: u32) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let goal = self.inode_goal(ino);
        let (physical, _) = self.alloc_blocks(goal, 1)?;
        self.extent_insert(
            ino,
            Extent {
                logical: 0,
                physical,
                length: 1,
                unwritten: false,
            },
        )?;
        self.adjust_blocks(ino, 1)?;
        self.store_extents(ino)?;
        let size = geometry.block_size;
        let seed = self.dir_seed(ino)?;
        let tail = if geometry.metadata_csum() { 12 } else { 0 };
        let raw = self.modify_fresh(physical)?;
        put32(raw, 0, ino);
        put16(raw, 4, 12);
        raw[6] = 1;
        raw[7] = FT_DIR;
        raw[8] = b'.';
        put32(raw, 12, parent);
        put16(raw, 16, (size - tail - 12) as u16);
        raw[18] = 2;
        raw[19] = FT_DIR;
        raw[20] = b'.';
        raw[21] = b'.';
        if tail != 0 {
            dirblock_tail_init(raw);
            dirblock_checksum_set(&geometry, seed, raw);
        }
        let memory = self.inode_mut(ino)?;
        Self::set_inode_size(&mut memory.raw, size as u64);
        Ok(())
    }
}

impl Inode for Ext4Inode {
    fn mmap(
        &self,
        space: &mut crate::user::UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        if self.kind != InodeKind::Regular || prot & crate::user::address_space::PROT_WRITE != 0 {
            return Err(VfsError::NoDevice);
        }
        let owner = self.fs.handle(self.ino, self.kind);
        space.map_lazy(address, length, prot, 5, Some(owner), offset, true)
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut state = self.fs.state.lock();
        state.stat(self.ino, self.fs.st_dev)
    }

    fn device_special(&self) -> bool {
        matches!(self.kind, InodeKind::CharDevice | InodeKind::BlockDevice)
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        let mut state = self.fs.begin()?;
        let now = now_seconds();
        let memory = state.inode_mut(self.ino)?;
        let current = le16(&memory.raw, 0);
        put16(
            &mut memory.raw,
            0,
            (current & S_IFMT) | (mode & 0o7777) as u16,
        );
        State::set_times(&mut memory.raw, false, false, true, now);
        state.inode_store(self.ino)?;
        state.operation_end()
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut state = self.fs.begin()?;
        let now = now_seconds();
        let memory = state.inode_mut(self.ino)?;
        if uid != u32::MAX {
            put16(&mut memory.raw, 0x02, uid as u16);
            put16(&mut memory.raw, 0x78, (uid >> 16) as u16);
        }
        if gid != u32::MAX {
            put16(&mut memory.raw, 0x18, gid as u16);
            put16(&mut memory.raw, 0x7A, (gid >> 16) as u16);
        }
        State::set_times(&mut memory.raw, false, false, true, now);
        state.inode_store(self.ino)?;
        state.operation_end()
    }

    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        let mut state = self.fs.begin()?;
        let now = now_seconds();
        let memory = state.inode_mut(self.ino)?;
        let raw = &mut memory.raw;
        let has_extra = raw.len() > 128 && usize::from(le16(raw, 0x80)) + 128 >= 0x90;
        let encode = |seconds: i64, nanos: i64| {
            let epoch = ((seconds - i64::from(seconds as i32)) >> 32) as u32 & 3;
            epoch | ((nanos as u32) << 2)
        };
        if let Some((seconds, nanos)) = atime {
            put32(raw, 0x08, seconds as u32);
            if has_extra {
                put32(raw, 0x8C, encode(seconds, nanos));
            }
        }
        if let Some((seconds, nanos)) = mtime {
            put32(raw, 0x10, seconds as u32);
            if has_extra {
                put32(raw, 0x88, encode(seconds, nanos));
            }
        }
        State::set_times(raw, false, false, true, now);
        state.inode_store(self.ino)?;
        state.operation_end()
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        if self.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        if self.kind != InodeKind::Regular {
            let mut state = self.fs.state.lock();
            return state.read_file(self.ino, offset, buffer);
        }
        let file_size = {
            let mut state = self.fs.state.lock();
            State::inode_size(state.inode_raw(self.ino)?)
        };
        let ino = self.ino;
        page_cache::read_at(
            self.fs.device_id(),
            u64::from(ino),
            file_size,
            offset,
            buffer,
            &mut |page_idx, out| self.fs.read_page_raw(ino, page_idx, out),
        )
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, VfsError> {
        if self.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        if self.kind != InodeKind::Regular {
            let mut done = 0;
            while done < buffer.len() {
                let mut state = self.fs.begin()?;
                let written =
                    match state.write_file(self.ino, offset + done as u64, &buffer[done..]) {
                        Ok(written) => written,
                        Err(VfsError::NoSpace) if done > 0 => return Ok(done),
                        Err(error) => return Err(error),
                    };
                state.operation_end()?;
                if written == 0 {
                    break;
                }
                done += written;
            }
            return Ok(done);
        }
        if self.fs.read_only {
            return Err(VfsError::ReadOnlyFs);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buffer.len() as u64)
            .ok_or(VfsError::NoSpace)?;
        let old_size = {
            let mut state = self.fs.state.lock();
            if state.read_only || state.aborted {
                return Err(VfsError::ReadOnlyFs);
            }
            State::inode_size(state.inode_raw(self.ino)?)
        };
        self.ensure_writeback();
        let extended = end > old_size;
        if extended {
            let mut state = self.fs.begin()?;
            let cur = State::inode_size(state.inode_raw(self.ino)?);
            if end > cur {
                let now = now_seconds();
                let memory = state.inode_mut(self.ino)?;
                State::set_inode_size(&mut memory.raw, end);
                State::set_times(&mut memory.raw, false, true, true, now);
                state.inode_store(self.ino)?;
                state.operation_end()?;
            }
        }
        let dev_id = self.fs.device_id();
        let ino = self.ino;
        let res = page_cache::write_at(
            dev_id,
            u64::from(ino),
            offset,
            buffer,
            &mut |page_idx, out| self.fs.read_page_raw(ino, page_idx, out),
            &mut |page_idx, data| self.fs.write_page_raw(ino, page_idx, data),
        );
        let written = match res {
            Ok(n) => n,
            Err(err) => {
                if extended
                    && let Ok(mut state) = self.fs.begin()
                    && state
                        .inode_raw(ino)
                        .is_ok_and(|raw| State::inode_size(raw) == end)
                    && let Ok(memory) = state.inode_mut(ino)
                {
                    State::set_inode_size(&mut memory.raw, old_size);
                    let _ = state.inode_store(ino);
                    let _ = state.operation_end();
                }
                return Err(err);
            }
        };
        if extended && written < buffer.len() {
            let actual = old_size.max(offset + written as u64);
            if let Ok(mut state) = self.fs.begin()
                && state
                    .inode_raw(ino)
                    .is_ok_and(|raw| State::inode_size(raw) == end)
                && let Ok(memory) = state.inode_mut(ino)
            {
                State::set_inode_size(&mut memory.raw, actual);
                let _ = state.inode_store(ino);
                let _ = state.operation_end();
            }
        }
        Ok(written)
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        if self.kind == InodeKind::Directory {
            return Err(VfsError::IsADirectory);
        }
        let mut state = self.fs.begin()?;
        let old_size = State::inode_size(state.inode_raw(self.ino)?);
        state.truncate_file(self.ino, size)?;
        state.operation_end()?;
        drop(state);
        if self.kind == InodeKind::Regular && size < old_size {
            page_cache::truncate_inode(self.fs.device_id(), u64::from(self.ino), size);
        }
        Ok(())
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>, VfsError> {
        self.as_directory()?;
        let mut state = self.fs.state.lock();
        let (ino, _) = state
            .dir_lookup(self.ino, name)?
            .ok_or(VfsError::NotFound)?;
        let mode = le16(state.inode_raw(ino)?, 0);
        let kind = kind_from_mode(mode)?;
        drop(state);
        Ok(self.fs.strong()?.handle(ino, kind))
    }

    fn create(&self, name: &str, kind: InodeKind, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        match kind {
            InodeKind::Regular | InodeKind::Fifo | InodeKind::Socket => {
                self.create_node(name, kind, mode, None)
            }
            _ => Err(VfsError::NotSupported),
        }
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, InodeKind::Directory, mode, None)
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, kind, mode, Some(rdev))
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if target.is_empty() || target.len() >= self.fs.geometry.block_size {
            return Err(VfsError::NameTooLong);
        }
        let created = self.create_node(name, InodeKind::Symlink, 0o777, None)?;
        let ino = created.metadata()?.ino as u32;
        let mut state = self.fs.begin()?;
        if target.len() <= FAST_SYMLINK_MAX {
            let memory = state.inode_mut(ino)?;
            let flags = le32(&memory.raw, 0x20) & !FL_EXTENTS;
            put32(&mut memory.raw, 0x20, flags);
            let field = &mut memory.raw[INODE_BLOCK_OFFSET..INODE_BLOCK_OFFSET + INODE_BLOCK_LEN];
            field.fill(0);
            field[..target.len()].copy_from_slice(target.as_bytes());
            State::set_inode_size(&mut memory.raw, target.len() as u64);
            state.inode_store(ino)?;
        } else {
            state.write_file(ino, 0, target.as_bytes())?;
        }
        state.operation_end()?;
        Ok(created)
    }

    fn readlink(&self) -> Result<String, VfsError> {
        if self.kind != InodeKind::Symlink {
            return Err(VfsError::InvalidArgument);
        }
        let mut state = self.fs.state.lock();
        let raw = state.inode_raw(self.ino)?.to_vec();
        let size = State::inode_size(&raw) as usize;
        if size >= self.fs.geometry.block_size {
            return Err(VfsError::IoError);
        }
        let bytes = if le32(&raw, 0x20) & FL_EXTENTS == 0 && size <= FAST_SYMLINK_MAX {
            raw[INODE_BLOCK_OFFSET..INODE_BLOCK_OFFSET + size].to_vec()
        } else {
            let mut buffer = vec![0u8; size];
            state.read_file(self.ino, 0, &mut buffer)?;
            buffer
        };
        String::from_utf8(bytes).map_err(|_| VfsError::IoError)
    }

    fn unlink(&self, name: &str) -> Result<(), VfsError> {
        self.as_directory()?;
        let mut state = self.fs.begin()?;
        let (ino, _) = state
            .dir_lookup(self.ino, name)?
            .ok_or(VfsError::NotFound)?;
        let mode = le16(state.inode_raw(ino)?, 0);
        if mode & S_IFMT == S_IFDIR {
            return Err(VfsError::IsADirectory);
        }
        state.dir_remove(self.ino, name)?;
        let links = state.links(ino)?.saturating_sub(1);
        state.set_links(ino, links)?;
        let now = now_seconds();
        State::set_times(&mut state.inode_mut(ino)?.raw, false, false, true, now);
        state.inode_store(ino)?;
        if links == 0 {
            state.orphan_add(ino)?;
        }
        state.touch_dir(self.ino)?;
        state.operation_end()?;
        drop(state);
        if links == 0 {
            self.fs.reap_if_unreferenced(ino);
        }
        Ok(())
    }

    fn rmdir(&self, name: &str) -> Result<(), VfsError> {
        self.as_directory()?;
        let mut state = self.fs.begin()?;
        let (ino, _) = state
            .dir_lookup(self.ino, name)?
            .ok_or(VfsError::NotFound)?;
        let mode = le16(state.inode_raw(ino)?, 0);
        if mode & S_IFMT != S_IFDIR {
            return Err(VfsError::NotADirectory);
        }
        if !state.dir_is_empty(ino)? {
            return Err(VfsError::NotEmpty);
        }
        state.dir_remove(self.ino, name)?;
        state.set_links(ino, 0)?;
        state.inode_store(ino)?;
        state.orphan_add(ino)?;
        state.dir_links_dec(self.ino)?;
        state.touch_dir(self.ino)?;
        state.operation_end()?;
        drop(state);
        self.fs.reap_if_unreferenced(ino);
        Ok(())
    }

    fn link(&self, name: &str, target: &Arc<dyn Inode>) -> Result<(), VfsError> {
        self.as_directory()?;
        Self::name_ok(name)?;
        let any: Arc<dyn core::any::Any + Send + Sync> = target.clone();
        let target = any
            .downcast::<Ext4Inode>()
            .map_err(|_| VfsError::CrossDevice)?;
        if !Arc::ptr_eq(&target.fs, &self.fs) {
            return Err(VfsError::CrossDevice);
        }
        if target.kind == InodeKind::Directory {
            return Err(VfsError::NotPermitted);
        }
        let mut state = self.fs.begin()?;
        if state.dir_lookup(self.ino, name)?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        let links = state.links(target.ino)?;
        if links >= 65000 {
            return Err(VfsError::TooManyLinks);
        }
        state.dir_add(self.ino, name, target.ino, file_type_of(target.kind))?;
        state.set_links(target.ino, links + 1)?;
        let now = now_seconds();
        State::set_times(
            &mut state.inode_mut(target.ino)?.raw,
            false,
            false,
            true,
            now,
        );
        state.inode_store(target.ino)?;
        state.touch_dir(self.ino)?;
        state.operation_end()
    }

    fn rename(
        &self,
        old_name: &str,
        new_parent: &Arc<dyn Inode>,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), VfsError> {
        self.as_directory()?;
        Self::name_ok(new_name)?;
        let any: Arc<dyn core::any::Any + Send + Sync> = new_parent.clone();
        let destination = any
            .downcast::<Ext4Inode>()
            .map_err(|_| VfsError::CrossDevice)?;
        if !Arc::ptr_eq(&destination.fs, &self.fs) {
            return Err(VfsError::CrossDevice);
        }
        destination.as_directory()?;
        let mut state = self.fs.begin()?;
        let (ino, ftype) = state
            .dir_lookup(self.ino, old_name)?
            .ok_or(VfsError::NotFound)?;
        let moving_dir = le16(state.inode_raw(ino)?, 0) & S_IFMT == S_IFDIR;
        if moving_dir {
            // A directory may not move underneath itself.
            let mut cursor = destination.ino;
            let mut guard = 0;
            while cursor != ROOT_INO && guard < 4096 {
                if cursor == ino {
                    return Err(VfsError::InvalidArgument);
                }
                let parent = state.dir_lookup(cursor, "..")?.ok_or(VfsError::IoError)?.0;
                if parent == cursor {
                    break;
                }
                cursor = parent;
                guard += 1;
            }
        }
        let mut replaced = None;
        if let Some((existing, _)) = state.dir_lookup(destination.ino, new_name)? {
            if existing == ino {
                return Ok(());
            }
            if no_replace {
                return Err(VfsError::AlreadyExists);
            }
            let existing_dir = le16(state.inode_raw(existing)?, 0) & S_IFMT == S_IFDIR;
            match (moving_dir, existing_dir) {
                (true, false) => return Err(VfsError::NotADirectory),
                (false, true) => return Err(VfsError::IsADirectory),
                (true, true) if !state.dir_is_empty(existing)? => {
                    return Err(VfsError::NotEmpty);
                }
                _ => {}
            }
            state.ensure_dir_linear(self.ino)?;
            state.ensure_dir_linear(destination.ino)?;
            if moving_dir && destination.ino != self.ino {
                state.ensure_dir_linear(ino)?;
            }
            state.dir_remove(destination.ino, new_name)?;
            replaced = Some((existing, existing_dir));
        } else {
            state.ensure_dir_linear(self.ino)?;
            state.ensure_dir_linear(destination.ino)?;
            if moving_dir && destination.ino != self.ino {
                state.ensure_dir_linear(ino)?;
            }
        }
        state.dir_add(destination.ino, new_name, ino, ftype)?;
        state.dir_remove(self.ino, old_name)?;
        if moving_dir && destination.ino != self.ino {
            state.dir_set_parent(ino, destination.ino)?;
            state.dir_links_dec(self.ino)?;
            if replaced.is_none_or(|(_, is_dir)| !is_dir) {
                state.dir_links_inc(destination.ino)?;
            }
        } else if moving_dir && replaced.is_some_and(|(_, is_dir)| is_dir) {
            state.dir_links_dec(destination.ino)?;
        }
        let mut orphaned = None;
        if let Some((existing, is_dir)) = replaced {
            let remaining = if is_dir {
                0
            } else {
                state.links(existing)?.saturating_sub(1)
            };
            state.set_links(existing, remaining)?;
            state.inode_store(existing)?;
            if remaining == 0 {
                state.orphan_add(existing)?;
                orphaned = Some(existing);
            }
        }
        let now = now_seconds();
        State::set_times(&mut state.inode_mut(ino)?.raw, false, false, true, now);
        state.inode_store(ino)?;
        state.touch_dir(self.ino)?;
        if destination.ino != self.ino {
            state.touch_dir(destination.ino)?;
        }
        state.operation_end()?;
        drop(state);
        if let Some(existing) = orphaned {
            self.fs.reap_if_unreferenced(existing);
        }
        Ok(())
    }

    fn readdir(&self) -> Result<Vec<DirEntry>, VfsError> {
        self.as_directory()?;
        let mut state = self.fs.state.lock();
        let mut entries = Vec::new();
        state.dir_scan(self.ino, |_, _, _, inode, _, ftype, name| {
            if let Ok(name) = core::str::from_utf8(name) {
                entries.push((inode, ftype, String::from(name)));
            }
            false
        })?;
        let mut result = Vec::with_capacity(entries.len());
        for (ino, ftype, name) in entries {
            let kind = match ftype {
                FT_REG => InodeKind::Regular,
                FT_DIR => InodeKind::Directory,
                FT_CHR => InodeKind::CharDevice,
                FT_BLK => InodeKind::BlockDevice,
                FT_FIFO => InodeKind::Fifo,
                FT_SOCK => InodeKind::Socket,
                FT_SYMLINK => InodeKind::Symlink,
                _ => kind_from_mode(le16(state.inode_raw(ino)?, 0))?,
            };
            result.push(DirEntry {
                ino: u64::from(ino),
                name,
                kind,
            });
        }
        Ok(result)
    }

    fn sync_file_range(&self, start: u64, end: u64, flags: u32) -> Result<(), VfsError> {
        if self.kind == InodeKind::Regular {
            page_cache::sync_file_range(
                self.fs.device_id(),
                u64::from(self.ino),
                start,
                end,
                flags,
            )?;
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), VfsError> {
        if self.kind == InodeKind::Regular {
            page_cache::sync_inode_registered(self.fs.device_id(), u64::from(self.ino))?;
        }
        let mut state = self.fs.begin()?;
        state.commit()
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        let mut state = self.fs.state.lock();
        state.xattr_get(self.ino, name)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        let mut state = self.fs.begin()?;
        state.xattr_set(self.ino, name, value, flags)?;
        state.operation_end()
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        let mut state = self.fs.state.lock();
        state.xattr_list(self.ino)
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        let mut state = self.fs.begin()?;
        state.xattr_remove(self.ino, name)?;
        state.operation_end()
    }
}

impl Ext4Fs {
    fn device_id(&self) -> u64 {
        self.dev_id
    }

    /// Queue an unlinked inode for deletion when no handle remains open.
    fn reap_if_unreferenced(&self, ino: u32) {
        let live = self
            .handles
            .lock()
            .get(&ino)
            .is_some_and(|weak| weak.strong_count() > 0);
        if !live {
            self.reap.lock().push(ino);
        }
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        let state = self.state.lock();
        (state.cache.hits, state.cache.misses, state.commits)
    }

    /// Read one 4 KiB page directly from an ext4 inode for page-cache fill.
    /// Trailing bytes beyond EOF are zeroed.
    pub fn read_page_raw(
        &self,
        ino: u32,
        page_idx: u64,
        out: &mut [u8; 4096],
    ) -> Result<usize, VfsError> {
        let offset = page_idx
            .checked_mul(4096)
            .ok_or(VfsError::InvalidArgument)?;
        out.fill(0);
        let mut state = self.state.lock();
        state.read_file(ino, offset, out)
    }

    /// Write one 4 KiB page directly to an ext4 inode for page-cache writeback.
    pub fn write_page_raw(
        &self,
        ino: u32,
        page_idx: u64,
        data: &[u8; 4096],
    ) -> Result<(), VfsError> {
        let offset = page_idx
            .checked_mul(4096)
            .ok_or(VfsError::InvalidArgument)?;
        let mut state = self.begin()?;
        let file_size = State::inode_size(state.inode_raw(ino)?);
        if offset >= file_size {
            return Ok(());
        }
        let write_len = (file_size - offset).min(4096) as usize;
        let mut done = 0usize;
        while done < write_len {
            let written = state.write_file(ino, offset + done as u64, &data[done..write_len])?;
            if written == 0 {
                return Err(VfsError::NoSpace);
            }
            done += written;
        }
        // The page cache must not report completion while the data is
        // still queued in ext4's second-level ordered block cache.
        let size = state.geometry.block_size as u64;
        let mut blocks = Vec::new();
        for logical in offset / size..(offset + write_len as u64).div_ceil(size) {
            let (physical, _) = state.map_block(ino, logical as u32)?;
            let block = physical.ok_or(VfsError::IoError)?;
            if state.ordered.contains(&block) {
                blocks.push(block);
            }
        }
        state.write_data_blocks(&blocks)?;
        state.operation_end()
    }
}

impl FileSystem for Ext4Fs {
    fn fs_type(&self) -> &'static str {
        "ext4"
    }

    fn root_inode(&self) -> Arc<dyn Inode> {
        let strong = self
            .strong()
            .expect("mounted ext4 filesystem outlives its root");
        strong.handle(ROOT_INO, InodeKind::Directory)
    }

    fn statfs(&self) -> Result<StatFs, VfsError> {
        let state = self.state.lock();
        Ok(StatFs {
            magic: EXT4_SUPER_MAGIC,
            block_size: self.geometry.block_size as u64,
            total_blocks: self.geometry.blocks_count,
            free_blocks: state.free_blocks,
            total_files: u64::from(self.geometry.inodes_count),
            free_files: u64::from(state.free_inodes),
            max_name_len: MAX_NAME as u64,
        })
    }

    fn sync(&self) -> Result<(), VfsError> {
        page_cache::sync_device(self.dev_id)?;
        let mut state = self.begin()?;
        state.sync_all()
    }
}

/// Self-test covering `dir_index` (2-level htree lookup + write conversion to
/// linear directory), in-inode and external-block `xattr` CRUD with persistence
/// across remount, and `read_page_raw` / `write_page_raw`.
pub fn test_htree_and_xattr() {
    use crate::block::ramdisk::RamDisk;

    const BLOCK_SIZE: usize = 4096;
    const TOTAL_BLOCKS: u32 = 128;
    const INODES_COUNT: u32 = 64;
    const INODE_SIZE: usize = 256;
    const USED_BLOCKS: u32 = 13; // 0..13
    const USED_INODES: u32 = 14; // 1..=14

    let uuid = [0x42u8; 16];
    let hash_seed = [0x1122_3344u32, 0x5566_7788, 0x99AA_BBCC, 0xDDEE_FF00];
    let sb_flags = SB_FLAG_UNSIGNED_HASH | SB_FLAG_SIGNED_HASH;
    let csum_seed = crc32c(!0, &uuid);

    // Verify both HALF_MD4 and TEA dirhash variants produce valid even hashes.
    let (h_alpha, _) =
        dx_hash(DX_HASH_HALF_MD4, &hash_seed, b"alpha", sb_flags).expect("HALF_MD4 hash");
    let (h_beta, _) =
        dx_hash(DX_HASH_HALF_MD4, &hash_seed, b"beta", sb_flags).expect("HALF_MD4 hash");
    let (h_tea, _) = dx_hash(DX_HASH_TEA, &hash_seed, b"alpha", sb_flags).expect("TEA hash");
    assert_eq!(h_alpha & 1, 0);
    assert_eq!(h_beta & 1, 0);
    assert_eq!(h_tea & 1, 0);

    let geometry = Geometry {
        block_size: BLOCK_SIZE,
        first_data_block: 0,
        blocks_count: u64::from(TOTAL_BLOCKS),
        blocks_per_group: TOTAL_BLOCKS,
        inodes_per_group: INODES_COUNT,
        inode_size: INODE_SIZE,
        inodes_count: INODES_COUNT,
        desc_size: 64,
        group_count: 1,
        reserved_gdt: 0,
        incompat: INCOMPAT_FILETYPE | INCOMPAT_EXTENTS | INCOMPAT_64BIT,
        ro_compat: RO_EXTRA_ISIZE | RO_METADATA_CSUM | RO_DIR_NLINK,
        csum_seed,
        journal_inum: 0,
        desc_per_block: (BLOCK_SIZE / 64) as u32,
        sparse_super: false,
        uuid,
        hash_seed,
        def_hash_version: DX_HASH_HALF_MD4,
        sb_flags,
    };

    let disk = RamDisk::new(
        "ext4_htree_xattr",
        (TOTAL_BLOCKS as usize) * (BLOCK_SIZE / SECTOR_SIZE),
    );
    let write_blk = |blk: u64, data: &[u8]| {
        let per = BLOCK_SIZE / SECTOR_SIZE;
        disk.write_blocks(blk * per as u64, per, data)
            .expect("ramdisk write");
    };

    // Block 0: Superblock at offset 1024.
    let mut blk0 = vec![0u8; BLOCK_SIZE];
    {
        let sb = &mut blk0[1024..2048];
        put32(sb, 0x00, INODES_COUNT);
        put32(sb, 0x04, TOTAL_BLOCKS);
        put32(sb, 0x0C, TOTAL_BLOCKS - USED_BLOCKS);
        put32(sb, 0x10, INODES_COUNT - USED_INODES);
        put32(sb, 0x14, 0); // s_first_data_block
        put32(sb, 0x18, 2); // s_log_block_size -> 4096
        put32(sb, 0x20, TOTAL_BLOCKS);
        put32(sb, 0x28, INODES_COUNT);
        put16(sb, 0x38, SUPER_MAGIC);
        put32(sb, 0x4C, 1); // s_rev_level
        put32(sb, 0x54, 11); // s_first_ino
        put16(sb, 0x58, INODE_SIZE as u16);
        put32(sb, 0x5C, COMPAT_DIR_INDEX);
        put32(sb, 0x60, geometry.incompat);
        put32(sb, 0x64, geometry.ro_compat);
        sb[0x68..0x78].copy_from_slice(&uuid);
        put32(sb, 0xEC, hash_seed[0]);
        put32(sb, 0xF0, hash_seed[1]);
        put32(sb, 0xF4, hash_seed[2]);
        put32(sb, 0xF8, hash_seed[3]);
        sb[0xFC] = DX_HASH_HALF_MD4;
        put16(sb, 0xFE, 64); // s_desc_size
        put16(sb, 0x15C, 32); // s_min_extra_isize
        put16(sb, 0x15E, 32); // s_want_extra_isize
        put32(sb, 0x160, sb_flags);
        super_checksum_set(&geometry, sb);
    }
    write_blk(0, &blk0);

    // Block 2: Block bitmap.
    let mut bmap = vec![0u8; BLOCK_SIZE];
    for bit in 0..USED_BLOCKS as usize {
        bmap[bit / 8] |= 1 << (bit % 8);
    }
    for bit in TOTAL_BLOCKS as usize..BLOCK_SIZE * 8 {
        bmap[bit / 8] |= 1 << (bit % 8);
    }
    write_blk(2, &bmap);

    // Block 3: Inode bitmap.
    let mut imap = vec![0u8; BLOCK_SIZE];
    for bit in 0..USED_INODES as usize {
        imap[bit / 8] |= 1 << (bit % 8);
    }
    for bit in INODES_COUNT as usize..BLOCK_SIZE * 8 {
        imap[bit / 8] |= 1 << (bit % 8);
    }
    write_blk(3, &imap);

    // Block 1: Group descriptor 0.
    let mut gdt = vec![0u8; BLOCK_SIZE];
    {
        let desc = &mut gdt[0..64];
        put32(desc, 0x00, 2); // block bitmap
        put32(desc, 0x04, 3); // inode bitmap
        put32(desc, 0x08, 4); // inode table (blocks 4..8)
        put16(desc, 0x0C, (TOTAL_BLOCKS - USED_BLOCKS) as u16);
        put16(desc, 0x0E, (INODES_COUNT - USED_INODES) as u16);
        put16(desc, 0x10, 2); // used dirs: root(2) + htree_dir(12)
        put16(desc, 0x1C, (INODES_COUNT - USED_INODES) as u16); // itable_unused
        let bcrc = crc32c(csum_seed, &bmap[..(TOTAL_BLOCKS as usize / 8)]);
        put16(desc, 0x18, bcrc as u16);
        put16(desc, 0x38, (bcrc >> 16) as u16);
        let icrc = crc32c(csum_seed, &imap[..(INODES_COUNT as usize / 8)]);
        put16(desc, 0x1A, icrc as u16);
        put16(desc, 0x3A, (icrc >> 16) as u16);
        desc_checksum_set(&geometry, 0, desc);
    }
    write_blk(1, &gdt);

    // Helper to build a raw 256-byte inode with one optional extent.
    let make_inode = |ino: u32,
                      mode: u16,
                      nlink: u16,
                      size: u64,
                      flags: u32,
                      extent: Option<(u32, u64, u16)>|
     -> Vec<u8> {
        let mut raw = vec![0u8; INODE_SIZE];
        put16(&mut raw, 0x00, mode);
        put32(&mut raw, 0x04, size as u32);
        put32(&mut raw, 0x6C, (size >> 32) as u32);
        put16(&mut raw, 0x1A, nlink);
        put32(&mut raw, 0x20, flags);
        put32(&mut raw, 0x64, ino * 17 + 1); // generation
        put16(&mut raw, 0x80, 32); // i_extra_isize
        put16(&mut raw, INODE_BLOCK_OFFSET, EXTENT_MAGIC);
        put16(&mut raw, INODE_BLOCK_OFFSET + 4, 4);
        if let Some((logical, phys, len)) = extent {
            put32(&mut raw, 0x1C, u32::from(len) * (BLOCK_SIZE as u32 / 512));
            put16(&mut raw, INODE_BLOCK_OFFSET + 2, 1);
            let off = INODE_BLOCK_OFFSET + 12;
            put32(&mut raw, off, logical);
            put16(&mut raw, off + 4, len);
            put16(&mut raw, off + 6, (phys >> 32) as u16);
            put32(&mut raw, off + 8, phys as u32);
        }
        inode_checksum_set(&geometry, ino, &mut raw);
        raw
    };

    // Blocks 4..8: Inode table (16 inodes per 4 KiB block).
    let mut itab0 = vec![0u8; BLOCK_SIZE];
    let ino2 = make_inode(
        2,
        S_IFDIR | 0o755,
        3,
        BLOCK_SIZE as u64,
        FL_EXTENTS,
        Some((0, 8, 1)),
    );
    let ino12 = make_inode(
        12,
        S_IFDIR | 0o755,
        2,
        4 * BLOCK_SIZE as u64,
        FL_EXTENTS | FL_INDEX,
        Some((0, 9, 4)),
    );
    let ino13 = make_inode(13, S_IFREG | 0o644, 1, 0, FL_EXTENTS, None);
    let ino14 = make_inode(14, S_IFREG | 0o644, 1, 0, FL_EXTENTS, None);
    itab0[(2 - 1) * INODE_SIZE..2 * INODE_SIZE].copy_from_slice(&ino2);
    itab0[(12 - 1) * INODE_SIZE..12 * INODE_SIZE].copy_from_slice(&ino12);
    itab0[(13 - 1) * INODE_SIZE..13 * INODE_SIZE].copy_from_slice(&ino13);
    itab0[(14 - 1) * INODE_SIZE..14 * INODE_SIZE].copy_from_slice(&ino14);
    write_blk(4, &itab0);

    // Block 8: Root directory linear block (`.`, `..`, `htree_dir`).
    let usable = BLOCK_SIZE - 12;
    let mut root_blk = vec![0u8; BLOCK_SIZE];
    put32(&mut root_blk, 0, 2);
    put16(&mut root_blk, 4, 12);
    root_blk[6] = 1;
    root_blk[7] = FT_DIR;
    root_blk[8] = b'.';
    put32(&mut root_blk, 12, 2);
    put16(&mut root_blk, 16, 12);
    root_blk[18] = 2;
    root_blk[19] = FT_DIR;
    root_blk[20..22].copy_from_slice(b"..");
    let hdir_name = b"htree_dir";
    put32(&mut root_blk, 24, 12);
    put16(&mut root_blk, 28, (usable - 24) as u16);
    root_blk[30] = hdir_name.len() as u8;
    root_blk[31] = FT_DIR;
    root_blk[32..32 + hdir_name.len()].copy_from_slice(hdir_name);
    dirblock_tail_init(&mut root_blk);
    dirblock_checksum_set(
        &geometry,
        inode_seed(&geometry, 2, 2 * 17 + 1),
        &mut root_blk,
    );
    write_blk(8, &root_blk);

    // Build 2-level htree for `htree_dir` (ino 12):
    // logical 0 (phys 9) = dx_root (indirect_levels=1 -> logical 1)
    // logical 1 (phys 10) = dx_node (2 entries -> logical 2, logical 3)
    // logical 2 (phys 11) = leaf with lower-hash entry
    // logical 3 (phys 12) = leaf with higher-hash entry
    let ((first_name, first_ino, first_hash), (second_name, second_ino, second_hash)) =
        if h_alpha <= h_beta {
            (
                (b"alpha".as_slice(), 13u32, h_alpha),
                (b"beta".as_slice(), 14u32, h_beta),
            )
        } else {
            (
                (b"beta".as_slice(), 14u32, h_beta),
                (b"alpha".as_slice(), 13u32, h_alpha),
            )
        };
    let split_hash = if first_hash == second_hash {
        second_hash | 1
    } else {
        second_hash
    };

    let mut dx_root = vec![0u8; BLOCK_SIZE];
    put32(&mut dx_root, 0, 12);
    put16(&mut dx_root, 4, 12);
    dx_root[6] = 1;
    dx_root[7] = FT_DIR;
    dx_root[8] = b'.';
    put32(&mut dx_root, 12, 2);
    put16(&mut dx_root, 16, (BLOCK_SIZE - 12) as u16);
    dx_root[18] = 2;
    dx_root[19] = FT_DIR;
    dx_root[20..22].copy_from_slice(b"..");
    put32(&mut dx_root, 24, 0); // reserved_zero
    dx_root[28] = DX_HASH_HALF_MD4;
    dx_root[29] = 8; // info_length
    dx_root[30] = 1; // indirect_levels = 1 (2-level htree)
    dx_root[31] = 0;
    put16(&mut dx_root, 32, ((BLOCK_SIZE - 40) / 8) as u16); // limit
    put16(&mut dx_root, 34, 1); // count = 1
    put32(&mut dx_root, 36, 1); // logical block 1 (dx_node)
    write_blk(9, &dx_root);

    let mut dx_node = vec![0u8; BLOCK_SIZE];
    put32(&mut dx_node, 0, 0);
    put16(&mut dx_node, 4, BLOCK_SIZE as u16);
    put16(&mut dx_node, 8, ((BLOCK_SIZE - 16) / 8) as u16); // limit
    put16(&mut dx_node, 10, 2); // count = 2
    put32(&mut dx_node, 12, 2); // entry 0 -> logical block 2
    put32(&mut dx_node, 16, split_hash); // entry 1 hash
    put32(&mut dx_node, 20, 3); // entry 1 -> logical block 3
    write_blk(10, &dx_node);

    let hdir_seed = inode_seed(&geometry, 12, 12 * 17 + 1);
    let write_leaf = |phys: u64, name: &[u8], child_ino: u32| {
        let mut leaf = vec![0u8; BLOCK_SIZE];
        put32(&mut leaf, 0, child_ino);
        put16(&mut leaf, 4, usable as u16);
        leaf[6] = name.len() as u8;
        leaf[7] = FT_REG;
        leaf[8..8 + name.len()].copy_from_slice(name);
        dirblock_tail_init(&mut leaf);
        dirblock_checksum_set(&geometry, hdir_seed, &mut leaf);
        write_blk(phys, &leaf);
    };
    write_leaf(11, first_name, first_ino);
    write_leaf(12, second_name, second_ino);

    // 1. Mount and test fast htree lookup BEFORE any write mutation.
    let fs = Ext4Fs::mount(disk.clone()).expect("ext4 test mount failed");
    assert_eq!(fs.geometry.def_hash_version, DX_HASH_HALF_MD4);
    let root = fs.root_inode();
    let hdir = root.lookup("htree_dir").expect("lookup htree_dir");
    assert_eq!(
        hdir.lookup("alpha")
            .expect("dx alpha")
            .metadata()
            .unwrap()
            .ino,
        13
    );
    assert_eq!(
        hdir.lookup("beta")
            .expect("dx beta")
            .metadata()
            .unwrap()
            .ino,
        14
    );
    assert_eq!(hdir.lookup("missing").err(), Some(VfsError::NotFound));

    // 2. Mutate htree directory -> converts 2-level htree to clean linear dir.
    let gamma = hdir
        .create("gamma", InodeKind::Regular, 0o644)
        .expect("create in htree_dir");
    assert!(gamma.metadata().unwrap().ino >= 15);
    {
        let mut st = fs.state.lock();
        assert_eq!(le32(st.inode_raw(12).unwrap(), 0x20) & FL_INDEX, 0);
    }
    assert_eq!(
        hdir.lookup("alpha")
            .expect("alpha after convert")
            .metadata()
            .unwrap()
            .ino,
        13
    );
    let beta = hdir.lookup("beta").expect("beta after convert");
    assert_eq!(beta.metadata().unwrap().ino, 14);
    hdir.unlink("alpha").expect("unlink alpha in converted dir");
    assert_eq!(hdir.lookup("alpha").err(), Some(VfsError::NotFound));
    let sub = hdir.mkdir("sub", 0o755).expect("mkdir in converted dir");
    hdir.rename("gamma", &sub, "gamma2", false)
        .expect("rename in converted dir");
    assert!(sub.lookup("gamma2").is_ok());

    // 3. Test xattr validation, in-inode xattrs, and external-block xattrs.
    assert_eq!(beta.setxattr("", b"v", 0), Err(VfsError::InvalidArgument));
    assert_eq!(
        beta.setxattr("unknown.key", b"v", 0),
        Err(VfsError::NotSupported)
    );
    beta.setxattr("user.greeting", b"hello-ext4", XATTR_CREATE)
        .expect("setxattr user.greeting");
    assert_eq!(
        beta.setxattr("user.greeting", b"dup", XATTR_CREATE),
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(
        beta.setxattr("user.nope", b"v", XATTR_REPLACE),
        Err(VfsError::NoData)
    );
    beta.setxattr("user.greeting", b"updated-ext4", XATTR_REPLACE)
        .expect("replace user.greeting");
    assert_eq!(beta.getxattr("user.greeting").unwrap(), b"updated-ext4");
    beta.setxattr("security.capability", &[0x01, 0x00, 0x00, 0x02], 0)
        .expect("setxattr security.capability");
    beta.setxattr("trusted.overlay.opaque", b"y", 0)
        .expect("setxattr trusted.overlay.opaque");

    // Large value forces allocation of an external xattr block (`i_file_acl`).
    let big_val = vec![0xABu8; 1024];
    beta.setxattr("user.big", &big_val, 0)
        .expect("setxattr external block");
    assert_eq!(beta.getxattr("user.big").unwrap(), big_val);
    let listed = beta.listxattr().expect("listxattr");
    assert!(listed.iter().any(|k| k == "user.greeting"));
    assert!(listed.iter().any(|k| k == "security.capability"));
    assert!(listed.iter().any(|k| k == "trusted.overlay.opaque"));
    assert!(listed.iter().any(|k| k == "user.big"));

    // 4. Test page-cache integration end-to-end (buffered write -> cached read -> sync -> remount).
    let mut page_in = [0u8; 4096];
    page_in[0..8].copy_from_slice(b"PAGECACH");
    page_in[4088..4096].copy_from_slice(b"EXT4RAW!");
    assert_eq!(beta.write_at(0, &page_in).expect("ext4 cached write"), 4096);
    let mut page_out = [0x55u8; 4096];
    assert_eq!(
        beta.read_at(0, &mut page_out).expect("ext4 cached read"),
        4096
    );
    assert_eq!(page_out, page_in);

    // 5. Sync, drop, remount on the same RamDisk, and verify persistence.
    fs.sync().expect("ext4 sync");
    drop(beta);
    drop(sub);
    drop(gamma);
    drop(hdir);
    drop(root);
    drop(fs);

    let fs2 = Ext4Fs::mount(disk).expect("ext4 remount failed");
    let root2 = fs2.root_inode();
    let hdir2 = root2.lookup("htree_dir").expect("remount lookup htree_dir");
    assert_eq!(hdir2.lookup("alpha").err(), Some(VfsError::NotFound));
    let beta2 = hdir2.lookup("beta").expect("remount lookup beta");
    assert_eq!(beta2.getxattr("user.greeting").unwrap(), b"updated-ext4");
    assert_eq!(
        beta2.getxattr("security.capability").unwrap(),
        &[0x01, 0x00, 0x00, 0x02]
    );
    assert_eq!(beta2.getxattr("trusted.overlay.opaque").unwrap(), b"y");
    assert_eq!(beta2.getxattr("user.big").unwrap(), big_val);
    beta2.removexattr("user.big").expect("removexattr user.big");
    assert_eq!(beta2.getxattr("user.big"), Err(VfsError::NoData));
    assert_eq!(beta2.getxattr("user.greeting").unwrap(), b"updated-ext4");
    let mut page_out2 = [0u8; 4096];
    assert_eq!(fs2.read_page_raw(14, 0, &mut page_out2).unwrap(), 4096);
    assert_eq!(page_out2, page_in);
    let mut page_out3 = [0xAAu8; 4096];
    assert_eq!(beta2.read_at(0, &mut page_out3).unwrap(), 4096);
    assert_eq!(page_out3, page_in);

    kinfo!("ext4: htree + xattr self-test passed");
}

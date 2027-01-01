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
//! Locking: one `Mutex` serializes all metadata. Journal commit runs under it,
//! in `data=ordered` mode. A filesystem operation may not fail after it has
//! started mutating metadata unless the mutation is self-consistent, because the
//! running transaction always commits as a whole.
//!
//! Regular file data lives in the page cache only and moves between its frames
//! and the disk without the metadata lock. Writing to a file reserves space for
//! it; blocks are chosen when the pages are written out (delayed allocation).
//! Two rules keep a crash or a race from exposing old disk contents:
//! - a commit waits for data on its way to blocks that were allocated in the
//!   running transaction (`DataWrites`)
//! - blocks are freed after the page cache let go of the pages, which waits for
//!   I/O on them
//!
//! Lock order: `Ext4Inode::io`, page cache I/O, `Ext4Fs::state`. Nothing may
//! wait for a cached page while it holds the state.

mod format;
mod journal;
mod quota;

use self::format::*;
use self::journal::{Journal, JournalMap};
use super::acl::{self, Acl};
use crate::{
    block::{self, BlockDevice, Run, SECTOR_SIZE},
    hashmap::HashMap,
    kinfo, kwarn,
    mm::page_cache::{self, CachedPage, Mapping, PAGE_SIZE, PageBacking},
    sched::WaitQueueHead,
    sync::{Mutex, MutexGuard, SpinLock},
    user::uaccess::IoBuffer,
    vfs::{DirEntry, FileSystem, Inode, InodeKind, Stat, StatFs, VfsError},
};
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

static NEXT_EXT4_DEV_ID: AtomicU64 = AtomicU64::new(0xE400_0000_0000_0000);

const EXT4_SUPER_MAGIC: u64 = 0xEF53;
const READAHEAD_BLOCKS: u64 = 32;
/// Blocks kept back from delayed allocation, for the extent tree blocks it may
/// need: Linux's `ext4_calculate_resv_clusters`, 2 % but at most this many.
const MAX_RESERVED_BLOCKS: u64 = 4096;
/// Longest extents, written and unwritten.
const MAX_WRITTEN: u32 = 32768;
const MAX_UNWRITTEN: u32 = 32767;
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

impl Extent {
    /// Take in `next` if it continues this extent.
    fn join(&mut self, next: &Self) -> bool {
        let limit = if self.unwritten {
            MAX_UNWRITTEN
        } else {
            MAX_WRITTEN
        };
        let joins = self.logical + self.length == next.logical
            && self.physical + u64::from(self.length) == next.physical
            && self.unwritten == next.unwritten
            && self.length + next.length <= limit;
        if joins {
            self.length += next.length;
        }
        joins
    }

    /// The part from logical block `from` up to `to`, if there is any.
    fn part(&self, from: u32, to: u32) -> Option<Self> {
        let start = self.logical.max(from);
        let end = (self.logical + self.length).min(to);
        (start < end).then(|| Self {
            logical: start,
            physical: self.physical + u64::from(start - self.logical),
            length: end - start,
            unwritten: self.unwritten,
        })
    }
}

/// First bit in `from..limit` that is set, or clear if `clear`; else `limit`.
fn next_bit(bitmap: &[u8], mut from: usize, limit: usize, clear: bool) -> usize {
    while from < limit {
        let word = from / 64;
        let mut bits = u64::from_le_bytes(bitmap[word * 8..][..8].try_into().unwrap());
        if clear {
            bits = !bits;
        }
        bits &= u64::MAX << (from % 64);
        if bits != 0 {
            return (word * 64 + bits.trailing_zeros() as usize).min(limit);
        }
        from = (word + 1) * 64;
    }
    limit
}

/// The first run of `want` clear bits among `count`, searched from `begin` on
/// and then from the start, or else the longest run: first bit and length.
fn free_run(bitmap: &[u8], count: usize, begin: usize, want: u32) -> Option<(usize, u32)> {
    let mut best: Option<(usize, u32)> = None;
    for (low, high) in [(begin, count), (0, begin)] {
        let mut bit = next_bit(bitmap, low, high, true);
        while bit < high {
            let end = next_bit(bitmap, bit, count.min(bit + want as usize), false);
            let run = (end - bit) as u32;
            if run == want {
                return Some((bit, run));
            }
            if best.is_none_or(|(_, longest)| run > longest) {
                best = Some((bit, run));
            }
            bit = next_bit(bitmap, end, high, true);
        }
    }
    best
}

#[derive(Clone)]
struct CacheEntry {
    block: u64,
    data: alloc::boxed::Box<[u8]>,
    /// Used since the clock hand last passed.
    referenced: bool,
    /// Modified by the running transaction: must not reach its final location.
    running: bool,
    /// Committed to the log: must reach its final location before a checkpoint.
    checkpoint: bool,
    /// File data waiting for write-out (`data=ordered`).
    data_dirty: bool,
}

/// Metadata blocks, and the contents of long symbolic links. A clock chooses
/// what to drop.
struct BlockCache {
    index: HashMap<u64, u32>,
    slots: Vec<Option<CacheEntry>>,
    vacant: Vec<u32>,
    hand: usize,
    limit: usize,
    /// After finding every block pinned: do not look again before this size.
    retry_at: usize,
    hits: u64,
    misses: u64,
}

#[derive(Clone)]
struct MemInode {
    /// The on-disk record, up to date except for the checksum. Its size leaves
    /// out appended data that has no blocks yet, so that a crash does not turn
    /// it into zeros.
    raw: Vec<u8>,
    /// The size everyone sees, where it differs from that in `raw`.
    size: Option<u64>,
    extents: Option<Vec<Extent>>,
    tree_blocks: Vec<u64>,
    /// Ranges with reserved space but no blocks yet: start and length.
    delayed: BTreeMap<u32, u32>,
}

impl MemInode {
    fn new(raw: Vec<u8>, extents: Option<Vec<Extent>>) -> Self {
        Self {
            raw,
            size: None,
            extents,
            tree_blocks: Vec::new(),
            delayed: BTreeMap::new(),
        }
    }

    fn delayed_blocks(&self) -> u64 {
        self.delayed.values().map(|&length| u64::from(length)).sum()
    }

    /// The delayed range that contains `logical`, or else the start of the next
    /// one: `Ok(end)` or `Err(start)`.
    fn delayed_at(&self, logical: u32) -> Result<u32, u32> {
        if let Some((&start, &length)) = self.delayed.range(..=logical).next_back()
            && start + length > logical
        {
            return Ok(start + length);
        }
        Err(self
            .delayed
            .range(logical..)
            .next()
            .map_or(u32::MAX, |(&start, _)| start))
    }

    /// Add a range that does not overlap others, joining its neighbours.
    fn delay(&mut self, mut start: u32, mut length: u32) {
        if let Some((&before, &size)) = self.delayed.range(..start).next_back()
            && before + size == start
        {
            start = before;
            length += size;
        }
        if let Some(size) = self.delayed.remove(&(start + length)) {
            length += size;
        }
        self.delayed.insert(start, length);
    }

    /// Remove what is delayed in `from..to`; returns the number of blocks.
    fn undelay(&mut self, from: u32, to: u32) -> u64 {
        let mut removed = 0;
        while let Some((&start, &length)) = self.delayed.range(..to).next_back() {
            let end = start + length;
            if end <= from {
                break;
            }
            self.delayed.remove(&start);
            if start < from {
                self.delayed.insert(start, from - start);
            }
            if end > to {
                self.delayed.insert(to, end - to);
            }
            removed += u64::from(end.min(to) - start.max(from));
            if start <= from {
                break;
            }
        }
        removed
    }
}

/// Data writes under way, which run without the state lock.
struct DataWrites {
    /// Those to blocks that the running transaction allocated.
    ordered: AtomicU32,
    idle: WaitQueueHead,
    /// Data writes completed so far.
    completed: AtomicU64,
}

/// A data write that the next commit has to wait for.
struct OrderedWrite(Arc<DataWrites>);

impl DataWrites {
    fn begin(self: &Arc<Self>) -> OrderedWrite {
        self.ordered.fetch_add(1, Ordering::AcqRel);
        OrderedWrite(self.clone())
    }

    /// New ones cannot begin while the caller holds the state lock.
    fn wait(&self) {
        self.idle
            .wait_until(|| self.ordered.load(Ordering::Acquire) == 0);
    }
}

impl Drop for OrderedWrite {
    fn drop(&mut self) {
        if self.0.ordered.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.wake_all();
        }
    }
}

struct State {
    quotas: [Option<quota::Attachment>; 3],
    undo: Option<alloc::boxed::Box<quota::Undo>>,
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
    // The kernel heap needs physically contiguous pages for large allocations.
    // Grow by tree nodes instead of reallocating every cached inode at once.
    inodes: BTreeMap<u32, MemInode>,
    /// Inodes whose record has to be stored before the commit.
    dirty_inodes: BTreeSet<u32>,
    /// Unlinked inodes on the orphan list that wait for their last user.
    orphans: BTreeSet<u32>,
    /// Blocks promised to delayed ranges.
    reserved: u64,
    writes: Arc<DataWrites>,
    /// `DataWrites::completed` when the device was last flushed.
    flushed: u64,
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
    device: Arc<dyn BlockDevice>,
    writes: Arc<DataWrites>,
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

/// Contents of a regular file, for the page cache.
struct FilePages {
    fs: Weak<Ext4Fs>,
    ino: u32,
}

impl PageBacking for FilePages {
    fn read_pages(&self, index: u64, frames: &[u64]) -> Result<(), VfsError> {
        let fs = self.fs.upgrade().ok_or(VfsError::IoError)?;
        fs.read_pages(self.ino, index, frames)
    }

    fn write_pages(&self, index: u64, frames: &[u64]) -> Result<(), VfsError> {
        // Unmounting wrote everything; what is dirty now is being discarded.
        let Some(fs) = self.fs.upgrade() else {
            return Ok(());
        };
        fs.write_pages(self.ino, index, frames)
    }
}

/// `Ext4Inode::size` before anyone asked.
const SIZE_UNKNOWN: u64 = u64::MAX;

pub struct Ext4Inode {
    fs: Arc<Ext4Fs>,
    ino: u32,
    kind: InodeKind,
    /// Pages of a regular file, once used.
    mapping: SpinLock<Option<Arc<Mapping>>>,
    /// Size of a regular file, so that reading need not lock the state. Changes
    /// with the state locked.
    size: AtomicU64,
    /// Serializes writes and truncation, like Linux's `i_rwsem`.
    io: Mutex<()>,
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
    fn new(limit: usize) -> Self {
        Self {
            index: HashMap::new(),
            slots: Vec::new(),
            vacant: Vec::new(),
            hand: 0,
            limit,
            retry_at: 0,
            hits: 0,
            misses: 0,
        }
    }

    fn len(&self) -> usize {
        self.index.len()
    }

    fn contains(&self, block: u64) -> bool {
        self.index.contains(&block)
    }

    fn get(&self, block: u64) -> Option<&CacheEntry> {
        self.slots[*self.index.get(&block)? as usize].as_ref()
    }

    fn get_mut(&mut self, block: u64) -> Option<&mut CacheEntry> {
        self.slots[*self.index.get(&block)? as usize].as_mut()
    }

    /// Entry of a block that the caller just loaded or pinned.
    fn entry(&mut self, block: u64) -> &mut CacheEntry {
        self.get_mut(block).expect("cached block")
    }

    fn data(&self, block: u64) -> &[u8] {
        &self.get(block).expect("cached block").data
    }

    /// Whether the block is cached, counting as a use of it.
    fn hit(&mut self, block: u64) -> bool {
        let Some(entry) = self.get_mut(block) else {
            self.misses += 1;
            return false;
        };
        entry.referenced = true;
        self.hits += 1;
        true
    }

    fn insert_clean(&mut self, block: u64, data: alloc::boxed::Box<[u8]>) {
        let entry = CacheEntry {
            block,
            data,
            referenced: false,
            running: false,
            checkpoint: false,
            data_dirty: false,
        };
        if let Some(&slot) = self.index.get(&block) {
            self.slots[slot as usize] = Some(entry);
            return;
        }
        let slot = self.vacant.pop().unwrap_or_else(|| {
            self.slots.push(None);
            self.slots.len() as u32 - 1
        });
        self.slots[slot as usize] = Some(entry);
        self.index.insert(block, slot);
    }

    fn remove(&mut self, block: u64) {
        if let Some(slot) = self.index.remove(&block) {
            self.slots[slot as usize] = None;
            self.vacant.push(slot);
        }
    }

    /// Next block to drop. Those that the journal still needs do not qualify,
    /// so there may be none.
    fn victim(&mut self) -> Option<u64> {
        // The first round clears the reference marks.
        for _ in 0..2 * self.slots.len() {
            self.hand = (self.hand + 1) % self.slots.len();
            let Some(entry) = &mut self.slots[self.hand] else {
                continue;
            };
            if !entry.running && !entry.checkpoint && !core::mem::take(&mut entry.referenced) {
                return Some(entry.block);
            }
        }
        None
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

    /// Drop blocks until the cache is back under its limit, writing dirty file
    /// data out where necessary. Metadata pinned by the journal stays.
    fn evict(&mut self) -> Result<(), VfsError> {
        if self.undo.is_some() {
            return Ok(());
        }
        while self.cache.len() > self.cache.limit.max(self.cache.retry_at) {
            let Some(block) = self.cache.victim() else {
                self.cache.retry_at = self.cache.len() + 64;
                return Ok(());
            };
            self.cache.retry_at = 0;
            let entry = self.cache.entry(block);
            if entry.data_dirty {
                let data = core::mem::take(&mut entry.data);
                let result = self.device_write(block, 1, &data);
                self.cache.entry(block).data = data;
                result?;
                self.ordered.remove(&block);
            }
            self.cache.remove(block);
        }
        Ok(())
    }

    fn load(&mut self, block: u64) -> Result<(), VfsError> {
        self.load_run(block, 1)
    }

    /// Load a run of blocks in one device request where possible.
    fn load_run(&mut self, block: u64, count: u64) -> Result<(), VfsError> {
        self.check_block(block)?;
        if self.cache.hit(block) {
            return Ok(());
        }
        self.evict()?;
        let mut run = 1;
        while run < count
            && block + run < self.geometry.blocks_count
            && !self.cache.contains(block + run)
        {
            run += 1;
        }
        let size = self.geometry.block_size;
        let mut buffer = vec![0u8; size * run as usize];
        self.device_read(block, run as usize, &mut buffer)?;
        if run == 1 {
            self.cache.insert_clean(block, buffer.into_boxed_slice());
            return Ok(());
        }
        for (block, data) in (block..).zip(buffer.chunks_exact(size)) {
            self.cache.insert_clean(block, data.into());
        }
        Ok(())
    }

    fn read_block(&mut self, block: u64) -> Result<&[u8], VfsError> {
        self.load(block)?;
        Ok(self.cache.data(block))
    }

    /// Writable view of a metadata block that joins the running transaction.
    fn modify(&mut self, block: u64) -> Result<&mut [u8], VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        self.load(block)?;
        self.remember_block(block);
        self.pin(block);
        Ok(&mut self.cache.entry(block).data)
    }

    /// Like `modify` for a newly allocated block whose old contents are garbage.
    fn modify_fresh(&mut self, block: u64) -> Result<&mut [u8], VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        self.check_block(block)?;
        self.remember_block(block);
        self.cache.remove(block);
        let data = vec![0u8; self.geometry.block_size].into_boxed_slice();
        self.cache.insert_clean(block, data);
        self.pin(block);
        Ok(&mut self.cache.entry(block).data)
    }

    fn pin(&mut self, block: u64) {
        self.cache.entry(block).running = true;
        // Journaling a block supersedes any previous revocation of it.
        self.revokes.remove(&block);
        self.start_transaction();
        self.tx_blocks.insert(block);
    }

    /// Note when the running transaction got its first change.
    fn start_transaction(&mut self) {
        if self.tx_blocks.is_empty() && self.dirty_inodes.is_empty() {
            self.tx_started_micros = crate::time::uptime_micros();
        }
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
    ///
    /// Prefers a run of the full length: first in the goal's group, from the
    /// goal on, then in the following ones. After a few groups the longest run
    /// seen has to do, as with Linux's `mb_max_to_scan`.
    fn alloc_blocks(&mut self, goal: u64, want: u32) -> Result<(u64, u32), VfsError> {
        const MAX_GROUPS: u32 = 16;
        if self.free_blocks == 0 {
            return Err(VfsError::NoSpace);
        }
        let geometry = self.geometry.clone();
        let goal = goal
            .max(geometry.first_data_block)
            .min(geometry.blocks_count - 1);
        let start_group =
            ((goal - geometry.first_data_block) / u64::from(geometry.blocks_per_group)) as u32;
        // Group, first bit and length.
        let mut best: Option<(u32, usize, u32)> = None;
        for attempt in 0..geometry.group_count {
            if best.is_some_and(|(_, _, run)| run == want || attempt >= MAX_GROUPS) {
                break;
            }
            let group = (start_group + attempt) % geometry.group_count;
            let record = self.desc(group)?;
            if self.free_blocks_of(&record) <= best.map_or(0, |(_, _, run)| run) {
                continue;
            }
            let (_, mut bitmap) = self.block_bitmap(group)?;
            let first = geometry.group_first_block(group);
            let count = geometry.group_block_count(group) as usize;
            for &block in self.pending_free.range(first..first + count as u64) {
                let bit = (block - first) as usize;
                bitmap[bit / 8] |= 1 << (bit % 8);
            }
            let begin = if attempt == 0 {
                (goal - first) as usize
            } else {
                0
            };
            if let Some((bit, run)) = free_run(&bitmap, count, begin, want)
                && best.is_none_or(|(_, _, longest)| run > longest)
            {
                best = Some((group, bit, run));
            }
        }
        let (group, bit, run) = best.ok_or(VfsError::NoSpace)?;
        let (location, _) = self.block_bitmap(group)?;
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
        let block = geometry.group_first_block(group) + bit as u64;
        for block in block..block + u64::from(run) {
            self.remember_block(block);
            self.cache.remove(block);
            self.ordered.remove(&block);
        }
        Ok((block, run))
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
                self.remember_block(target);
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

    fn inode_buffer(&self) -> Result<Vec<u8>, VfsError> {
        let mut raw = Vec::new();
        raw.try_reserve_exact(self.geometry.inode_size)
            .map_err(|_| VfsError::NoMemory)?;
        Ok(raw)
    }

    fn inode_mut(&mut self, ino: u32) -> Result<&mut MemInode, VfsError> {
        if !self.inodes.contains_key(&ino) {
            let (block, offset) = self.inode_location(ino)?;
            self.load_inode_table(ino, block)?;
            let size = self.geometry.inode_size;
            let mut raw = self.inode_buffer()?;
            raw.extend_from_slice(&self.read_block(block)?[offset..offset + size]);
            self.inodes.insert(ino, MemInode::new(raw, None));
        }
        self.remember_inode(ino);
        Ok(self.inodes.get_mut(&ino).expect("just inserted"))
    }

    /// Bring in the neighbourhood of an inode table block along with it, like
    /// Linux with `inode_readahead_blks`: inodes of one directory lie together.
    fn load_inode_table(&mut self, ino: u32, block: u64) -> Result<(), VfsError> {
        if self.cache.contains(block) {
            return Ok(());
        }
        let geometry = &self.geometry;
        let index = (ino - 1) % geometry.inodes_per_group;
        let per_block = (geometry.block_size / geometry.inode_size) as u32;
        let position = u64::from(index / per_block);
        let blocks = u64::from(geometry.inodes_per_group.div_ceil(per_block));
        let start = position - position % READAHEAD_BLOCKS;
        let end = (start + READAHEAD_BLOCKS).min(blocks);
        let table = block - position;
        let start = if self.cache.contains(table + start) {
            position
        } else {
            start
        };
        self.load_run(table + start, end - start)
    }

    fn inode_raw(&mut self, ino: u32) -> Result<&[u8], VfsError> {
        Ok(&self.inode_mut(ino)?.raw)
    }

    /// The inode's record in `inodes` changed: it joins the running transaction.
    /// However often that happens, it is stored once, at the commit.
    fn inode_changed(&mut self, ino: u32) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        self.start_transaction();
        self.dirty_inodes.insert(ino);
        Ok(())
    }

    /// Put an inode's record into its inode table block.
    fn inode_store(&mut self, ino: u32) -> Result<(), VfsError> {
        self.remember_inode(ino);
        self.dirty_inodes.remove(&ino);
        let geometry = self.geometry.clone();
        let (block, offset) = self.inode_location(ino)?;
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        inode_checksum_set(&geometry, ino, &mut memory.raw);
        let record = memory.raw.clone();
        let table = self.modify(block)?;
        table[offset..offset + record.len()].copy_from_slice(&record);
        Ok(())
    }

    /// The size of a file as everyone sees it.
    fn file_size(&mut self, ino: u32) -> Result<u64, VfsError> {
        let memory = self.inode_mut(ino)?;
        Ok(memory.size.unwrap_or_else(|| Self::inode_size(&memory.raw)))
    }

    fn inode_size(raw: &[u8]) -> u64 {
        (u64::from(le32(raw, 0x6C)) << 32) | u64::from(le32(raw, 4))
    }

    fn set_inode_size(raw: &mut [u8], size: u64) {
        put32(raw, 4, size as u32);
        put32(raw, 0x6C, (size >> 32) as u32);
    }

    /// `i_blocks` in filesystem-independent 512-byte units.
    fn inode_sectors(raw: &[u8], block_size: usize) -> u64 {
        let value = (u64::from(le16(raw, 0x74)) << 32) | u64::from(le32(raw, 0x1C));
        if le32(raw, 0x20) & FL_HUGE_FILE != 0 {
            value * (block_size as u64 / 512)
        } else {
            value
        }
    }

    fn adjust_blocks(&mut self, ino: u32, delta_blocks: i64) -> Result<(), VfsError> {
        let block_size = self.geometry.block_size;
        let per = (block_size / 512) as i64;
        let raw = &mut self.inode_mut(ino)?.raw;
        let current = Self::inode_sectors(raw, block_size) as i64;
        let next = (current + delta_blocks * per).max(0) as u64;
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
        let block_size = self.geometry.block_size;
        let memory = self.inode_mut(ino)?;
        let raw = &memory.raw;
        let mode = le16(raw, 0);
        let kind = kind_from_mode(mode)?;
        let mut rdev = 0;
        if matches!(kind, InodeKind::CharDevice | InodeKind::BlockDevice) {
            let old = le32(raw, INODE_BLOCK_OFFSET);
            let new = le32(raw, INODE_BLOCK_OFFSET + 4);
            let encoded = if old != 0 { old } else { new };
            let major = u64::from((encoded >> 8) & 0xFFF);
            let minor = u64::from((encoded & 0xFF) | ((encoded >> 12) & 0xFFF00));
            rdev = crate::vfs::abi::makedev(major, minor);
        }
        let uid = u32::from(le16(raw, 0x02)) | (u32::from(le16(raw, 0x78)) << 16);
        let gid = u32::from(le16(raw, 0x18)) | (u32::from(le16(raw, 0x7A)) << 16);
        let (mtime, mtime_nsec) = Self::decode_time(raw, 0x10, 0x88);
        let (atime, atime_nsec) = Self::decode_time(raw, 0x08, 0x8C);
        let (ctime, ctime_nsec) = Self::decode_time(raw, 0x0C, 0x84);
        Ok(Stat {
            dev,
            ino: u64::from(ino),
            kind,
            mode: u32::from(mode & 0o7777),
            nlink: u32::from(le16(raw, 0x1A)),
            uid,
            gid,
            rdev,
            size: memory.size.unwrap_or_else(|| Self::inode_size(raw)),
            blksize: block_size as u64,
            blocks: Self::inode_sectors(raw, block_size)
                + memory.delayed_blocks() * (block_size as u64 / 512),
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

    /// The extents that `load_extents` left in memory.
    fn extents(&self, ino: u32) -> Result<&[Extent], VfsError> {
        self.inodes
            .get(&ino)
            .and_then(|memory| memory.extents.as_deref())
            .ok_or(VfsError::IoError)
    }

    /// Map a logical block: `(physical start, blocks left in the extent)`.
    /// Holes and unwritten extents return `None` with the hole's known length.
    fn map_block(&mut self, ino: u32, logical: u32) -> Result<(Option<u64>, u32), VfsError> {
        self.load_extents(ino)?;
        let extents = self.extents(ino)?;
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
    /// The tree is rebuilt whole and reuses its existing blocks in order, which
    /// keeps the code path for splits, merges and collapses single. Only nodes
    /// that differ from before are written.
    fn store_extents(&mut self, ino: u32) -> Result<(), VfsError> {
        let geometry = self.geometry.clone();
        let size = geometry.block_size;
        let tail = if geometry.metadata_csum() { 4 } else { 0 };
        let leaf_capacity = (size - 12 - tail) / 12;
        let index_capacity = leaf_capacity;
        let memory = self.inodes.get(&ino).ok_or(VfsError::IoError)?;
        let extents = memory.extents.clone().ok_or(VfsError::IoError)?;
        let generation = le32(&memory.raw, 0x64);
        let mut old_blocks: VecDeque<u64> = memory.tree_blocks.iter().copied().collect();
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
                self.store_node(block, &node)?;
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
                    self.store_node(block, &node)?;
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

    fn store_node(&mut self, block: u64, node: &[u8]) -> Result<(), VfsError> {
        if self
            .cache
            .get(block)
            .is_none_or(|entry| *entry.data != *node)
        {
            self.modify_fresh(block)?.copy_from_slice(node);
        }
        Ok(())
    }

    fn tree_block(
        &mut self,
        ino: u32,
        old: &mut VecDeque<u64>,
        new: &mut Vec<u64>,
    ) -> Result<u64, VfsError> {
        let block = if let Some(block) = old.pop_front() {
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
            if list[position].join(&next) {
                list.remove(position + 1);
            } else if position >= index {
                break;
            } else {
                position += 1;
            }
        }
        Ok(())
    }

    /// Mark the blocks `from..to`, as far as they are allocated, as holding data.
    fn mark_written(&mut self, ino: u32, from: u32, to: u32) -> Result<(), VfsError> {
        let memory = self.inodes.get_mut(&ino).ok_or(VfsError::IoError)?;
        let list = memory.extents.as_mut().ok_or(VfsError::IoError)?;
        // The neighbours may join.
        let low = list
            .partition_point(|extent| extent.logical + extent.length <= from)
            .saturating_sub(1);
        let high = (list.partition_point(|extent| extent.logical < to) + 1).min(list.len());
        let mut fresh: Vec<Extent> = Vec::with_capacity(high - low + 2);
        for extent in &list[low..high] {
            let parts = if extent.unwritten {
                let written = extent.part(from, to).map(|part| Extent {
                    unwritten: false,
                    ..part
                });
                [extent.part(0, from), written, extent.part(to, u32::MAX)]
            } else {
                [Some(*extent), None, None]
            };
            for part in parts.into_iter().flatten() {
                if !fresh.last_mut().is_some_and(|last| last.join(&part)) {
                    fresh.push(part);
                }
            }
        }
        list.splice(low..high, fresh);
        Ok(())
    }

    /// Take back the space reserved for blocks in `from..to`.
    fn undelay(&mut self, ino: u32, from: u32, to: u32) {
        self.remember_inode(ino);
        if let Some(memory) = self.inodes.get_mut(&ino) {
            self.reserved -= memory.undelay(from, to);
        }
    }

    /// Release every block at or past logical block `from`, reserved or mapped.
    fn extent_truncate(&mut self, ino: u32, from: u32) -> Result<(), VfsError> {
        self.load_extents(ino)?;
        self.undelay(ino, from, u32::MAX);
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

    // --------------------------------------------------------- regular file data

    /// Blocks that delayed allocation may still promise.
    fn available_blocks(&self) -> u64 {
        let kept_back = (self.geometry.blocks_count / 50).min(MAX_RESERVED_BLOCKS);
        self.free_blocks.saturating_sub(self.reserved + kept_back)
    }

    /// Get ready for writing `length` bytes at `offset` to the page cache:
    /// reserve space where the file has none. Returns how many bytes may be
    /// written, which is less when the disk gets full.
    fn prepare_write(&mut self, ino: u32, offset: u64, length: usize) -> Result<usize, VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        self.load_extents(ino)?;
        if le32(self.inode_raw(ino)?, 0x20) & FL_EXTENTS == 0 {
            return Err(VfsError::NotSupported);
        }
        let block_size = self.geometry.block_size as u64;
        let max_size = u64::from(u32::MAX) * block_size;
        if offset >= max_size {
            return Err(VfsError::HookErrno(crate::vfs::abi::EFBIG as u16));
        }
        let length = length.min((max_size - offset) as usize);
        let end = offset + length as u64;
        // Pages are written out whole, but only up to the end of the file.
        const PAGE: u64 = PAGE_SIZE as u64;
        let limit = end
            .next_multiple_of(PAGE)
            .min(end.max(self.file_size(ino)?))
            .div_ceil(block_size) as u32;
        let mut logical = (offset / PAGE * PAGE / block_size) as u32;
        let mut committed = false;
        while logical < limit {
            let (physical, left) = self.map_block(ino, logical)?;
            let mut count = left.min(limit - logical);
            if physical.is_some() || self.extent_at(ino, logical).is_some() {
                logical += count;
                continue;
            }
            match self.inode_mut(ino)?.delayed_at(logical) {
                Ok(end) => {
                    logical = end.min(limit);
                    continue;
                }
                Err(start) => count = count.min(start - logical),
            }
            let available = self.available_blocks();
            if u64::from(count) > available {
                if self.undo.is_none() && !committed && !self.pending_free.is_empty() {
                    // Freed blocks become usable with the commit.
                    committed = true;
                    self.commit()?;
                    continue;
                }
                count = available as u32;
                if count == 0 {
                    break;
                }
            }
            self.inode_mut(ino)?.delay(logical, count);
            self.reserved += u64::from(count);
            logical += count;
        }
        let granted = (u64::from(logical) * block_size)
            .saturating_sub(offset)
            .min(length as u64) as usize;
        if granted == 0 {
            return Err(VfsError::NoSpace);
        }
        let now = now_seconds();
        Self::set_times(&mut self.inode_mut(ino)?.raw, false, true, true, now);
        self.inode_changed(ino)?;
        Ok(granted)
    }

    /// Give the blocks `first..end` of a file places on the disk, for data that
    /// is about to be written there. Returns whether some of them had none, or
    /// none with data: a commit must then wait for the data.
    fn allocate_range(&mut self, ino: u32, first: u32, end: u32) -> Result<bool, VfsError> {
        self.load_extents(ino)?;
        let mut changed = false;
        let mut result = Ok(());
        let mut logical = first;
        while logical < end {
            let (physical, left) = self.map_block(ino, logical)?;
            let count = left.min(end - logical);
            if physical.is_some() {
                logical += count;
                continue;
            }
            changed = true;
            if self.extent_at(ino, logical).is_some() {
                logical += count;
                continue;
            }
            let goal = self.write_goal(ino, logical);
            let (block, got) = match self.alloc_blocks(goal, count.min(MAX_UNWRITTEN)) {
                Ok(run) => run,
                Err(error) => {
                    result = Err(error);
                    break;
                }
            };
            // Should the allocation fail half-way, this reads as zeros.
            let extent = Extent {
                logical,
                physical: block,
                length: got,
                unwritten: true,
            };
            self.extent_insert(ino, extent)?;
            self.adjust_blocks(ino, i64::from(got))?;
            self.undelay(ino, logical, logical + got);
            logical += got;
        }
        if changed {
            if result.is_ok() {
                self.mark_written(ino, first, end)?;
            }
            self.store_extents(ino)?;
            self.inode_changed(ino)?;
        }
        result.map(|()| changed)
    }

    /// Where the blocks `first..end` are on the device.
    fn map_range(&mut self, ino: u32, first: u32, end: u32) -> Result<Vec<Run>, VfsError> {
        let block_size = self.geometry.block_size;
        let sectors = self.sectors_per_block() as u64;
        let mut runs: Vec<Run> = Vec::new();
        let mut logical = first;
        while logical < end {
            let (physical, left) = self.map_block(ino, logical)?;
            if let Some(block) = physical {
                self.check_block(block)?;
            }
            let count = left.min(end - logical);
            let lba = physical.map(|block| block * sectors);
            let bytes = count as usize * block_size;
            match (runs.last_mut(), lba) {
                (Some((Some(start), length)), Some(lba))
                    if *start + (*length / SECTOR_SIZE) as u64 == lba =>
                {
                    *length += bytes;
                }
                (Some((None, length)), None) => *length += bytes,
                _ => runs.push((lba, bytes)),
            }
            logical += count;
        }
        Ok(runs)
    }

    /// Data up to `end` has blocks now: the size on disk may cover it.
    fn raise_disk_size(&mut self, ino: u32, end: u64) -> Result<(), VfsError> {
        let memory = self.inode_mut(ino)?;
        let on_disk = Self::inode_size(&memory.raw);
        let size = memory.size.unwrap_or(on_disk);
        let end = end.min(size);
        if end > on_disk {
            Self::set_inode_size(&mut memory.raw, end);
            if end == size {
                memory.size = None;
            }
            self.inode_changed(ino)?;
        }
        Ok(())
    }

    // ------------------------------------------------- data in the block cache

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
                let data = self.cache.data(physical);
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
                self.mark_written(ino, logical, logical + 1)?;
                allocated_any = true;
                let (block, _) = self.map_block(ino, logical)?;
                let block = block.ok_or(VfsError::IoError)?;
                self.evict()?;
                self.remember_block(block);
                self.cache
                    .insert_clean(block, vec![0u8; block_size].into_boxed_slice());
                self.cache.entry(block).data_dirty = true;
                self.ordered.insert(block);
                continue;
            }
            let want_run = left.min(remaining).min(MAX_WRITTEN).max(1);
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
                self.cache.entry(block + index).data_dirty = true;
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
            if chunk == block_size && !self.cache.contains(physical) {
                self.evict()?;
                self.remember_block(physical);
                self.cache
                    .insert_clean(physical, vec![0u8; block_size].into_boxed_slice());
            } else {
                self.load(physical)?;
            }
            self.remember_block(physical);
            let entry = self.cache.entry(physical);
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
        self.inode_changed(ino)?;
        Ok(done)
    }

    fn extent_at(&self, ino: u32, logical: u32) -> Option<Extent> {
        let extents = self.inodes.get(&ino)?.extents.as_ref()?;
        let index = extents.partition_point(|extent| extent.logical <= logical);
        (index > 0)
            .then(|| extents[index - 1])
            .filter(|extent| logical - extent.logical < extent.length)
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

    /// Set the size of a file, and free what lies past it if `shrink`. The page
    /// cache must have let go of that before.
    fn truncate_file(&mut self, ino: u32, size: u64, shrink: bool) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Err(VfsError::ReadOnlyFs);
        }
        if shrink {
            let from = size.div_ceil(self.geometry.block_size as u64);
            self.extent_truncate(ino, u32::try_from(from).unwrap_or(u32::MAX))?;
        }
        let now = now_seconds();
        let memory = self.inode_mut(ino)?;
        memory.size = None;
        Self::set_inode_size(&mut memory.raw, size);
        Self::set_times(&mut memory.raw, false, true, true, now);
        self.inode_changed(ino)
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
            return self.inode_changed(dir);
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
        self.inode_changed(dir)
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
        self.inode_changed(ino)
    }

    /// Allocate and initialize a new inode record, still without links.
    fn new_inode(
        &mut self,
        parent: u32,
        kind: InodeKind,
        permissions: u32,
    ) -> Result<u32, VfsError> {
        let directory = kind == InodeKind::Directory;
        let size = self.geometry.inode_size;
        let now = now_seconds();
        let (uid, gid) = crate::syscall::identity::fs_ids();
        let mut raw = self.inode_buffer()?;
        raw.resize(size, 0);
        let mode = mode_type(kind) | (permissions & 0o7777) as u16;
        put16(&mut raw, 0x00, mode);
        put16(&mut raw, 0x02, uid as u16);
        put16(&mut raw, 0x78, (uid >> 16) as u16);
        put16(&mut raw, 0x18, gid as u16);
        put16(&mut raw, 0x7A, (gid >> 16) as u16);
        if size > 128 {
            put16(&mut raw, 0x80, 32);
        }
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
        self.inherit_project(parent, &mut raw, directory)?;
        let ino = self.alloc_inode(parent, directory)?;
        put32(&mut raw, 0x64, (crate::time::uptime_micros() as u32) ^ ino);
        self.remember_new(ino);
        self.inodes
            .insert(ino, MemInode::new(raw, Some(Vec::new())));
        Ok(ino)
    }

    /// Add `ino` to the on-disk orphan list; a crash then cannot leak it.
    fn orphan_add(&mut self, ino: u32) -> Result<(), VfsError> {
        let (block, offset) = self.super_location();
        let head = le32(self.read_block(block)?, offset + 0xE8);
        put32(&mut self.inode_mut(ino)?.raw, 0x14, head);
        self.inode_changed(ino)?;
        let raw = self.modify(block)?;
        put32(raw, offset + 0xE8, ino);
        self.super_dirty = true;
        self.orphans.insert(ino);
        Ok(())
    }

    fn orphan_remove(&mut self, ino: u32) -> Result<(), VfsError> {
        self.orphans.remove(&ino);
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
                return self.inode_changed(cursor);
            }
            cursor = following;
            guard += 1;
        }
        Err(VfsError::IoError)
    }

    /// Free an unlinked inode: data, extent tree, record and bitmap bit. The page
    /// cache must have let go of its data before.
    fn destroy_inode(&mut self, ino: u32) -> Result<(), VfsError> {
        self.orphan_remove(ino)?;
        self.free_unlinked_inode(ino)
    }

    /// Release an inode after it is off the orphan list, or whose creation
    /// failed before any directory entry or orphan link was published.
    fn free_unlinked_inode(&mut self, ino: u32) -> Result<(), VfsError> {
        let raw = self.inode_raw(ino)?.to_vec();
        let mode = le16(&raw, 0);
        let directory = mode & S_IFMT == S_IFDIR;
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
        self.inode_changed(ino)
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
                self.protect(cursor)?;
                self.savepoint();
                self.destroy_inode(cursor)?;
                self.operation_end()?;
            } else {
                self.orphan_remove(cursor)?;
                put32(&mut self.inode_mut(cursor)?.raw, 0x14, 0);
                self.inode_changed(cursor)?;
            }
            cursor = next;
            count += 1;
        }
        Ok(count)
    }

    // -------------------------------------------------------------- transactions

    /// Compute every deferred checksum so the running transaction is final.
    fn finalize_metadata(&mut self) -> Result<(), VfsError> {
        while let Some(&ino) = self.dirty_inodes.first() {
            self.inode_store(ino)?;
        }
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

    /// Write cached blocks to where they belong, neighbours in one request.
    fn write_home(&self, blocks: &[u64]) -> Result<(), VfsError> {
        const MAX_RUN: usize = 256;
        for run in blocks.chunk_by(|block, next| block + 1 == *next) {
            for run in run.chunks(MAX_RUN) {
                let mut buffer = Vec::with_capacity(run.len() * self.geometry.block_size);
                for &block in run {
                    let entry = self.cache.get(block).ok_or(VfsError::IoError)?;
                    buffer.extend_from_slice(&entry.data);
                }
                self.device_write(run[0], run.len(), &buffer)?;
            }
        }
        Ok(())
    }

    /// Write out the ordered data in `blocks`. If that fails, all of it remains
    /// to be written.
    fn write_data_blocks(&mut self, blocks: &[u64]) -> Result<(), VfsError> {
        self.write_home(blocks)?;
        for &block in blocks {
            self.remember_block(block);
            self.cache.entry(block).data_dirty = false;
            self.ordered.remove(&block);
        }
        Ok(())
    }

    /// Commit the running transaction to the log in `data=ordered` order.
    fn commit(&mut self) -> Result<(), VfsError> {
        if self.read_only || self.aborted {
            return Ok(());
        }
        if let Err(error) = self.finalize_metadata() {
            kwarn!(
                "ext4: cannot complete a transaction ({:?}); remounting read-only",
                error
            );
            self.aborted = true;
            return Err(error);
        }
        self.write_ordered()?;
        self.writes.wait();
        if self.tx_blocks.is_empty() && self.revokes.is_empty() {
            self.pending_free.clear();
            return Ok(());
        }
        // Flushing the device for the commit covers data written before.
        let written = self.writes.completed.load(Ordering::Acquire);
        let result = self.commit_log();
        if let Err(error) = result {
            kwarn!(
                "ext4: journal commit failed ({:?}); remounting read-only",
                error
            );
            self.aborted = true;
            return Err(error);
        }
        self.flushed = written;
        self.commits += 1;
        // Blocks that were pinned can be dropped from the cache again.
        self.cache.retry_at = 0;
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
                pairs.push((block, self.cache.data(block)));
            }
            self.journal
                .as_mut()
                .unwrap()
                .commit(&pairs, &revokes, now_seconds())?;
        } else {
            // No journal on this volume: write metadata straight through.
            self.write_home(&blocks)?;
            self.device.flush().map_err(|_| VfsError::IoError)?;
        }
        // A later checkpoint failure cannot undo a durable transaction.
        self.undo = None;
        for &block in &blocks {
            if let Some(entry) = self.cache.get_mut(block) {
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
        // A block with uncommitted changes has to wait: its last committed
        // contents remain in the log until after the next commit.
        let (kept, ready): (Vec<u64>, Vec<u64>) = blocks
            .into_iter()
            .filter(|&block| self.cache.contains(block))
            .partition(|&block| self.cache.get(block).is_some_and(|entry| entry.running));
        self.checkpoint_blocks.extend(kept);
        if let Err(error) = self.write_home(&ready) {
            self.checkpoint_blocks.extend(ready);
            return Err(error);
        }
        for block in ready {
            self.cache.entry(block).checkpoint = false;
        }
        if !self.checkpoint_blocks.is_empty() {
            // The log can only be emptied after the next commit.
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
        let entry = self.cache.entry(block);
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
        self.charge()?;
        if self.read_only || self.aborted {
            self.undo = None;
            return Ok(());
        }
        let limit = self
            .journal
            .as_ref()
            .map(|journal| (journal.capacity() / 4) as usize)
            .unwrap_or(1024);
        if self.tx_blocks.len() + self.dirty_inodes.len() + self.ordered.len() / 8 >= limit
            || self.ordered.len() >= self.cache.limit / 2
        {
            self.commit()?;
        }
        self.undo = None;
        Ok(())
    }

    /// Only safe between operations.
    fn trim_inodes(&mut self) {
        const MAX_INODES: usize = 65536;
        if self.inodes.len() >= MAX_INODES {
            // Everything else can be read again.
            let dirty = &self.dirty_inodes;
            self.inodes.retain(|ino, memory| {
                dirty.contains(ino) || memory.size.is_some() || !memory.delayed.is_empty()
            });
        }
    }
}

impl Ext4Fs {
    /// Lock the state for an operation that changes metadata.
    fn begin(&self) -> Result<MutexGuard<'_, State>, VfsError> {
        self.reap()?;
        let mut state = self.state.lock();
        state.trim_inodes();
        Ok(state)
    }

    fn change(&self, ino: u32) -> Result<quota::Change<'_>, VfsError> {
        let state = self.begin()?;
        state.protect(ino)?;
        Ok(quota::Change::new(state))
    }

    /// Delete the unlinked inodes whose last user is gone.
    fn reap(&self) -> Result<(), VfsError> {
        let mut candidates = core::mem::take(&mut *self.reap.lock());
        if candidates.is_empty() {
            return Ok(());
        }
        {
            // A new handle may have appeared after the old one queued its
            // inode. It will queue it again.
            let handles = self.handles.lock();
            candidates.retain(|ino| !handles.get(ino).is_some_and(|weak| weak.strong_count() > 0));
        }
        let mut candidates = candidates.into_iter();
        while let Some(ino) = candidates.next() {
            {
                let mut state = self.state.lock();
                // Most were not unlinked at all. Taking it off the set makes
                // sure that nobody else deletes it as well.
                if state.read_only || state.aborted || !state.orphans.remove(&ino) {
                    continue;
                }
            }
            page_cache::destroy(self.dev_id, u64::from(ino));
            let mut state = quota::Change::new(self.state.lock());
            if let Err(error) = state.destroy_inode(ino).and_then(|_| state.operation_end()) {
                state.rollback();
                if state.inodes.contains_key(&ino) {
                    state.orphans.insert(ino);
                    self.reap.lock().push(ino);
                }
                self.reap.lock().extend(candidates);
                return Err(error);
            }
        }
        Ok(())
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
            mapping: SpinLock::new(None),
            size: AtomicU64::new(SIZE_UNKNOWN),
            io: Mutex::new(()),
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
        let writes = Arc::new(DataWrites {
            ordered: AtomicU32::new(0),
            idle: WaitQueueHead::new(),
            completed: AtomicU64::new(0),
        });
        let mut state = State {
            quotas: [None, None, None],
            undo: None,
            dev_id,
            device: device.clone(),
            geometry: geometry.clone(),
            read_only,
            aborted: false,
            cache: BlockCache::new(limit),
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
            dirty_inodes: BTreeSet::new(),
            orphans: BTreeSet::new(),
            reserved: 0,
            writes: writes.clone(),
            flushed: 0,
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
        state.open_quotas()?;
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
            device,
            writes,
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
                        page_cache::flush_device(filesystem.dev_id);
                    }
                    if let Ok(mut state) = filesystem.begin() {
                        let age =
                            crate::time::uptime_micros().saturating_sub(state.tx_started_micros);
                        let idle = state.tx_blocks.is_empty()
                            && state.dirty_inodes.is_empty()
                            && state.ordered.is_empty();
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
        if let Some(mapping) = self.mapping.lock().take() {
            mapping.close();
        }
        // Liveness is decided under the state lock in task context.
        self.fs.reap.lock().push(self.ino);
    }
}

impl Ext4Inode {
    /// The cached pages of this regular file.
    fn mapping(&self) -> Arc<Mapping> {
        let mut mapping = self.mapping.lock();
        mapping
            .get_or_insert_with(|| {
                Mapping::open(self.fs.dev_id, u64::from(self.ino), || FilePages {
                    fs: Arc::downgrade(&self.fs),
                    ino: self.ino,
                })
            })
            .clone()
    }

    /// Size of this regular file.
    pub(crate) fn size(&self) -> Result<u64, VfsError> {
        match self.size.load(Ordering::Acquire) {
            SIZE_UNKNOWN => {
                let mut state = self.fs.state.lock();
                let size = state.file_size(self.ino)?;
                self.size.store(size, Ordering::Release);
                Ok(size)
            }
            size => Ok(size),
        }
    }

    /// Cached page of the file at `offset`, for mapping it. Disk I/O can sleep,
    /// so call this without the address space lock.
    pub(crate) fn cached_page(&self, offset: u64) -> Result<CachedPage, VfsError> {
        self.fs.state.lock().protect(self.ino)?;
        let size = self.size()?;
        if offset >= size {
            return Err(VfsError::Fault);
        }
        self.mapping()
            .fault(offset / PAGE_SIZE as u64, Mapping::pages_of(size))
    }

    /// Cached page of the file at `offset` for a shared mapping. Pages of a
    /// writable mapping are marked dirty as soon as they are mapped, because
    /// user writes do not come back through the kernel.
    pub(crate) fn shared_page(&self, offset: u64, writable: bool) -> Result<CachedPage, VfsError> {
        let page = self.cached_page(offset)?;
        if writable {
            self.mapping().mark_dirty(offset / PAGE_SIZE as u64, 1);
        }
        Ok(page)
    }

    fn read(&self, offset: u64, to: &IoBuffer<'_>, length: usize) -> Result<usize, VfsError> {
        self.fs.state.lock().protect(self.ino)?;
        self.size()?;
        // Known now, and it stays so.
        self.mapping()
            .read(offset, to, length, || self.size.load(Ordering::Acquire))
    }

    fn write(&self, offset: u64, from: &IoBuffer<'_>, length: usize) -> Result<usize, VfsError> {
        if self.fs.read_only {
            return Err(VfsError::ReadOnlyFs);
        }
        if length == 0 {
            return Ok(0);
        }
        let _io = self.io.lock();
        let size = self.size()?;
        let granted = {
            let mut state = self.fs.begin()?;
            state.protect(self.ino)?;
            // Reclaim pending frees before taking the operation savepoint.
            if state.quotas.iter().any(Option::is_some)
                && !state.pending_free.is_empty()
                && state.available_blocks()
                    <= (length as u64).div_ceil(state.geometry.block_size as u64) + 1
            {
                state.commit()?;
            }
            let mut state = quota::Change::new(state);
            let granted = state.prepare_write(self.ino, offset, length)?;
            state.operation_end()?;
            granted
        };
        let mapping = self.mapping();
        let result = mapping.write(offset, from, granted, size, |end| {
            let mut state = self.fs.state.lock();
            state.inode_mut(self.ino)?.size = Some(end);
            state.inode_changed(self.ino)?;
            self.size.store(end, Ordering::Release);
            Ok(())
        });
        let written = result.unwrap_or(0);
        if written < granted {
            // Return the space reserved for pages that were not reached. Pages
            // that were modified before keep theirs.
            const PAGE: u64 = PAGE_SIZE as u64;
            let blocks = PAGE / self.fs.geometry.block_size as u64;
            let first = (offset + written as u64).div_ceil(PAGE);
            let end = (offset + granted as u64).div_ceil(PAGE);
            let first = if written == 0 { offset / PAGE } else { first };
            let mut state = quota::Change::new(self.fs.state.lock());
            for page in (first..end).filter(|&page| !mapping.has_dirty(page)) {
                let block = page * blocks;
                state.undelay(self.ino, block as u32, (block + blocks) as u32);
            }
            state.operation_end()?;
        }
        result
    }

    fn set_size(&self, size: u64) -> Result<(), VfsError> {
        const PAGE: u64 = PAGE_SIZE as u64;
        let _io = self.io.lock();
        let old = self.size()?;
        if size > u64::from(u32::MAX) * self.fs.geometry.block_size as u64 {
            return Err(VfsError::HookErrno(crate::vfs::abi::EFBIG as u16));
        }
        if size >= old {
            let mut state = self.fs.change(self.ino)?;
            state.truncate_file(self.ino, size, false)?;
            state.operation_end()?;
            self.size.store(size, Ordering::Release);
            return Ok(());
        }
        let mapping = self.mapping();
        let accounted = self.fs.state.lock().quotas.iter().any(Option::is_some);
        if accounted {
            // A failed quota update must leave discarded pages reloadable.
            mapping.sync()?;
        }
        let boundary = {
            let mut state = self.fs.begin()?;
            state.protect(self.ino)?;
            if state.read_only || state.aborted {
                return Err(VfsError::ReadOnlyFs);
            }
            if le32(state.inode_raw(self.ino)?, 0x20) & FL_EXTENTS == 0 {
                return Err(VfsError::NotSupported);
            }
            // Only a page with blocks has a tail on the disk to clear.
            let blocks = PAGE / self.fs.geometry.block_size as u64;
            let first = (size / PAGE * blocks) as u32;
            let runs = state.map_range(self.ino, first, first + blocks as u32)?;
            let delayed = state.inode_mut(self.ino)?.delayed_at(first).is_ok();
            delayed || runs.iter().any(|(block, _)| block.is_some())
        };
        // Held so that the page stays in the cache until it is dirty.
        let boundary = if boundary {
            mapping.boundary(size)?
        } else {
            None
        };
        let previous = {
            // From here on nobody reads or writes past the new end. The disk
            // keeps the old size until the blocks are freed.
            let mut state = self.fs.state.lock();
            let previous = state.inode_mut(self.ino)?.size.replace(size);
            self.size.store(size, Ordering::Release);
            previous
        };
        mapping.truncate(size);
        let mut state = quota::Change::new(self.fs.state.lock());
        let result = state
            .truncate_file(self.ino, size, true)
            .and_then(|_| state.operation_end());
        if result.is_err() && accounted && state.undo.is_some() {
            state.rollback();
            state.inode_mut(self.ino)?.size = previous;
            drop(state);
            mapping.truncate(size / PAGE * PAGE);
            self.size.store(old, Ordering::Release);
            return result;
        }
        drop(state);
        if boundary.is_some() {
            mapping.mark_dirty(size / PAGE, 1);
        }
        result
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
        target: Option<&str>,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.as_directory()?;
        Self::name_ok(name)?;
        let mut state = self.fs.change(self.ino)?;
        if state.read_only {
            return Err(VfsError::ReadOnlyFs);
        }
        if state.dir_lookup(self.ino, name)?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        state.ensure_dir_linear(self.ino)?;
        let ino = state.new_inode(self.ino, kind, permissions)?;
        let result = (|| {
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
            } else {
                state.set_links(ino, 1)?;
            }
            if let Some(target) = target {
                state.init_symlink(ino, target)?;
            }
            state.inode_changed(ino)?;
            state.dir_add(self.ino, name, ino, file_type_of(kind))
        })();
        if let Err(error) = result {
            state.set_links(ino, 0)?;
            state.free_unlinked_inode(ino)?;
            return Err(error);
        }
        if kind == InodeKind::Directory {
            state.dir_links_inc(self.ino)?;
        }
        state.touch_dir(self.ino)?;
        state.operation_end()?;
        drop(state);
        let filesystem = self.fs.strong()?;
        Ok(filesystem.handle(ino, kind))
    }
}

impl State {
    fn init_symlink(&mut self, ino: u32, target: &str) -> Result<(), VfsError> {
        if target.len() > FAST_SYMLINK_MAX {
            self.write_file(ino, 0, target.as_bytes())?;
        } else {
            let memory = self.inode_mut(ino)?;
            let flags = le32(&memory.raw, 0x20) & !FL_EXTENTS;
            put32(&mut memory.raw, 0x20, flags);
            let field = &mut memory.raw[INODE_BLOCK_OFFSET..INODE_BLOCK_OFFSET + INODE_BLOCK_LEN];
            field.fill(0);
            field[..target.len()].copy_from_slice(target.as_bytes());
            Self::set_inode_size(&mut memory.raw, target.len() as u64);
        }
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
        if self.kind != InodeKind::Regular {
            return Err(VfsError::NoDevice);
        }
        self.fs.state.lock().protect(self.ino)?;
        let owner = self.fs.handle(self.ino, self.kind);
        space.map_lazy(
            address,
            length,
            prot,
            crate::user::address_space::PROT_ALL,
            Some(owner),
            offset,
            true,
        )
    }

    fn mark_mapped_dirty(&self, offset: u64) {
        if self.kind == InodeKind::Regular {
            self.mapping().mark_dirty(offset / PAGE_SIZE as u64, 1);
        }
    }

    fn metadata(&self) -> Result<Stat, VfsError> {
        let mut state = self.fs.state.lock();
        state.stat(self.ino, self.fs.st_dev)
    }

    fn device_special(&self) -> bool {
        matches!(self.kind, InodeKind::CharDevice | InodeKind::BlockDevice)
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        let mut state = self.fs.change(self.ino)?;
        let now = now_seconds();
        let memory = state.inode_mut(self.ino)?;
        let current = le16(&memory.raw, 0);
        put16(
            &mut memory.raw,
            0,
            (current & S_IFMT) | (mode & 0o7777) as u16,
        );
        State::set_times(&mut memory.raw, false, false, true, now);
        state.inode_changed(self.ino)?;
        state.operation_end()
    }

    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        let mut state = self.fs.change(self.ino)?;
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
        state.inode_changed(self.ino)?;
        state.operation_end()
    }

    fn set_times(
        &self,
        atime: Option<(i64, i64)>,
        mtime: Option<(i64, i64)>,
    ) -> Result<(), VfsError> {
        let mut state = self.fs.change(self.ino)?;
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
        state.inode_changed(self.ino)?;
        state.operation_end()
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, VfsError> {
        match self.kind {
            InodeKind::Directory => Err(VfsError::IsADirectory),
            InodeKind::Regular => {
                let length = buffer.len();
                self.read(offset, &IoBuffer::output(buffer), length)
            }
            _ => self.fs.state.lock().read_file(self.ino, offset, buffer),
        }
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize, VfsError> {
        match self.kind {
            InodeKind::Directory => Err(VfsError::IsADirectory),
            InodeKind::Regular => self.write(offset, &IoBuffer::input(buffer), buffer.len()),
            _ => {
                let mut state = self.fs.change(self.ino)?;
                let written = state.write_file(self.ino, offset, buffer)?;
                state.operation_end()?;
                Ok(written)
            }
        }
    }

    fn read_iter(
        &self,
        offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        (self.kind == InodeKind::Regular).then(|| self.read(offset, to, length))
    }

    fn write_iter(
        &self,
        offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        (self.kind == InodeKind::Regular).then(|| self.write(offset, from, length))
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        match self.kind {
            InodeKind::Directory => Err(VfsError::IsADirectory),
            InodeKind::Regular => self.set_size(size),
            _ => Err(VfsError::InvalidArgument),
        }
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
                self.create_node(name, kind, mode, None, None)
            }
            _ => Err(VfsError::NotSupported),
        }
    }

    fn mkdir(&self, name: &str, mode: u32) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, InodeKind::Directory, mode, None, None)
    }

    fn mknod_device(
        &self,
        name: &str,
        kind: InodeKind,
        mode: u32,
        rdev: u64,
    ) -> Result<Arc<dyn Inode>, VfsError> {
        self.create_node(name, kind, mode, Some(rdev), None)
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>, VfsError> {
        if target.is_empty() || target.len() >= self.fs.geometry.block_size {
            return Err(VfsError::NameTooLong);
        }
        self.create_node(name, InodeKind::Symlink, 0o777, None, Some(target))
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
        let mut state = self.fs.change(self.ino)?;
        let (ino, _) = state
            .dir_lookup(self.ino, name)?
            .ok_or(VfsError::NotFound)?;
        state.protect(ino)?;
        let mode = le16(state.inode_raw(ino)?, 0);
        if mode & S_IFMT == S_IFDIR {
            return Err(VfsError::IsADirectory);
        }
        state.dir_remove(self.ino, name)?;
        let links = state.links(ino)?.saturating_sub(1);
        state.set_links(ino, links)?;
        let now = now_seconds();
        State::set_times(&mut state.inode_mut(ino)?.raw, false, false, true, now);
        state.inode_changed(ino)?;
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
        let mut state = self.fs.change(self.ino)?;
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
        state.inode_changed(ino)?;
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
        let mut state = self.fs.change(self.ino)?;
        if state.dir_lookup(self.ino, name)?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        state.check_link(self.ino, target.ino)?;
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
        state.inode_changed(target.ino)?;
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
        let mut state = self.fs.change(self.ino)?;
        let (ino, ftype) = state
            .dir_lookup(self.ino, old_name)?
            .ok_or(VfsError::NotFound)?;
        state.check_link(destination.ino, ino)?;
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
            state.protect(existing)?;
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
            state.inode_changed(existing)?;
            if remaining == 0 {
                state.orphan_add(existing)?;
                orphaned = Some(existing);
            }
        }
        let now = now_seconds();
        State::set_times(&mut state.inode_mut(ino)?.raw, false, false, true, now);
        state.inode_changed(ino)?;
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
            self.mapping().sync_range(start, end, flags)?;
        }
        Ok(())
    }

    fn sync(&self) -> Result<(), VfsError> {
        if self.kind == InodeKind::Regular {
            self.mapping().sync()?;
        }
        let written = self.fs.writes.completed.load(Ordering::Acquire);
        let mut state = self.fs.begin()?;
        state.commit()?;
        if state.flushed < written {
            // Someone else committed the metadata before this data was written.
            self.fs.device.flush().map_err(|_| VfsError::IoError)?;
            state.flushed = written;
        }
        Ok(())
    }

    fn getxattr(&self, name: &str) -> Result<Vec<u8>, VfsError> {
        let value = self.fs.state.lock().xattr_get(self.ino, name)?;
        if !matches!(name, acl::ACCESS | acl::DEFAULT) {
            return Ok(value);
        }
        // Ext4 has a format of its own for these. Earlier versions of this
        // kernel stored the one of the system call instead.
        Acl::from_ext4(&value)
            .or_else(|_| Acl::from_xattr(&value))?
            .map(|acl| acl.to_xattr())
            .ok_or(VfsError::NoData)
    }

    fn setxattr(&self, name: &str, value: &[u8], flags: u32) -> Result<(), VfsError> {
        let converted;
        let value = if matches!(name, acl::ACCESS | acl::DEFAULT) {
            let acl = Acl::from_xattr(value)?.ok_or(VfsError::InvalidArgument)?;
            converted = acl.to_ext4();
            &converted
        } else {
            value
        };
        let mut state = self.fs.change(self.ino)?;
        state.xattr_set(self.ino, name, value, flags)?;
        state.operation_end()
    }

    fn listxattr(&self) -> Result<Vec<String>, VfsError> {
        let mut state = self.fs.state.lock();
        state.xattr_list(self.ino)
    }

    fn removexattr(&self, name: &str) -> Result<(), VfsError> {
        let mut state = self.fs.change(self.ino)?;
        state.xattr_remove(self.ino, name)?;
        state.operation_end()
    }
}

impl Ext4Fs {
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

    /// Read pages of a regular file into the frames of the page cache.
    fn read_pages(&self, ino: u32, index: u64, frames: &[u64]) -> Result<(), VfsError> {
        const PAGE: u64 = PAGE_SIZE as u64;
        let start = index * PAGE;
        let (size, runs) = {
            let mut state = self.state.lock();
            let size = state.file_size(ino)?;
            let end = size.min(start + frames.len() as u64 * PAGE);
            let block_size = self.geometry.block_size as u64;
            let runs = if start < end {
                state.map_range(
                    ino,
                    (start / block_size) as u32,
                    end.div_ceil(block_size) as u32,
                )?
            } else {
                Vec::new()
            };
            (size, runs)
        };
        block::read_runs(&self.device, &runs, frames).map_err(|_| VfsError::IoError)?;
        // The last block may go on past the end of the file.
        let valid = size.saturating_sub(start);
        let last = (valid / PAGE) as usize;
        if !valid.is_multiple_of(PAGE) && last < frames.len() {
            // SAFETY: the cache lends the frames for filling them.
            let page = unsafe { page_cache::frame_slice(frames[last]) };
            page[(valid % PAGE) as usize..].fill(0);
        }
        Ok(())
    }

    /// Write pages of a regular file from the frames of the page cache. This is
    /// where delayed blocks get their places.
    fn write_pages(&self, ino: u32, index: u64, frames: &[u64]) -> Result<(), VfsError> {
        const PAGE: u64 = PAGE_SIZE as u64;
        let start = index * PAGE;
        let block_size = self.geometry.block_size as u64;
        let mut committed = false;
        let (runs, ordered) = loop {
            let mut state = self.state.lock();
            state.operation_end()?;
            if state.read_only || state.aborted {
                return Err(VfsError::ReadOnlyFs);
            }
            let end = state
                .file_size(ino)?
                .min(start + frames.len() as u64 * PAGE);
            if start >= end {
                return Ok(());
            }
            let (first, last) = ((start / block_size) as u32, end.div_ceil(block_size) as u32);
            state.protect(ino)?;
            let mut state = quota::Change::new(state);
            let fresh = match state.allocate_range(ino, first, last) {
                Err(VfsError::NoSpace) if !committed && !state.pending_free.is_empty() => {
                    // Freed blocks become usable with the commit.
                    committed = true;
                    state.rollback();
                    state.commit()?;
                    continue;
                }
                result => result?,
            };
            state.raise_disk_size(ino, end)?;
            let runs = state.map_range(ino, first, last)?;
            state.charge()?;
            if fresh && state.undo.is_some() {
                // Keep new allocations private until ordered data reaches the
                // device. On error Drop restores the reservation and quota.
                let result = block::write_runs(&self.device, &runs, frames);
                self.writes.completed.fetch_add(1, Ordering::AcqRel);
                result.map_err(|_| VfsError::IoError)?;
                state.undo = None;
                return Ok(());
            }
            state.undo = None;
            break (runs, fresh.then(|| self.writes.begin()));
        };
        // Writers may modify the frames meanwhile; the cache writes them again
        // in that case.
        let result = block::write_runs(&self.device, &runs, frames);
        self.writes.completed.fetch_add(1, Ordering::AcqRel);
        drop(ordered);
        result.map_err(|_| VfsError::IoError)
    }
}

impl FileSystem for Ext4Fs {
    fn quota_types(&self) -> u8 {
        0b111
    }
    fn quota(
        &self,
        kind: usize,
        op: crate::vfs::quota::Op,
    ) -> Result<crate::vfs::quota::Reply, VfsError> {
        self.quota_op(kind, op)
    }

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
            free_blocks: state.free_blocks.saturating_sub(state.reserved),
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
/// across remount, and file data through the page cache.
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

    // Force the first data allocation to fail while inode slots remain free.
    let (free_blocks, free_inodes) = {
        let mut state = fs.state.lock();
        let saved = (state.free_blocks, state.free_inodes);
        state.free_blocks = 0;
        saved
    };
    let long_link = "a".repeat(FAST_SYMLINK_MAX + 1);
    assert_eq!(
        hdir.mkdir("failed-dir", 0o755).err(),
        Some(VfsError::NoSpace)
    );
    assert_eq!(
        hdir.symlink("failed-link", &long_link).err(),
        Some(VfsError::NoSpace)
    );
    assert_eq!(hdir.lookup("failed-dir").err(), Some(VfsError::NotFound));
    assert_eq!(hdir.lookup("failed-link").err(), Some(VfsError::NotFound));
    {
        let mut state = fs.state.lock();
        assert_eq!(state.free_inodes, free_inodes);
        state.free_blocks = free_blocks;
    }
    let link = hdir.symlink("long-link", &long_link).expect("long symlink");
    assert_eq!(link.readlink().unwrap(), long_link);
    hdir.unlink("long-link").unwrap();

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
    let mut page_out3 = [0xAAu8; 4096];
    assert_eq!(beta2.read_at(0, &mut page_out3).unwrap(), 4096);
    assert_eq!(page_out3, page_in);

    kinfo!("ext4: htree + xattr self-test passed");
}

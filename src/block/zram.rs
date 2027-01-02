/*
 *
 *       src/block/zram.rs
 *       Compressed RAM block device (/dev/zram0) and Linux swap subsystem
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Compressed RAM block device (`/dev/zram0`) and Linux-compatible swap
//! subsystem (`swapon` / `swapoff` / `swap_out` / `swap_in` / `swap_free`).
//!
//! Pages written to [`ZramDevice`] are compressed with a fast, integer-only
//! (soft-float safe) LZ4-block hash-table compressor with dedicated zero-page
//! and same-fill fast paths. Incompressible pages (>= 3840 bytes compressed)
//! are stored verbatim so pages never expand.

use super::{BlockDevice, BlockDeviceInfo, BlockDeviceKind, BlockError, SECTOR_SIZE};
use crate::{
    mm::pmm,
    sched,
    sync::{Mutex, SpinLock},
    user::uaccess,
    vfs::{self, Inode, InodeKind, VfsError, abi},
};
use alloc::{boxed::Box, collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

/// Page size handled by the zram compressor and swap subsystem (4 KiB).
pub const PAGE_SIZE: usize = 4096;

/// Default `/dev/zram0` capacity: 32 MiB (65536 sectors = 8192 compressed pages).
pub const DEFAULT_DISKSIZE_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum number of concurrently active swap areas (Linux `MAX_SWAPFILES` subset).
pub const MAX_SWAPFILES: usize = 8;

/// Linux `swapon(2)` flag: use explicit priority from `SWAP_FLAG_PRIO_MASK`.
pub const SWAP_FLAG_PREFER: i32 = 0x8000;

/// Linux `swapon(2)` priority bitmask (`0..=32767`).
pub const SWAP_FLAG_PRIO_MASK: i32 = 0x7fff;

/// Linux `swapon(2)` discard flags.
pub const SWAP_FLAG_DISCARD: i32 = 0x10000;
const SWAP_FLAG_DISCARD_ONCE: i32 = 0x20000;
const SWAP_FLAG_DISCARD_PAGES: i32 = 0x40000;
const SWAP_FLAGS_VALID: i32 = SWAP_FLAG_PREFER
    | SWAP_FLAG_PRIO_MASK
    | SWAP_FLAG_DISCARD
    | SWAP_FLAG_DISCARD_ONCE
    | SWAP_FLAG_DISCARD_PAGES;

/// Maximum compressed payload size; pages that do not compress below this
/// threshold are stored raw to avoid expansion overhead.
const MAX_COMPRESSED_LEN: usize = 3840;

const SECTORS_PER_PAGE: u64 = (PAGE_SIZE / SECTOR_SIZE) as u64;

/// LZ4 hash table log2 size (`2^10 = 1024` entries = 2 KiB on stack).
const LZ4_HASH_LOG: u32 = 10;
const LZ4_HASH_SIZE: usize = 1 << LZ4_HASH_LOG;
const LZ4_HASH_EMPTY: u16 = u16::MAX;
const LZ4_MIN_MATCH: usize = 4;
const LZ4_LAST_LITERALS: usize = 5;

/// Compressed representation of a single 4 KiB page frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompressedPage {
    /// All 4096 bytes are `0x00` (0 bytes stored on heap).
    Zero,
    /// All 512 little-endian `u64` words equal `element` (0 bytes stored on heap).
    SameFill(u64),
    /// Standard LZ4-block compressed stream strictly smaller than 3840 bytes.
    Compressed(Box<[u8]>),
    /// Incompressible page stored verbatim (4096 bytes).
    Raw(Box<[u8; PAGE_SIZE]>),
}

impl CompressedPage {
    /// Heap payload size in bytes (0 for zero and same-fill pages).
    pub fn compressed_size(&self) -> usize {
        match self {
            Self::Zero | Self::SameFill(_) => 0,
            Self::Compressed(data) => data.len(),
            Self::Raw(_) => PAGE_SIZE,
        }
    }

    // Like zram's pool counter, exclude the slot table itself. Account
    // the heap size class, including internal fragmentation of each box.
    fn allocated(&self) -> u64 {
        let bytes: &[u8] = match self {
            Self::Compressed(b) => b,
            Self::Raw(b) => &b[..],
            _ => return 0,
        };
        crate::mm::slab::payload_size(core::alloc::Layout::for_value(bytes)) as u64
    }
    pub fn is_zero(&self) -> bool {
        matches!(self, Self::Zero)
    }

    pub fn is_same_fill(&self) -> bool {
        matches!(self, Self::SameFill(_))
    }
}

#[inline]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]])
}

#[inline]
fn read_u64_le(src: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes([
        src[pos],
        src[pos + 1],
        src[pos + 2],
        src[pos + 3],
        src[pos + 4],
        src[pos + 5],
        src[pos + 6],
        src[pos + 7],
    ])
}

#[inline]
fn lz4_hash4(val: u32) -> usize {
    (val.wrapping_mul(2_654_435_761u32) >> (32 - LZ4_HASH_LOG)) as usize
}

#[inline]
fn extra_len_bytes(len_minus_15: usize) -> usize {
    (len_minus_15 / 255) + 1
}

#[inline]
fn write_extra_len(out: &mut [u8], op: &mut usize, mut rem: usize) {
    while rem >= 255 {
        out[*op] = 255;
        *op += 1;
        rem -= 255;
    }
    out[*op] = rem as u8;
    *op += 1;
}

/// Check if all 512 little-endian `u64` words of `src` are equal.
fn check_same_fill(src: &[u8; PAGE_SIZE]) -> Option<u64> {
    let first = read_u64_le(src, 0);
    let mut off = 8;
    while off < PAGE_SIZE {
        if read_u64_le(src, off) != first {
            return None;
        }
        off += 8;
    }
    Some(first)
}

/// Compress a 4 KiB page using integer-only zero/same-fill detection and an
/// LZ4-block hash-table compressor.
///
/// Pages that do not compress below 3840 bytes are returned as
/// [`CompressedPage::Raw`] so incompressible data never expands.
pub fn compress_page(src: &[u8; PAGE_SIZE]) -> CompressedPage {
    if let Some(word) = check_same_fill(src) {
        return if word == 0 {
            CompressedPage::Zero
        } else {
            CompressedPage::SameFill(word)
        };
    }

    let mut table = [LZ4_HASH_EMPTY; LZ4_HASH_SIZE];
    let mut out = [0u8; MAX_COMPRESSED_LEN];
    let mut op = 0usize;

    let match_limit = PAGE_SIZE - LZ4_LAST_LITERALS; // 4091
    let scan_limit = match_limit - LZ4_MIN_MATCH; // 4087
    let mut anchor = 0usize;
    let mut ip = 0usize;

    while ip <= scan_limit {
        let seq = read_u32_le(src, ip);
        let h = lz4_hash4(seq);
        let ref_idx = table[h] as usize;
        table[h] = ip as u16;

        if ref_idx < ip && ip - ref_idx <= 4095 && read_u32_le(src, ref_idx) == seq {
            // Extend match backwards into pending literals to maximize match length.
            let mut m_ip = ip;
            let mut m_ref = ref_idx;
            while m_ip > anchor && m_ref > 0 && src[m_ip - 1] == src[m_ref - 1] {
                m_ip -= 1;
                m_ref -= 1;
            }

            // Extend match forwards up to `match_limit`, preserving >= 5 trailing literals.
            let mut match_len = LZ4_MIN_MATCH;
            while m_ip + match_len < match_limit && src[m_ref + match_len] == src[m_ip + match_len]
            {
                match_len += 1;
            }

            let lit_len = m_ip - anchor;
            let ml_base = match_len - LZ4_MIN_MATCH;
            let lit_extra = if lit_len >= 15 {
                extra_len_bytes(lit_len - 15)
            } else {
                0
            };
            let ml_extra = if ml_base >= 15 {
                extra_len_bytes(ml_base - 15)
            } else {
                0
            };
            let needed = 1 + lit_extra + lit_len + 2 + ml_extra;
            if op + needed >= MAX_COMPRESSED_LEN {
                return CompressedPage::Raw(Box::new(*src));
            }

            let token = ((lit_len.min(15) as u8) << 4) | (ml_base.min(15) as u8);
            out[op] = token;
            op += 1;

            if lit_len >= 15 {
                write_extra_len(&mut out, &mut op, lit_len - 15);
            }
            if lit_len > 0 {
                out[op..op + lit_len].copy_from_slice(&src[anchor..m_ip]);
                op += lit_len;
            }

            let offset = (m_ip - m_ref) as u16;
            let off_le = offset.to_le_bytes();
            out[op] = off_le[0];
            out[op + 1] = off_le[1];
            op += 2;

            if ml_base >= 15 {
                write_extra_len(&mut out, &mut op, ml_base - 15);
            }

            ip = m_ip + match_len;
            anchor = ip;
            if ip >= 2 && ip - 2 <= scan_limit {
                let tail_h = lz4_hash4(read_u32_le(src, ip - 2));
                table[tail_h] = (ip - 2) as u16;
            }
        } else {
            // Mild step acceleration over incompressible runs without hurting text ratio.
            let step = 1 + ((ip - anchor) >> 6);
            ip += step;
        }
    }

    // Final sequence: trailing literals only (no offset/match suffix).
    let lit_len = PAGE_SIZE - anchor;
    let lit_extra = if lit_len >= 15 {
        extra_len_bytes(lit_len - 15)
    } else {
        0
    };
    let needed = 1 + lit_extra + lit_len;
    if op + needed >= MAX_COMPRESSED_LEN {
        return CompressedPage::Raw(Box::new(*src));
    }

    out[op] = (lit_len.min(15) as u8) << 4;
    op += 1;
    if lit_len >= 15 {
        write_extra_len(&mut out, &mut op, lit_len - 15);
    }
    out[op..op + lit_len].copy_from_slice(&src[anchor..PAGE_SIZE]);
    op += lit_len;

    CompressedPage::Compressed(out[..op].to_vec().into_boxed_slice())
}

/// Decompress a [`CompressedPage`] back into an exact 4 KiB page buffer.
pub fn decompress_page(page: &CompressedPage, dst: &mut [u8; PAGE_SIZE]) {
    match page {
        CompressedPage::Zero => {
            dst.fill(0);
        }
        CompressedPage::SameFill(word) => {
            let pattern = word.to_le_bytes();
            let mut off = 0usize;
            while off < PAGE_SIZE {
                dst[off..off + 8].copy_from_slice(&pattern);
                off += 8;
            }
        }
        CompressedPage::Raw(raw) => {
            dst.copy_from_slice(&raw[..]);
        }
        CompressedPage::Compressed(data) => {
            let in_len = data.len();
            let mut ip = 0usize;
            let mut op = 0usize;

            while ip < in_len {
                let token = data[ip];
                ip += 1;

                let mut lit_len = (token >> 4) as usize;
                if lit_len == 15 {
                    loop {
                        if ip >= in_len {
                            break;
                        }
                        let extra = data[ip] as usize;
                        ip += 1;
                        lit_len = lit_len.saturating_add(extra);
                        if extra != 255 {
                            break;
                        }
                    }
                }

                if ip.saturating_add(lit_len) > in_len || op.saturating_add(lit_len) > PAGE_SIZE {
                    break;
                }
                dst[op..op + lit_len].copy_from_slice(&data[ip..ip + lit_len]);
                ip += lit_len;
                op += lit_len;

                // Last sequence ends immediately after its literal run.
                if ip >= in_len {
                    break;
                }

                if ip + 2 > in_len {
                    break;
                }
                let offset = u16::from_le_bytes([data[ip], data[ip + 1]]) as usize;
                ip += 2;
                if offset == 0 || offset > op {
                    break;
                }

                let mut match_len = ((token & 0x0F) as usize) + LZ4_MIN_MATCH;
                if (token & 0x0F) == 15 {
                    loop {
                        if ip >= in_len {
                            break;
                        }
                        let extra = data[ip] as usize;
                        ip += 1;
                        match_len = match_len.saturating_add(extra);
                        if extra != 255 {
                            break;
                        }
                    }
                }

                if op.saturating_add(match_len) > PAGE_SIZE {
                    break;
                }

                // Byte-by-byte copy handles overlapping matches (e.g. offset < match_len).
                let mut src_pos = op - offset;
                for _ in 0..match_len {
                    dst[op] = dst[src_pos];
                    op += 1;
                    src_pos += 1;
                }
            }

            if op < PAGE_SIZE {
                dst[op..PAGE_SIZE].fill(0);
            }
        }
    }
}

/// Statistics exposed for `/sys/block/zram0/mm_stat` and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZramStats {
    pub disksize: u64,
    pub orig_data_size: u64,
    pub compr_data_size: u64,
    pub mem_used_total: u64,
    pub zero_pages: u64,
    pub same_pages: u64,
    pub pages_stored: u64,
    pub num_reads: u64,
    pub num_writes: u64,
}

struct ZramState {
    peak_bytes: u64,
    allocated: u64,
    huge_pages_since: u64,
    total_pages: u64,
    pages: BTreeMap<u64, CompressedPage>,
    orig_data_size: u64,
    compr_data_size: u64,
    zero_pages: u64,
    same_pages: u64,
    huge_pages: u64,
    num_reads: u64,
    num_writes: u64,
}

impl ZramState {
    fn new(total_pages: u64) -> Self {
        Self {
            total_pages,
            pages: BTreeMap::new(),
            peak_bytes: 0,
            allocated: 0,
            huge_pages_since: 0,
            orig_data_size: 0,
            compr_data_size: 0,
            zero_pages: 0,
            same_pages: 0,
            huge_pages: 0,
            num_reads: 0,
            num_writes: 0,
        }
    }

    fn subtract_page(&mut self, page: &CompressedPage) {
        self.allocated -= page.allocated();
        self.orig_data_size = self.orig_data_size.saturating_sub(PAGE_SIZE as u64);
        self.compr_data_size = self
            .compr_data_size
            .saturating_sub(page.compressed_size() as u64);
        match page {
            CompressedPage::Zero => self.zero_pages = self.zero_pages.saturating_sub(1),
            CompressedPage::SameFill(_) => self.same_pages = self.same_pages.saturating_sub(1),
            CompressedPage::Raw(_) => self.huge_pages = self.huge_pages.saturating_sub(1),
            CompressedPage::Compressed(_) => {}
        }
    }

    fn add_page(&mut self, page: &CompressedPage) {
        self.allocated += page.allocated();
        self.orig_data_size = self.orig_data_size.saturating_add(PAGE_SIZE as u64);
        self.compr_data_size = self
            .compr_data_size
            .saturating_add(page.compressed_size() as u64);
        match page {
            CompressedPage::Zero => self.zero_pages = self.zero_pages.saturating_add(1),
            CompressedPage::SameFill(_) => self.same_pages = self.same_pages.saturating_add(1),
            CompressedPage::Raw(_) => self.huge_pages = self.huge_pages.saturating_add(1),
            CompressedPage::Compressed(_) => {}
        }
    }

    fn store_page(&mut self, page_idx: u64, compressed: CompressedPage) {
        if let Some(old) = self.pages.remove(&page_idx) {
            self.subtract_page(&old);
        }
        self.add_page(&compressed);
        if matches!(compressed, CompressedPage::Raw(_)) {
            self.huge_pages_since += 1;
        }
        self.pages.insert(page_idx, compressed);
        self.peak_bytes = self.peak_bytes.max(self.snapshot_stats().mem_used_total);
    }

    fn discard_page(&mut self, page_idx: u64) {
        if let Some(old) = self.pages.remove(&page_idx) {
            self.subtract_page(&old);
        }
    }

    fn snapshot_stats(&self) -> ZramStats {
        let pages_stored = self.pages.len() as u64;
        ZramStats {
            disksize: self.total_pages.saturating_mul(PAGE_SIZE as u64),
            orig_data_size: self.orig_data_size,
            compr_data_size: self.compr_data_size,
            mem_used_total: self.allocated,
            zero_pages: self.zero_pages,
            same_pages: self.same_pages,
            pages_stored,
            num_reads: self.num_reads,
            num_writes: self.num_writes,
        }
    }
}

/// Compressed in-RAM block device (`/dev/zram0`).
pub struct ZramDevice {
    name: String,
    disksize: AtomicU64,
    state: Mutex<ZramState>,
}

impl ZramDevice {
    /// Construct a new compressed RAM block device with `disksize_bytes` capacity
    /// (rounded down to a 4 KiB page multiple).
    pub fn new(name: &str, disksize_bytes: u64) -> Arc<Self> {
        let total_pages = disksize_bytes / PAGE_SIZE as u64;
        let aligned_bytes = total_pages.saturating_mul(PAGE_SIZE as u64);
        Arc::new(Self {
            name: String::from(name),
            disksize: AtomicU64::new(aligned_bytes),
            state: Mutex::new(ZramState::new(total_pages)),
        })
    }

    /// Resize the zram device capacity in bytes (must be a 4 KiB multiple).
    ///
    /// Shrinking drops any stored compressed pages beyond the new capacity and
    /// updates memory accounting accordingly. Setting `bytes == 0` resets storage.
    pub fn set_disksize(&self, bytes: u64) -> Result<(), BlockError> {
        if !bytes.is_multiple_of(PAGE_SIZE as u64) {
            return Err(BlockError::InvalidBuffer);
        }
        let new_pages = bytes / PAGE_SIZE as u64;
        let mut st = self.state.lock();
        if new_pages == 0 {
            st.pages.clear();
            st.orig_data_size = 0;
            st.compr_data_size = 0;
            st.zero_pages = 0;
            st.same_pages = 0;
            st.huge_pages = 0;
            st.peak_bytes = 0;
            st.allocated = 0;
            st.huge_pages_since = 0;
        } else if new_pages < st.total_pages {
            let drop_keys: Vec<u64> = st.pages.range(new_pages..).map(|(&k, _)| k).collect();
            for k in drop_keys {
                st.discard_page(k);
            }
        }
        st.total_pages = new_pages;
        self.disksize.store(bytes, Ordering::Release);
        Ok(())
    }

    /// Discard all stored pages while preserving current disksize.
    pub fn reset(&self) {
        let mut st = self.state.lock();
        st.pages.clear();
        st.orig_data_size = 0;
        st.compr_data_size = 0;
        st.zero_pages = 0;
        st.same_pages = 0;
        st.huge_pages = 0;
        st.peak_bytes = 0;
        st.allocated = 0;
        st.huge_pages_since = 0;
    }

    /// Discard a single 4 KiB compressed slot (reclaiming its heap memory).
    pub fn discard_page(&self, page_index: u64) {
        self.state.lock().discard_page(page_index);
    }

    /// Snapshot current compression and I/O statistics.
    pub fn stats(&self) -> ZramStats {
        self.state.lock().snapshot_stats()
    }

    /// Format statistics in Linux `/sys/block/zram0/mm_stat` format.
    pub fn mm_stat_string(&self) -> String {
        let st = self.state.lock();
        let snap = st.snapshot_stats();
        let total_same = snap.zero_pages.saturating_add(snap.same_pages);
        format!(
            "{} {} {} 0 {} {} 0 {} {}\n",
            snap.orig_data_size,
            snap.compr_data_size,
            snap.mem_used_total,
            st.peak_bytes,
            total_same,
            st.huge_pages,
            st.huge_pages_since
        )
    }
}

impl BlockDevice for ZramDevice {
    fn info(&self) -> BlockDeviceInfo {
        let cap = self.disksize.load(Ordering::Acquire);
        BlockDeviceInfo {
            name: self.name.clone(),
            model: String::from("SpaceKernel zram Compressed RAM Disk"),
            serial: String::from("ZRAM0001"),
            kind: BlockDeviceKind::RamDisk,
            block_size: SECTOR_SIZE,
            total_blocks: cap / SECTOR_SIZE as u64,
            read_only: false,
            removable: false,
        }
    }

    fn read_blocks(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        let needed = count
            .checked_mul(SECTOR_SIZE)
            .ok_or(BlockError::InvalidBuffer)?;
        if buf.len() < needed {
            return Err(BlockError::InvalidBuffer);
        }
        let end_lba = lba
            .checked_add(count as u64)
            .ok_or(BlockError::OutOfRange)?;

        let mut st = self.state.lock();
        let total_sectors = st.total_pages.saturating_mul(SECTORS_PER_PAGE);
        if end_lba > total_sectors {
            return Err(BlockError::OutOfRange);
        }
        st.num_reads = st.num_reads.saturating_add(1);
        if count == 0 {
            return Ok(());
        }

        let mut page_buf = [0u8; PAGE_SIZE];
        let mut cur_lba = lba;
        let mut remaining = count;
        let mut buf_off = 0usize;

        while remaining > 0 {
            let page_idx = cur_lba / SECTORS_PER_PAGE;
            let sec_in_page = (cur_lba % SECTORS_PER_PAGE) as usize;
            let secs_here = (SECTORS_PER_PAGE as usize - sec_in_page).min(remaining);
            let byte_off = sec_in_page * SECTOR_SIZE;
            let byte_len = secs_here * SECTOR_SIZE;

            if let Some(compressed) = st.pages.get(&page_idx) {
                decompress_page(compressed, &mut page_buf);
                buf[buf_off..buf_off + byte_len]
                    .copy_from_slice(&page_buf[byte_off..byte_off + byte_len]);
            } else {
                buf[buf_off..buf_off + byte_len].fill(0);
            }

            cur_lba += secs_here as u64;
            remaining -= secs_here;
            buf_off += byte_len;
        }

        Ok(())
    }

    fn write_blocks(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        let needed = count
            .checked_mul(SECTOR_SIZE)
            .ok_or(BlockError::InvalidBuffer)?;
        if buf.len() < needed {
            return Err(BlockError::InvalidBuffer);
        }
        let end_lba = lba
            .checked_add(count as u64)
            .ok_or(BlockError::OutOfRange)?;

        let mut st = self.state.lock();
        let total_sectors = st.total_pages.saturating_mul(SECTORS_PER_PAGE);
        if end_lba > total_sectors {
            return Err(BlockError::OutOfRange);
        }
        st.num_writes = st.num_writes.saturating_add(1);
        if count == 0 {
            return Ok(());
        }

        let mut page_buf = [0u8; PAGE_SIZE];
        let mut cur_lba = lba;
        let mut remaining = count;
        let mut buf_off = 0usize;

        while remaining > 0 {
            let page_idx = cur_lba / SECTORS_PER_PAGE;
            let sec_in_page = (cur_lba % SECTORS_PER_PAGE) as usize;
            let secs_here = (SECTORS_PER_PAGE as usize - sec_in_page).min(remaining);
            let byte_off = sec_in_page * SECTOR_SIZE;
            let byte_len = secs_here * SECTOR_SIZE;

            if sec_in_page == 0 && secs_here == SECTORS_PER_PAGE as usize {
                // Full 4 KiB page overwrite: skip decompressing previous contents.
                page_buf.copy_from_slice(&buf[buf_off..buf_off + PAGE_SIZE]);
            } else {
                if let Some(existing) = st.pages.get(&page_idx) {
                    decompress_page(existing, &mut page_buf);
                } else {
                    page_buf.fill(0);
                }
                page_buf[byte_off..byte_off + byte_len]
                    .copy_from_slice(&buf[buf_off..buf_off + byte_len]);
            }

            let compressed = compress_page(&page_buf);
            st.store_page(page_idx, compressed);

            cur_lba += secs_here as u64;
            remaining -= secs_here;
            buf_off += byte_len;
        }

        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

static ZRAM0: SpinLock<Option<Arc<ZramDevice>>> = SpinLock::new(None);

/// Initialize and register `/dev/zram0` (32 MiB compressed RAM disk) with the
/// block subsystem. Idempotent if called more than once.
pub fn init() {
    let dev = {
        let mut guard = ZRAM0.lock();
        if guard.is_some() {
            return;
        }
        let dev = ZramDevice::new("zram0", DEFAULT_DISKSIZE_BYTES);
        *guard = Some(dev.clone());
        dev
    };

    let _ = super::register_device(dev);
    crate::kinfo!(
        "zram: registered /dev/zram0 ({} MiB compressed RAM block device)",
        DEFAULT_DISKSIZE_BYTES / (1024 * 1024)
    );
}

/// Return a handle to `/dev/zram0` if [`init`] has run.
pub fn zram0() -> Option<Arc<ZramDevice>> {
    ZRAM0.lock().clone()
}

/// Snapshot `/dev/zram0` statistics (suitable for `/sys/block/zram0/mm_stat`).
pub fn stats() -> ZramStats {
    zram0().map(|dev| dev.stats()).unwrap_or_default()
}

// ============================================================================
// Linux Swap Subsystem (`swapon` / `swapoff` / `swap_out` / `swap_in`)
// ============================================================================

/// Non-zero encoded swap entry `(swap_type: u8, slot_offset: u32)`.
///
/// Layout (bit 0 is always 0 so the value is safe to embed in non-present PTEs):
/// - bit `0`: `0` (not-present bit)
/// - bits `1..=7`: `swap_type + 1` (`1..=MAX_SWAPFILES`, guarantees non-zero)
/// - bits `8..=39`: `slot_offset: u32`
/// - bits `40..=63`: `0`
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SwapEntry(pub u64);

impl SwapEntry {
    pub const fn new(swap_type: u8, slot_offset: u32) -> Self {
        let encoded_type = ((swap_type as u64) + 1) & 0x7F;
        Self((encoded_type << 1) | ((slot_offset as u64) << 8))
    }

    pub const fn swap_type(self) -> u8 {
        (((self.0 >> 1) & 0x7F).saturating_sub(1)) as u8
    }

    pub const fn slot_offset(self) -> u32 {
        ((self.0 >> 8) & 0xFFFF_FFFF) as u32
    }

    pub const fn is_valid(self) -> bool {
        let raw_type = (self.0 >> 1) & 0x7F;
        (self.0 & 1) == 0
            && raw_type >= 1
            && raw_type <= MAX_SWAPFILES as u64
            && (self.0 >> 40) == 0
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Clone)]
enum SwapBacking {
    Block {
        dev: Arc<dyn BlockDevice>,
        zram: Option<Arc<ZramDevice>>,
    },
    File(Arc<dyn Inode>),
}

impl SwapBacking {
    fn read_page(&self, slot: u32, dst: &mut [u8; PAGE_SIZE]) -> Result<(), VfsError> {
        match self {
            Self::Block { dev, .. } => {
                let lba = (slot as u64).saturating_mul(SECTORS_PER_PAGE);
                dev.read_blocks(lba, SECTORS_PER_PAGE as usize, dst)
                    .map_err(|_| VfsError::IoError)
            }
            Self::File(inode) => {
                let base_off = (slot as u64).saturating_mul(PAGE_SIZE as u64);
                let mut done = 0usize;
                while done < PAGE_SIZE {
                    let n = inode.read_at(base_off + done as u64, &mut dst[done..])?;
                    if n == 0 {
                        return Err(VfsError::IoError);
                    }
                    done += n;
                }
                Ok(())
            }
        }
    }

    fn write_page(&self, slot: u32, src: &[u8; PAGE_SIZE]) -> Result<(), VfsError> {
        match self {
            Self::Block { dev, .. } => {
                let lba = (slot as u64).saturating_mul(SECTORS_PER_PAGE);
                dev.write_blocks(lba, SECTORS_PER_PAGE as usize, src)
                    .map_err(|_| VfsError::IoError)
            }
            Self::File(inode) => {
                let base_off = (slot as u64).saturating_mul(PAGE_SIZE as u64);
                let mut done = 0usize;
                while done < PAGE_SIZE {
                    let n = inode.write_at(base_off + done as u64, &src[done..])?;
                    if n == 0 {
                        return Err(VfsError::IoError);
                    }
                    done += n;
                }
                Ok(())
            }
        }
    }

    fn discard_slot(&self, slot: u32) {
        if let Self::Block {
            zram: Some(zram), ..
        } = self
        {
            zram.discard_page(slot as u64);
        }
    }
}

struct SwapArea {
    name: String,
    kind: &'static str,
    backing: SwapBacking,
    priority: i16,
    capacity_pages: u32,
    usable_pages: u32,
    used_pages: u32,
    has_header: bool,
    bitmap: Vec<u64>,
    next_word: usize,
}

impl SwapArea {
    fn new(
        name: String,
        kind: &'static str,
        backing: SwapBacking,
        priority: i16,
        capacity_pages: u32,
        has_header: bool,
    ) -> Result<Self, VfsError> {
        let usable_pages = if has_header {
            capacity_pages.saturating_sub(1)
        } else {
            capacity_pages
        };
        if usable_pages == 0 {
            return Err(VfsError::InvalidArgument);
        }

        let words = (capacity_pages as usize).div_ceil(64);
        let mut bitmap = Vec::new();
        bitmap
            .try_reserve_exact(words)
            .map_err(|_| VfsError::NoMemory)?;
        bitmap.resize(words, 0u64);

        if has_header {
            bitmap[0] |= 1u64;
        }
        let rem_bits = (capacity_pages as usize) % 64;
        if rem_bits != 0 {
            bitmap[words - 1] |= !((1u64 << rem_bits) - 1);
        }

        Ok(Self {
            name,
            kind,
            backing,
            priority,
            capacity_pages,
            usable_pages,
            used_pages: 0,
            has_header,
            bitmap,
            next_word: 0,
        })
    }

    fn is_allocated(&self, slot: u32) -> bool {
        if slot >= self.capacity_pages || (self.has_header && slot == 0) {
            return false;
        }
        let word = (slot as usize) / 64;
        let bit = (slot as usize) % 64;
        (self.bitmap[word] & (1u64 << bit)) != 0
    }

    fn alloc_slot(&mut self) -> Option<u32> {
        if self.used_pages >= self.usable_pages {
            return None;
        }
        let nwords = self.bitmap.len();
        for step in 0..nwords {
            let word_idx = (self.next_word + step) % nwords;
            let word = self.bitmap[word_idx];
            if word != u64::MAX {
                let bit = (!word).trailing_zeros() as usize;
                let slot = (word_idx * 64 + bit) as u32;
                if slot < self.capacity_pages {
                    self.bitmap[word_idx] |= 1u64 << bit;
                    self.used_pages = self.used_pages.saturating_add(1);
                    self.next_word = word_idx;
                    return Some(slot);
                }
            }
        }
        None
    }

    fn free_slot(&mut self, slot: u32) -> bool {
        if slot >= self.capacity_pages || (self.has_header && slot == 0) {
            return false;
        }
        let word_idx = (slot as usize) / 64;
        let bit = (slot as usize) % 64;
        let mask = 1u64 << bit;
        if (self.bitmap[word_idx] & mask) == 0 {
            return false;
        }
        self.bitmap[word_idx] &= !mask;
        self.used_pages = self.used_pages.saturating_sub(1);
        if word_idx < self.next_word {
            self.next_word = word_idx;
        }
        true
    }

    fn matches_name(&self, query: &str) -> bool {
        if self.name == query {
            return true;
        }
        if let Some(stripped) = self.name.strip_prefix("/dev/")
            && stripped == query
        {
            return true;
        }
        if let Some(stripped) = query.strip_prefix("/dev/")
            && self.name == stripped
        {
            return true;
        }
        false
    }
}

struct SwapTable {
    areas: [Option<SwapArea>; MAX_SWAPFILES],
    next_auto_prio: i16,
}

impl SwapTable {
    const fn new() -> Self {
        Self {
            areas: [const { None }; MAX_SWAPFILES],
            next_auto_prio: -1,
        }
    }

    fn alloc_auto_priority(&mut self) -> i16 {
        let prio = self.next_auto_prio;
        self.next_auto_prio = self.next_auto_prio.saturating_sub(1);
        prio
    }
}

static SWAP_TABLE: Mutex<SwapTable> = Mutex::new(SwapTable::new());

fn canonical_swap_name(name: &str, is_block: bool) -> String {
    if name.starts_with('/') || !is_block {
        String::from(name)
    } else {
        format!("/dev/{}", name)
    }
}

/// Probe page 0 for a Linux `mkswap` v1/v2 signature (`SWAPSPACE2` / `SWAP-SPACE`).
///
/// Returns `(has_header, effective_capacity_pages)` so both `mkswap`-formatted
/// swap partitions/files and raw `/dev/zram0` devices work out of the box.
fn probe_swap_header(backing: &SwapBacking, raw_pages: u32) -> (bool, u32) {
    if raw_pages == 0 {
        return (false, 0);
    }
    let mut page0 = [0u8; PAGE_SIZE];
    if backing.read_page(0, &mut page0).is_err() {
        return (false, raw_pages);
    }
    let magic = &page0[PAGE_SIZE - 10..PAGE_SIZE];
    if magic == b"SWAPSPACE2" {
        // Linux v1 swap header: `version` at byte 1024, `last_page` at byte 1028.
        let version = read_u32_le(&page0, 1024);
        let last_page = read_u32_le(&page0, 1028);
        let pages = if version == 1 && last_page >= 1 {
            last_page.saturating_add(1).min(raw_pages)
        } else {
            raw_pages
        };
        (true, pages)
    } else if magic == b"SWAP-SPACE" {
        (true, raw_pages)
    } else {
        (false, raw_pages)
    }
}

fn match_zram_device(dev: &Arc<dyn BlockDevice>) -> Option<Arc<ZramDevice>> {
    zram0().filter(|z| core::ptr::eq(Arc::as_ptr(dev) as *const (), Arc::as_ptr(z) as *const ()))
}

fn swapon_inner(
    name: String,
    kind: &'static str,
    backing: SwapBacking,
    capacity_bytes: u64,
    priority: Option<i16>,
) -> Result<usize, VfsError> {
    let raw_pages_u64 = capacity_bytes / PAGE_SIZE as u64;
    if raw_pages_u64 == 0 {
        return Err(VfsError::InvalidArgument);
    }
    let raw_pages = raw_pages_u64.min(u32::MAX as u64) as u32;

    // Probe swap header outside `SWAP_TABLE` lock (may perform disk I/O).
    let (has_header, effective_pages) = probe_swap_header(&backing, raw_pages);
    if has_header && effective_pages < 2 {
        return Err(VfsError::InvalidArgument);
    }

    let mut table = SWAP_TABLE.lock();
    for slot in table.areas.iter().flatten() {
        if slot.matches_name(&name) {
            return Err(VfsError::Busy);
        }
    }

    let free_type = table
        .areas
        .iter()
        .position(|slot| slot.is_none())
        .ok_or(VfsError::NotPermitted)?;

    let prio = match priority {
        Some(p) => p,
        None => table.alloc_auto_priority(),
    };

    let area = SwapArea::new(name, kind, backing, prio, effective_pages, has_header)?;
    table.areas[free_type] = Some(area);
    Ok(free_type)
}

/// Enable a block device as a kernel swap area with the specified `priority`.
///
/// Returns the assigned swap type index (`0..MAX_SWAPFILES`).
pub fn swapon_device(
    name: &str,
    dev: Arc<dyn BlockDevice>,
    priority: i16,
) -> Result<usize, VfsError> {
    let info = dev.info();
    if info.read_only {
        return Err(VfsError::ReadOnlyFs);
    }
    if info.block_size != SECTOR_SIZE {
        return Err(VfsError::InvalidArgument);
    }
    let capacity = info.capacity_bytes();
    let zram = match_zram_device(&dev);
    let canonical = canonical_swap_name(name, true);
    swapon_inner(
        canonical,
        "partition",
        SwapBacking::Block { dev, zram },
        capacity,
        Some(priority),
    )
}

/// Disable an active swap area by name (accepts either `"zram0"` or `"/dev/zram0"`).
///
/// Returns `VfsError::Busy` (`-EBUSY`) if any swap slots are still in use, or
/// `VfsError::InvalidArgument` (`-EINVAL`) if no matching active swap exists.
pub fn swapoff_name(name: &str) -> Result<(), VfsError> {
    let mut table = SWAP_TABLE.lock();
    let idx = table
        .areas
        .iter()
        .position(|slot| slot.as_ref().is_some_and(|a| a.matches_name(name)))
        .ok_or(VfsError::InvalidArgument)?;

    if table.areas[idx].as_ref().is_some_and(|a| a.used_pages > 0) {
        return Err(VfsError::Busy);
    }
    table.areas[idx] = None;
    Ok(())
}

/// Linux `swapon(2)` syscall handler.
///
/// Requires root (`euid == 0`). Supports block devices (including `/dev/zram0`)
/// and regular swapfiles. Enforces `MAX_SWAPFILES = 8` and returns standard
/// negative Linux errno values (`-EPERM`, `-EINVAL`, `-EBUSY`, `-ENOENT`, `-ENOMEM`).
pub fn sys_swapon(path_ptr: u64, swapflags: i32) -> i64 {
    if sched::current().is_some_and(|task| task.credentials().euid != 0) {
        return -abi::EPERM;
    }
    if (swapflags & !SWAP_FLAGS_VALID) != 0 {
        return -abi::EINVAL;
    }

    let path_str = match uaccess::string(path_ptr, 512) {
        Ok(s) => s,
        Err(err) => return err.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(abi::AT_FDCWD, &path_str) {
        Ok(p) => p,
        Err(err) => return err.to_errno(),
    };

    let (inode, resolved) = match vfs::lookup_abs(&abs_path, true) {
        Ok(pair) => pair,
        Err(err) => return err.to_errno(),
    };
    let meta = match inode.metadata() {
        Ok(m) => m,
        Err(err) => return err.to_errno(),
    };

    let priority = if (swapflags & SWAP_FLAG_PREFER) != 0 {
        Some((swapflags & SWAP_FLAG_PRIO_MASK) as i16)
    } else {
        None
    };

    let result = match meta.kind {
        InodeKind::BlockDevice => {
            let block_dev = resolved
                .strip_prefix("/dev/")
                .and_then(super::find_device)
                .map(|(_, dev)| dev)
                .or_else(|| {
                    if (meta.rdev >> 8) == 8 {
                        let target_id = (meta.rdev & 0xFF) as usize;
                        super::devices_with_ids()
                            .into_iter()
                            .find(|(id, _)| *id == target_id)
                            .map(|(_, dev)| dev)
                    } else {
                        None
                    }
                });

            if let Some(dev) = block_dev {
                let info = dev.info();
                if info.read_only {
                    Err(VfsError::ReadOnlyFs)
                } else if info.block_size != SECTOR_SIZE {
                    Err(VfsError::InvalidArgument)
                } else {
                    let cap = info.capacity_bytes();
                    let zram = match_zram_device(&dev);
                    swapon_inner(
                        resolved,
                        "partition",
                        SwapBacking::Block { dev, zram },
                        cap,
                        priority,
                    )
                }
            } else {
                swapon_inner(
                    resolved,
                    "partition",
                    SwapBacking::File(inode),
                    meta.size,
                    priority,
                )
            }
        }
        InodeKind::Regular => swapon_inner(
            resolved,
            "file",
            SwapBacking::File(inode),
            meta.size,
            priority,
        ),
        _ => Err(VfsError::InvalidArgument),
    };

    match result {
        Ok(_) => 0,
        Err(err) => err.to_errno(),
    }
}

/// Linux `swapoff(2)` syscall handler.
pub fn sys_swapoff(path_ptr: u64) -> i64 {
    if sched::current().is_some_and(|task| task.credentials().euid != 0) {
        return -abi::EPERM;
    }

    let path_str = match uaccess::string(path_ptr, 512) {
        Ok(s) => s,
        Err(err) => return err.to_errno(),
    };
    let abs_path = match vfs::resolve_at_path(abi::AT_FDCWD, &path_str) {
        Ok(p) => p,
        Err(err) => return err.to_errno(),
    };

    let (_, resolved) = match vfs::lookup_abs(&abs_path, true) {
        Ok(pair) => pair,
        Err(err) => return err.to_errno(),
    };

    match swapoff_name(&resolved) {
        Ok(()) => 0,
        Err(err) => err.to_errno(),
    }
}

/// Swap out the 4 KiB physical page at `phys` to the highest-priority active
/// swap area with free slots, returning its [`SwapEntry`].
pub fn swap_out(phys: u64) -> Result<SwapEntry, VfsError> {
    if phys == 0 || !phys.is_multiple_of(PAGE_SIZE as u64) || pmm::refcount(phys).is_err() {
        return Err(VfsError::InvalidArgument);
    }

    let mut page_buf = [0u8; PAGE_SIZE];
    // SAFETY: `pmm::refcount(phys)` succeeded, so `phys` is a live allocated
    // 4 KiB frame mapped in HHDM.
    unsafe {
        let src = pmm::phys_to_virt(phys) as *const u8;
        core::ptr::copy_nonoverlapping(src, page_buf.as_mut_ptr(), PAGE_SIZE);
    }

    let (swap_type, slot, backing) = {
        let mut table = SWAP_TABLE.lock();
        let best_idx = table
            .areas
            .iter()
            .enumerate()
            .filter_map(|(idx, area)| {
                area.as_ref()
                    .filter(|a| a.used_pages < a.usable_pages)
                    .map(|a| (idx, a.priority))
            })
            .max_by_key(|&(_, prio)| prio)
            .map(|(idx, _)| idx)
            .ok_or(VfsError::NoMemory)?;

        let area = table.areas[best_idx].as_mut().ok_or(VfsError::NoMemory)?;
        let slot = area.alloc_slot().ok_or(VfsError::NoMemory)?;
        (best_idx as u8, slot, area.backing.clone())
    };

    if let Err(err) = backing.write_page(slot, &page_buf) {
        let mut table = SWAP_TABLE.lock();
        if let Some(area) = table.areas[swap_type as usize].as_mut() {
            area.free_slot(slot);
        }
        return Err(err);
    }

    Ok(SwapEntry::new(swap_type, slot))
}

/// Swap in a 4 KiB page from `entry` into the destination physical frame `dst_phys`.
///
/// Leaves the swap slot allocated until the caller explicitly calls [`swap_free`].
pub fn swap_in(entry: SwapEntry, dst_phys: u64) -> Result<(), VfsError> {
    if !entry.is_valid()
        || dst_phys == 0
        || !dst_phys.is_multiple_of(PAGE_SIZE as u64)
        || pmm::refcount(dst_phys).is_err()
    {
        return Err(VfsError::InvalidArgument);
    }

    let swap_type = entry.swap_type() as usize;
    let slot = entry.slot_offset();

    let backing = {
        let table = SWAP_TABLE.lock();
        let area = table.areas[swap_type]
            .as_ref()
            .ok_or(VfsError::InvalidArgument)?;
        if !area.is_allocated(slot) {
            return Err(VfsError::InvalidArgument);
        }
        area.backing.clone()
    };

    let mut page_buf = [0u8; PAGE_SIZE];
    backing.read_page(slot, &mut page_buf)?;

    // SAFETY: `pmm::refcount(dst_phys)` succeeded, so `dst_phys` is a live
    // allocated 4 KiB frame mapped in HHDM.
    unsafe {
        let dst = pmm::phys_to_virt(dst_phys) as *mut u8;
        core::ptr::copy_nonoverlapping(page_buf.as_ptr(), dst, PAGE_SIZE);
    }
    Ok(())
}

/// Release a previously allocated swap slot (and discard its compressed storage
/// immediately when backed by [`ZramDevice`]).
pub fn swap_free(entry: SwapEntry) {
    if !entry.is_valid() {
        return;
    }
    let swap_type = entry.swap_type() as usize;
    let slot = entry.slot_offset();

    let discard_backing = {
        let mut table = SWAP_TABLE.lock();
        let Some(area) = table.areas[swap_type].as_mut() else {
            return;
        };
        if area.free_slot(slot) {
            Some(area.backing.clone())
        } else {
            None
        }
    };

    if let Some(backing) = discard_backing {
        backing.discard_slot(slot);
    }
}

/// Return `(total_kb, free_kb)` across all active swap areas for `/proc/meminfo`
/// (`SwapTotal` / `SwapFree`).
pub fn swap_stats() -> (u64, u64) {
    let table = SWAP_TABLE.lock();
    let mut total_pages = 0u64;
    let mut free_pages = 0u64;
    for area in table.areas.iter().flatten() {
        let usable = area.usable_pages as u64;
        let used = area.used_pages as u64;
        total_pages = total_pages.saturating_add(usable);
        free_pages = free_pages.saturating_add(usable.saturating_sub(used));
    }
    (total_pages.saturating_mul(4), free_pages.saturating_mul(4))
}

/// Format active swap areas in Linux `/proc/swaps` table format.
pub fn proc_swaps() -> String {
    let table = SWAP_TABLE.lock();
    let mut out = String::from("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n");
    for area in table.areas.iter().flatten() {
        let size_kb = (area.usable_pages as u64).saturating_mul(4);
        let used_kb = (area.used_pages as u64).saturating_mul(4);
        out.push_str(&format!(
            "{:<40}{:<16}{:<16}{:<16}{}\n",
            area.name, area.kind, size_kb, used_kb, area.priority
        ));
    }
    out
}

/// Boot-time self-test verifying LZ4 page compression ratios and round-trip
/// fidelity, `ZramDevice` sector R/W, and `swapon`/`swap_out`/`swap_in`/
/// `swap_free`/`swapoff` with zero PMM leaks.
pub fn self_test() {
    // 1. Compressor round-trip: zero page, same-fill page, patterned text/kernel data,
    //    mixed overlapping RLE/LZ4 matches, and incompressible pseudo-random bytes.
    let zero_src = [0u8; PAGE_SIZE];
    let zero_cmp = compress_page(&zero_src);
    assert!(zero_cmp.is_zero(), "zram: zero page not detected");
    assert_eq!(zero_cmp.compressed_size(), 0);
    let mut decoded = [0xFFu8; PAGE_SIZE];
    decompress_page(&zero_cmp, &mut decoded);
    assert_eq!(decoded, zero_src, "zram: zero page round-trip mismatch");

    let same_src = [0xA5u8; PAGE_SIZE];
    let same_cmp = compress_page(&same_src);
    assert!(same_cmp.is_same_fill(), "zram: same-fill page not detected");
    assert_eq!(same_cmp.compressed_size(), 0);
    decoded.fill(0);
    decompress_page(&same_cmp, &mut decoded);
    assert_eq!(decoded, same_src, "zram: same-fill round-trip mismatch");

    // Patterned kernel text data (must compress to < 50% of 4096 bytes).
    let mut text_src = [0u8; PAGE_SIZE];
    let sample = b"[   12.345678] spacekernel: page_cache hit=1024 miss=16 dirty=4 active=512\n";
    for (i, b) in text_src.iter_mut().enumerate() {
        *b = sample[i % sample.len()];
        if i % 128 == 0 {
            *b = b'0' + ((i / 128) % 10) as u8;
        }
    }
    let text_cmp = compress_page(&text_src);
    assert!(
        matches!(text_cmp, CompressedPage::Compressed(_)),
        "zram: patterned text should use LZ4 compression"
    );
    assert!(
        text_cmp.compressed_size() < PAGE_SIZE / 2,
        "zram: expected < 50% compressed size, got {} bytes",
        text_cmp.compressed_size()
    );
    decoded.fill(0);
    decompress_page(&text_cmp, &mut decoded);
    assert_eq!(
        decoded, text_src,
        "zram: patterned text round-trip mismatch"
    );

    // Overlapping short-offset runs + varied literal lengths (15, 19, 270+).
    let mut edge_src = [0u8; PAGE_SIZE];
    for i in 0..300 {
        edge_src[i] = ((i * 37 + 13) & 0xFF) as u8;
    }
    for b in &mut edge_src[300..900] {
        *b = 0x5C;
    }
    for i in 900..1500 {
        edge_src[i] = [b'A', b'B', b'C'][(i - 900) % 3];
    }
    for i in 1500..PAGE_SIZE {
        edge_src[i] = edge_src[(i - 1500) % 600];
    }
    let edge_cmp = compress_page(&edge_src);
    decoded.fill(0);
    decompress_page(&edge_cmp, &mut decoded);
    assert_eq!(
        decoded, edge_src,
        "zram: overlapping match round-trip mismatch"
    );

    // Deterministic xorshift64* incompressible pseudo-random page (integer-only).
    let mut rand_src = [0u8; PAGE_SIZE];
    let mut rng: u64 = 0xD1B5_4A32_D192_ED03;
    for chunk in rand_src.chunks_exact_mut(8) {
        rng ^= rng >> 12;
        rng ^= rng << 25;
        rng ^= rng >> 27;
        let out = rng.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
        chunk.copy_from_slice(&out);
    }
    let rand_cmp = compress_page(&rand_src);
    assert!(
        rand_cmp.compressed_size() <= PAGE_SIZE,
        "zram: incompressible page expanded past 4096 bytes"
    );
    decoded.fill(0);
    decompress_page(&rand_cmp, &mut decoded);
    assert_eq!(
        decoded, rand_src,
        "zram: incompressible page round-trip mismatch"
    );

    // 2. ZramDevice arbitrary 512-byte sector read/write across page boundaries.
    let tmp_zram = ZramDevice::new("zram_test", 16 * PAGE_SIZE as u64);
    let mut multi_sec = [0u8; SECTOR_SIZE * 3];
    for (i, b) in multi_sec.iter_mut().enumerate() {
        *b = ((i * 11 + 7) & 0xFF) as u8;
    }
    // LBA 7..10 straddles page 0 (sector 7) and page 1 (sectors 0, 1).
    tmp_zram
        .write_blocks(7, 3, &multi_sec)
        .expect("zram: cross-page sector write failed");
    let mut readback = [0u8; SECTOR_SIZE * 3];
    tmp_zram
        .read_blocks(7, 3, &mut readback)
        .expect("zram: cross-page sector read failed");
    assert_eq!(readback, multi_sec, "zram: cross-page sector R/W mismatch");
    let tmp_st = tmp_zram.stats();
    assert_eq!(tmp_st.pages_stored, 2);
    assert_eq!(tmp_st.num_reads, 1);
    assert_eq!(tmp_st.num_writes, 1);
    tmp_zram.flush().expect("zram: flush failed");
    drop(tmp_zram);

    // 3. Linux swap subsystem end-to-end test on `/dev/zram0`.
    init();
    let dev = zram0().expect("zram: /dev/zram0 not initialized");
    let zram_before = dev.stats();

    let already_active = proc_swaps().contains("/dev/zram0");
    if !already_active {
        let swap_type =
            swapon_device("zram0", dev.clone(), 100).expect("zram: swapon_device failed");
        assert!(swap_type < MAX_SWAPFILES);
    }

    let (total_kb, free_kb_start) = swap_stats();
    assert!(total_kb >= 4096, "zram: swap total_kb unexpectedly small");
    assert!(free_kb_start >= 16, "zram: insufficient free swap slots");
    let swaps_table = proc_swaps();
    assert!(swaps_table.contains("Filename"));
    assert!(swaps_table.contains("/dev/zram0"));

    // Run 2 iterations: iteration 0 warms slab size classes, iteration 1 asserts exact
    // PMM free frame invariance (zero leaked frames).
    for iter in 0..2 {
        let free_pmm_before = crate::mm::settled_free_frames();
        let src_phys = pmm::alloc(1).expect("zram: PMM alloc src failed");
        let dst_phys = pmm::alloc(1).expect("zram: PMM alloc dst failed");

        // SAFETY: `src_phys` was just exclusively allocated and is mapped in HHDM.
        unsafe {
            core::ptr::copy_nonoverlapping(
                text_src.as_ptr(),
                pmm::phys_to_virt(src_phys) as *mut u8,
                PAGE_SIZE,
            );
        }

        let e_text = swap_out(src_phys).expect("zram: swap_out text page failed");
        assert!(e_text.0 != 0 && e_text.is_valid());

        let (_, free_kb_after_one) = swap_stats();
        assert_eq!(free_kb_after_one + 4, free_kb_start);

        // SAFETY: `dst_phys` is exclusively allocated and mapped in HHDM.
        unsafe {
            core::ptr::write_bytes(pmm::phys_to_virt(dst_phys) as *mut u8, 0xEE, PAGE_SIZE);
        }
        swap_in(e_text, dst_phys).expect("zram: swap_in text page failed");
        let mut verify = [0u8; PAGE_SIZE];
        // SAFETY: `dst_phys` is still live and mapped in HHDM.
        unsafe {
            core::ptr::copy_nonoverlapping(
                pmm::phys_to_virt(dst_phys) as *const u8,
                verify.as_mut_ptr(),
                PAGE_SIZE,
            );
        }
        assert_eq!(
            verify, text_src,
            "zram: swap_out -> swap_in text page mismatch"
        );

        // Also test incompressible random page and zero page through swap_out/swap_in.
        // SAFETY: `src_phys` is exclusively owned.
        unsafe {
            core::ptr::copy_nonoverlapping(
                rand_src.as_ptr(),
                pmm::phys_to_virt(src_phys) as *mut u8,
                PAGE_SIZE,
            );
        }
        let e_rand = swap_out(src_phys).expect("zram: swap_out random page failed");
        swap_in(e_rand, dst_phys).expect("zram: swap_in random page failed");
        // SAFETY: `dst_phys` is exclusively owned.
        unsafe {
            core::ptr::copy_nonoverlapping(
                pmm::phys_to_virt(dst_phys) as *const u8,
                verify.as_mut_ptr(),
                PAGE_SIZE,
            );
        }
        assert_eq!(
            verify, rand_src,
            "zram: swap_out -> swap_in random page mismatch"
        );

        // SAFETY: `src_phys` is exclusively owned.
        unsafe {
            core::ptr::write_bytes(pmm::phys_to_virt(src_phys) as *mut u8, 0, PAGE_SIZE);
        }
        let e_zero = swap_out(src_phys).expect("zram: swap_out zero page failed");
        // SAFETY: `dst_phys` is exclusively owned.
        unsafe {
            core::ptr::write_bytes(pmm::phys_to_virt(dst_phys) as *mut u8, 0xCC, PAGE_SIZE);
        }
        swap_in(e_zero, dst_phys).expect("zram: swap_in zero page failed");
        // SAFETY: `dst_phys` is exclusively owned.
        unsafe {
            core::ptr::copy_nonoverlapping(
                pmm::phys_to_virt(dst_phys) as *const u8,
                verify.as_mut_ptr(),
                PAGE_SIZE,
            );
        }
        assert_eq!(
            verify, zero_src,
            "zram: swap_out -> swap_in zero page mismatch"
        );

        // swapoff must reject busy swap area with EBUSY.
        if !already_active {
            assert_eq!(
                swapoff_name("zram0"),
                Err(VfsError::Busy),
                "zram: swapoff succeeded while swap slots were in use"
            );
        }

        swap_free(e_text);
        swap_free(e_rand);
        swap_free(e_zero);
        assert_eq!(swap_stats().1, free_kb_start);

        pmm::free(src_phys, 1).expect("zram: PMM free src failed");
        pmm::free(dst_phys, 1).expect("zram: PMM free dst failed");
        assert!(pmm::refcount(src_phys).is_err());
        assert!(pmm::refcount(dst_phys).is_err());

        if iter == 1 {
            assert_eq!(
                crate::mm::settled_free_frames(),
                free_pmm_before,
                "zram: PMM frame leak detected in swap self-test"
            );
        }
    }

    if !already_active {
        swapoff_name("zram0").expect("zram: swapoff_name failed");
    }
    assert_eq!(
        dev.stats().compr_data_size,
        zram_before.compr_data_size,
        "zram: compressed storage not reclaimed after swap_free"
    );

    crate::verbose::log(format_args!(
        "block: zram & swap subsystem self-test passed"
    ));
}

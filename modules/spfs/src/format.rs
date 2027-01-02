//! Shared SPFS on-disk primitives. No VFS, allocator, or native-layout types
//! cross this interface; kernel and image tools use the same encoding.

pub const MAGIC: [u8; 8] = *b"SPFS5VOL";
pub const MAJOR: u16 = 1;
pub const MINOR: u16 = 0;
pub const BLOCK_SIZE: usize = 4096;
pub const WINDOW_SHIFT: u32 = 6;
pub const WINDOW_PAGES: usize = 1 << WINDOW_SHIFT;
pub const WINDOW_BYTES: u64 = (BLOCK_SIZE * WINDOW_PAGES) as u64;
pub const MAX_WINDOW_SIZE: usize = WINDOW_HEADER + WINDOW_PAGES * DIRECT_RECORD;
pub const MIN_VOLUME_BLOCKS: u64 = 64;
pub const MAX_VOLUME_BLOCKS: u64 = u64::MAX / BLOCK_SIZE as u64;
pub const NO_BLOCK: u64 = 0;

pub(super) const CRC_AT: usize = BLOCK_SIZE - 4;
pub const JOURNAL_START: u64 = 1;
pub const MAX_JOURNAL_SLOTS: usize = 128;
const ANCHOR_HEADER: usize = 112;
const KNOWN_INCOMPAT: u64 = 0;
const KNOWN_RO_COMPAT: u64 = 0;
const EXCEPTION_MAX: u32 = 8;
const WINDOW_HEADER: usize = 24;
const DIRECT_RECORD: usize = 12;
const EXCEPTION_RECORD: usize = 9;

pub type Block = [u8; BLOCK_SIZE];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Corrupt,
    Unsupported,
    ReadOnly,
    Invalid,
    Io,
    Exhausted,
}

pub(super) fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

pub(super) fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

pub(super) fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

pub(super) fn put16(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn put32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn put64(data: &mut [u8], offset: usize, value: u64) {
    data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1));
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

pub fn checksum(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc = (crc >> 8) ^ CRC_TABLE[((crc as u8) ^ byte) as usize];
    }
    !crc
}

pub fn valid_volume_size(blocks: u64) -> bool {
    (MIN_VOLUME_BLOCKS..=MAX_VOLUME_BLOCKS).contains(&blocks)
}

pub fn journal_slots(blocks: u64) -> u64 {
    (blocks / 128).clamp(4, MAX_JOURNAL_SLOTS as u64)
}

pub(super) const ALLOC_HEADER: usize = 64;
pub(super) const ALLOC_LEAF_BITS: u64 = ((CRC_AT - ALLOC_HEADER) * 8) as u64;
pub(super) const ALLOC_FANOUT: u64 = 128;

pub(super) fn allocator_start(blocks: u64) -> u64 {
    JOURNAL_START + journal_slots(blocks) * 2
}

pub(super) fn allocator_copies(blocks: u64) -> u64 {
    journal_slots(blocks) + 2
}

pub(super) fn allocator_leaves(blocks: u64) -> u64 {
    blocks.div_ceil(ALLOC_LEAF_BITS)
}

pub(super) fn allocator_level(blocks: u64, level: u8) -> Option<(u64, u64)> {
    let mut offset = allocator_start(blocks);
    let mut count = allocator_leaves(blocks);
    for _ in 0..level {
        if count <= 1 {
            return None;
        }
        offset += count * allocator_copies(blocks);
        count = count.div_ceil(ALLOC_FANOUT);
    }
    Some((offset, count))
}

pub(super) fn allocator_root(blocks: u64) -> (u8, u64) {
    let mut level = 0;
    let mut offset = allocator_start(blocks);
    let mut count = allocator_leaves(blocks);
    while count > 1 {
        offset += count * allocator_copies(blocks);
        count = count.div_ceil(ALLOC_FANOUT);
        level += 1;
    }
    (level, offset)
}

pub fn first_object_block(blocks: u64) -> u64 {
    allocator_root(blocks).1 + allocator_copies(blocks)
}

/// Checkpoints, journal and allocator metadata are not object addresses.
pub fn valid_pointer(block: u64, blocks: u64) -> bool {
    (first_object_block(blocks)..blocks.saturating_sub(1)).contains(&block)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Anchor {
    pub blocks: u64,
    pub generation: u64,
    pub uuid: [u8; 16],
    pub compat: u64,
    pub ro_compat: u64,
    pub incompat: u64,
    pub objects: u64,
    pub free_space: u64,
    /// Zero indicates that there are no open-but-unlinked inodes to reclaim.
    pub orphans: u64,
    /// Root of deferred retirements, indexed by the transaction that retired
    /// them. Zero indicates that there are no deferred retirements.
    pub retired: u64,
    /// Both checkpoint slots had reached at least this generation before
    /// any block retired at or before it could be reused.
    pub reclaim_through: u64,
}

impl Anchor {
    pub(super) fn valid(&self, device_blocks: u64) -> bool {
        self.blocks == device_blocks
            && valid_volume_size(device_blocks)
            && self.generation != 0
            && self.reclaim_through <= self.generation
            && self.uuid != [0; 16]
            && valid_pointer(self.objects, self.blocks)
            && (allocator_root(self.blocks).1..first_object_block(self.blocks))
                .contains(&self.free_space)
            && (self.orphans == NO_BLOCK
                || (valid_pointer(self.orphans, self.blocks)
                    && self.orphans != self.objects
                    && self.orphans != self.free_space))
            && (self.retired == NO_BLOCK
                || (valid_pointer(self.retired, self.blocks)
                    && self.retired != self.objects
                    && self.retired != self.free_space
                    && self.retired != self.orphans))
    }

    pub fn check_features(&self, writable: bool) -> Result<(), Error> {
        if self.incompat & !KNOWN_INCOMPAT != 0 {
            return Err(Error::Unsupported);
        }
        if writable && self.ro_compat & !KNOWN_RO_COMPAT != 0 {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    pub(super) fn follows(&self, previous: &Self) -> bool {
        self.blocks == previous.blocks
            && self.uuid == previous.uuid
            && self.compat == previous.compat
            && self.ro_compat == previous.ro_compat
            && self.incompat == previous.incompat
            && Some(self.generation) == previous.generation.checked_add(1)
            && self.reclaim_through >= previous.reclaim_through
            && self.reclaim_through <= previous.generation
    }

    pub fn encode(&self, out: &mut Block) -> Result<(), Error> {
        if !self.valid(self.blocks) {
            return Err(Error::Invalid);
        }
        out.fill(0);
        out[..8].copy_from_slice(&MAGIC);
        put16(out, 8, MAJOR);
        put16(out, 10, MINOR);
        put16(out, 12, ANCHOR_HEADER as u16);
        out[14] = BLOCK_SIZE.trailing_zeros() as u8;
        out[15] = WINDOW_SHIFT as u8;
        put64(out, 16, self.blocks);
        put64(out, 24, self.generation);
        out[32..48].copy_from_slice(&self.uuid);
        put64(out, 48, self.compat);
        put64(out, 56, self.ro_compat);
        put64(out, 64, self.incompat);
        put64(out, 72, self.objects);
        put64(out, 80, self.free_space);
        put64(out, 88, self.orphans);
        put64(out, 96, self.retired);
        put64(out, 104, self.reclaim_through);
        let crc = checksum(&out[..CRC_AT]);
        put32(out, CRC_AT, crc);
        Ok(())
    }

    fn probe(raw: &Block, device_blocks: u64) -> Result<AnchorProbe, Error> {
        if raw[..8] != MAGIC || checksum(&raw[..CRC_AT]) != u32_at(raw, CRC_AT) {
            return Err(Error::Corrupt);
        }
        // Generation, size and UUID belong to the fixed prefix, including
        // future major versions. Never fall back to an older writable volume
        // merely because the newest record has an unknown version.
        let generation = u64_at(raw, 24);
        let uuid = raw[32..48].try_into().unwrap();
        if u64_at(raw, 16) != device_blocks || generation == 0 || uuid == [0; 16] {
            return Ok(AnchorProbe {
                generation,
                uuid,
                anchor: Err(Error::Corrupt),
            });
        }
        if u16_at(raw, 8) != MAJOR {
            return Ok(AnchorProbe {
                generation,
                uuid,
                anchor: Err(Error::Unsupported),
            });
        }
        let header = usize::from(u16_at(raw, 12));
        let recognized = raw[14] == BLOCK_SIZE.trailing_zeros() as u8
            && raw[15] == WINDOW_SHIFT as u8
            && (ANCHOR_HEADER..=CRC_AT).contains(&header);
        if !recognized {
            return Ok(AnchorProbe {
                generation,
                uuid,
                anchor: Err(Error::Unsupported),
            });
        }
        let anchor = Self {
            blocks: device_blocks,
            generation,
            uuid,
            compat: u64_at(raw, 48),
            ro_compat: u64_at(raw, 56),
            incompat: u64_at(raw, 64),
            objects: u64_at(raw, 72),
            free_space: u64_at(raw, 80),
            orphans: u64_at(raw, 88),
            retired: u64_at(raw, 96),
            reclaim_through: u64_at(raw, 104),
        };
        let unused_ok = u16_at(raw, 10) > MINOR
            || (header == ANCHOR_HEADER && raw[header..CRC_AT].iter().all(|&byte| byte == 0));
        let anchor = if anchor.valid(device_blocks) && unused_ok {
            Ok(anchor)
        } else {
            Err(Error::Corrupt)
        };
        Ok(AnchorProbe {
            generation,
            uuid,
            anchor,
        })
    }
}

struct AnchorProbe {
    generation: u64,
    uuid: [u8; 16],
    anchor: Result<Anchor, Error>,
}

/// `(anchor, active slot)`; the other slot is written first on checkpoint. Only a missing/torn record is ignored. A valid checksum on
/// malformed contents instead requires explicit offline recovery.
pub fn select_anchor(
    a: &Block,
    b: &Block,
    blocks: u64,
    writable: bool,
) -> Result<(Anchor, usize), Error> {
    if !valid_volume_size(blocks) {
        return Err(Error::Invalid);
    }
    let (selected, slot) = match (Anchor::probe(a, blocks), Anchor::probe(b, blocks)) {
        (Ok(a_probe), Ok(b_probe)) => {
            if a_probe.uuid != b_probe.uuid || (a_probe.generation == b_probe.generation && a != b)
            {
                return Err(Error::Corrupt);
            }
            if a_probe.generation >= b_probe.generation {
                (a_probe, 0)
            } else {
                (b_probe, 1)
            }
        }
        (Ok(probe), Err(_)) => (probe, 0),
        (Err(_), Ok(probe)) => (probe, 1),
        (Err(_), Err(_)) => return Err(Error::Corrupt),
    };
    let anchor = selected.anchor?;
    anchor.check_features(writable)?;
    Ok((anchor, slot))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageRef {
    pub block: u64,
    pub checksum: u32,
}

impl PageRef {
    const EMPTY: Self = Self {
        block: NO_BLOCK,
        checksum: 0,
    };
}

/// One fixed logical window. The on-disk representation is variable-size,
/// so multiple windows can share a metadata leaf. A zero block is a hole,
/// never an uninitialized promise of space at the base address.
#[derive(Clone, Debug)]
pub struct Window {
    pages: [PageRef; WINDOW_PAGES],
    present: u64,
    base: u64,
}

impl Window {
    pub const fn new() -> Self {
        Self {
            pages: [PageRef::EMPTY; WINDOW_PAGES],
            present: 0,
            base: NO_BLOCK,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.present == 0
    }

    pub fn get(&self, index: usize) -> Option<PageRef> {
        let reference = *self.pages.get(index)?;
        (reference.block != NO_BLOCK).then_some(reference)
    }

    pub fn replace(
        &mut self,
        index: usize,
        replacement: Option<PageRef>,
        blocks: u64,
    ) -> Result<Option<PageRef>, Error> {
        let previous = self.get(index);
        if index >= WINDOW_PAGES {
            return Err(Error::Invalid);
        }
        let flag = 1u64 << index;
        if let Some(reference) = replacement {
            if !valid_pointer(reference.block, blocks) {
                return Err(Error::Invalid);
            }
            if self.base == NO_BLOCK {
                self.base = reference.block.saturating_sub(index as u64);
            }
            self.pages[index] = reference;
            self.present |= flag;
        } else {
            self.pages[index] = PageRef::EMPTY;
            self.present &= !flag;
            if self.is_empty() {
                self.base = NO_BLOCK;
            }
        }
        Ok(previous)
    }

    fn exceptions(&self) -> u64 {
        if self.base == NO_BLOCK {
            return self.present;
        }
        let mut exceptions = 0;
        for index in indices(self.present) {
            if self.base.checked_add(index as u64) != Some(self.pages[index].block) {
                exceptions |= 1u64 << index;
            }
        }
        exceptions
    }

    pub fn encode(&self, output: &mut [u8]) -> Result<usize, Error> {
        if self.is_empty() {
            return Err(Error::Invalid);
        }
        let exceptions = self.exceptions();
        let count = self.present.count_ones() as usize;
        let exception_count = exceptions.count_ones();
        let compact = exception_count <= EXCEPTION_MAX
            && exceptions != self.present
            && count * 4 + exception_count as usize * EXCEPTION_RECORD < count * DIRECT_RECORD;
        let size = WINDOW_HEADER
            + if compact {
                count * 4 + exception_count as usize * EXCEPTION_RECORD
            } else {
                count * DIRECT_RECORD
            };
        let out = output.get_mut(..size).ok_or(Error::Exhausted)?;
        out[..WINDOW_HEADER].fill(0);
        out[0] = u8::from(compact);
        if compact {
            out[1] = exception_count as u8;
        }
        put16(out, 2, size as u16);
        put64(out, 8, self.present);
        let mut offset = WINDOW_HEADER;
        if compact {
            put64(out, 16, self.base);
            for index in indices(self.present) {
                put32(out, offset, self.pages[index].checksum);
                offset += 4;
            }
            for index in indices(exceptions) {
                out[offset] = index as u8;
                put64(out, offset + 1, self.pages[index].block);
                offset += EXCEPTION_RECORD;
            }
        } else {
            for index in indices(self.present) {
                let reference = self.pages[index];
                put64(out, offset, reference.block);
                put32(out, offset + 8, reference.checksum);
                offset += DIRECT_RECORD;
            }
        }
        Ok(offset)
    }

    pub fn decode(input: &[u8], blocks: u64) -> Result<(Self, usize), Error> {
        if input.len() < WINDOW_HEADER || u32_at(input, 4) != 0 {
            return Err(Error::Corrupt);
        }
        let compact = match input[0] {
            0 => false,
            1 => true,
            _ => return Err(Error::Corrupt),
        };
        let count_exceptions = usize::from(input[1]);
        let size = usize::from(u16_at(input, 2));
        let present = u64_at(input, 8);
        let base = u64_at(input, 16);
        let count = present.count_ones() as usize;
        if count == 0
            || size > input.len()
            || if compact {
                count_exceptions >= count
                    || count_exceptions > EXCEPTION_MAX as usize
                    || base == NO_BLOCK
                    || size != WINDOW_HEADER + count * 4 + count_exceptions * EXCEPTION_RECORD
            } else {
                count_exceptions != 0
                    || base != NO_BLOCK
                    || size != WINDOW_HEADER + count * DIRECT_RECORD
            }
        {
            return Err(Error::Corrupt);
        }
        let mut out = Self {
            present,
            base,
            ..Self::new()
        };
        let mut offset = WINDOW_HEADER;
        for index in indices(present) {
            out.pages[index] = if compact {
                let block = base.checked_add(index as u64).ok_or(Error::Corrupt)?;
                let checksum = u32_at(input, offset);
                offset += 4;
                PageRef { block, checksum }
            } else {
                let block = u64_at(input, offset);
                let checksum = u32_at(input, offset + 8);
                offset += DIRECT_RECORD;
                PageRef { block, checksum }
            };
        }
        let mut last_exception = None;
        for _ in 0..count_exceptions {
            let index = usize::from(input[offset]);
            if index >= WINDOW_PAGES
                || present & (1 << index) == 0
                || last_exception.is_some_and(|last| index <= last)
            {
                return Err(Error::Corrupt);
            }
            let block = u64_at(input, offset + 1);
            if block == out.pages[index].block {
                return Err(Error::Corrupt);
            }
            out.pages[index].block = block;
            last_exception = Some(index);
            offset += EXCEPTION_RECORD;
        }
        for index in indices(present) {
            if !valid_pointer(out.pages[index].block, blocks) {
                return Err(Error::Corrupt);
            }
        }
        // Give a direct window a candidate for future compaction without
        // moving data. We do not scan for the most frequent base on lookup.
        if !compact {
            let i = present.trailing_zeros() as usize;
            out.base = out.pages[i].block.saturating_sub(i as u64);
        }
        Ok((out, offset))
    }
}

fn indices(mut bits: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let index = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        Some(index)
    })
}

/// Returns the fixed window number and page index for an aligned file offset.
pub fn split_page(page: u64) -> (u64, usize) {
    (
        page >> WINDOW_SHIFT,
        (page & (WINDOW_PAGES as u64 - 1)) as usize,
    )
}

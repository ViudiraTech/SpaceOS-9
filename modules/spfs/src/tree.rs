//! Sparse, copy-on-write radix nodes used by the fixed-window index.

use alloc::vec;

use super::format::{self, BLOCK_SIZE, Block, Error, MAX_WINDOW_SIZE, NO_BLOCK, Window};

const MAGIC: &[u8; 8] = b"SPFS5MAP";
const CRC_AT: usize = BLOCK_SIZE - 4;
const HEADER: usize = 32;
const RADIX_BITS: u32 = 8;
const RADIX_SIZE: usize = 1 << RADIX_BITS;
// Four direct windows, each entirely fragmented, fit in one disk block.
const LEAF_BITS: u32 = 2;
const LEAF_SIZE: usize = 1 << LEAF_BITS;
const INDEX_BITS: u32 = u64::BITS - format::WINDOW_BYTES.trailing_zeros();
const MAX_INDEX: u64 = (1 << INDEX_BITS) - 1;
const LEVELS: u8 = (INDEX_BITS - LEAF_BITS).div_ceil(RADIX_BITS) as u8;
const _: () = assert!(HEADER + LEAF_SIZE * MAX_WINDOW_SIZE <= CRC_AT);
const _: () = assert!(HEADER + RADIX_SIZE * 8 <= CRC_AT);

/// Backing store for a single transaction. New objects must not be allocated
/// from blocks reachable through either retained commit generation. Retire
/// queues an old object for reclamation; it must not make the block reusable
/// before the roots that reference it have been replaced durably.
pub trait Store {
    fn blocks(&self) -> u64;
    fn read(&self, address: u64, into: &mut Block) -> Result<(), Error>;
    fn read_run(&self, address: u64, into: &mut [u8]) -> Result<(), Error> {
        for (i, block) in into.chunks_exact_mut(BLOCK_SIZE).enumerate() {
            self.read(address + i as u64, block.try_into().unwrap())?;
        }
        Ok(())
    }
    fn allocate(&mut self, data: &Block) -> Result<u64, Error>;
    fn allocate_pages(&mut self, pages: &[&Block], blocks: &mut [u64]) -> Result<(), Error> {
        for (page, block) in pages.iter().zip(blocks) {
            *block = self.allocate(page)?;
        }
        Ok(())
    }
    fn retire(&mut self, address: u64) -> Result<(), Error>;
}

fn get64(raw: &Block, at: usize) -> u64 {
    u64::from_le_bytes(raw[at..at + 8].try_into().unwrap())
}

fn put64(raw: &mut Block, at: usize, value: u64) {
    raw[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn level_bits(level: u8) -> u32 {
    if level == 0 {
        LEAF_BITS
    } else {
        LEAF_BITS + (u32::from(level) - 1) * RADIX_BITS
    }
}

fn slot(index: u64, level: u8) -> usize {
    let (shift, mask) = if level == 0 {
        (0, LEAF_SIZE - 1)
    } else {
        (level_bits(level), RADIX_SIZE - 1)
    };
    ((index >> shift) as usize) & mask
}

fn prefix(index: u64, level: u8) -> u64 {
    let covered = if level == 0 {
        LEAF_BITS
    } else {
        level_bits(level) + RADIX_BITS
    };
    index.checked_shr(covered).unwrap_or(0)
}

#[derive(Clone, Copy)]
pub struct Tree {
    pub root: u64,
    pub depth: u8,
    /// Bind an index to its owning inode. Inode numbers are never reused.
    pub owner: u64,
}

impl Tree {
    pub const fn new(owner: u64) -> Self {
        Self {
            root: NO_BLOCK,
            depth: 0,
            owner,
        }
    }

    pub(super) fn valid(self, blocks: u64) -> bool {
        self.owner != 0
            && self.depth <= LEVELS
            && if self.root == NO_BLOCK {
                self.depth == 0
            } else {
                format::valid_pointer(self.root, blocks)
            }
    }

    pub fn get(
        self,
        store: &impl Store,
        index: u64,
        scratch: &mut Block,
    ) -> Result<Option<Window>, Error> {
        if !self.valid(store.blocks()) {
            return Err(Error::Corrupt);
        }
        if index > MAX_INDEX {
            return Err(Error::Invalid);
        }
        if self.root == NO_BLOCK || prefix(index, self.depth) != 0 {
            return Ok(None);
        }
        let mut block = self.root;
        for level in (1..=self.depth).rev() {
            self.read_branch(store, block, level, prefix(index, level), scratch)?;
            block = get64(scratch, HEADER + slot(index, level) * 8);
            if block == NO_BLOCK {
                return Ok(None);
            }
        }
        self.read_node(store, block, 0, prefix(index, 0), scratch)?;
        Self::window(scratch, slot(index, 0), store.blocks())
    }

    /// Visit allocated windows in logical order, starting at `first`. Skip
    /// absent subtrees, so walking a very sparse file does not scan its holes.
    /// The callback may return `false` to stop after the current window.
    pub fn visit_from(
        self,
        store: &impl Store,
        first: u64,
        scratch: &mut Block,
        visit: impl FnMut(u64, &Window) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        self.walk(store, first, scratch, |_| Ok(()), visit)
    }

    pub fn walk(
        self,
        store: &impl Store,
        first: u64,
        scratch: &mut Block,
        mut node_visit: impl FnMut(u64) -> Result<(), Error>,
        mut visit: impl FnMut(u64, &Window) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        if !self.valid(store.blocks()) {
            return Err(Error::Corrupt);
        }
        if first > MAX_INDEX || self.root == NO_BLOCK || prefix(first, self.depth) != 0 {
            return Ok(());
        }

        // One reusable page per active branch on the heap. Loading each
        // branch once avoids re-reading it for every child during truncate.
        let mut links = vec![NO_BLOCK; usize::from(self.depth) * RADIX_SIZE];
        let mut cursors = [0; LEVELS as usize];
        let mut starts = [0; LEVELS as usize];
        let mut level = self.depth;
        let mut node = self.root;
        let mut start = 0;
        loop {
            node_visit(node)?;
            if level == 0 {
                self.read_node(store, node, 0, prefix(start, 0), scratch)?;
                for id in 0..LEAF_SIZE {
                    let index = start + id as u64;
                    if index >= first
                        && let Some(window) = Self::window(scratch, id, store.blocks())?
                        && !visit(index, &window)?
                    {
                        return Ok(());
                    }
                }
            } else {
                let height = usize::from(level) - 1;
                self.read_branch(store, node, level, prefix(start, level), scratch)?;
                for id in 0..RADIX_SIZE {
                    links[height * RADIX_SIZE + id] = get64(scratch, HEADER + id * 8);
                }
                starts[height] = start;
                cursors[height] = if first > start { slot(first, level) } else { 0 };
            }

            // Select the next nonempty child, ascending past exhausted paths.
            level = level.max(1);
            loop {
                if level > self.depth {
                    return Ok(());
                }
                let height = usize::from(level) - 1;
                let row = &links[height * RADIX_SIZE..(height + 1) * RADIX_SIZE];
                let cursor = &mut cursors[height];
                if let Some(offset) = row[*cursor..].iter().position(|&child| child != NO_BLOCK) {
                    let id = *cursor + offset;
                    *cursor = id + 1;
                    node = row[id];
                    start = starts[height] + ((id as u64) << level_bits(level));
                    level -= 1;
                    break;
                }
                level += 1;
            }
        }
    }

    /// Replace exactly one window. The caller owns transaction rollback: it
    /// must discard all new blocks and retire requests if this returns an error.
    /// An unchanged or absent window is not written a second time.
    pub fn set(
        &mut self,
        store: &mut impl Store,
        index: u64,
        window: Option<&Window>,
        scratch: &mut Block,
        updated: &mut Block,
    ) -> Result<(), Error> {
        if index > MAX_INDEX || !self.valid(store.blocks()) || window.is_some_and(Window::is_empty)
        {
            return Err(Error::Invalid);
        }
        if window.is_none() && (self.root == NO_BLOCK || prefix(index, self.depth) != 0) {
            return Ok(());
        }
        let mut root = self.root;
        let mut depth = self.depth;
        if root == NO_BLOCK {
            while prefix(index, depth) != 0 {
                depth += 1;
            }
        } else {
            while prefix(index, depth) != 0 {
                depth += 1;
                let mut links = [NO_BLOCK; RADIX_SIZE];
                links[0] = root;
                root = self.write_branch(store, depth, 0, &links, updated)?;
            }
        }

        // Keep ancestor links off the kernel stack. A leaf-only update
        // allocates no path buffer, and deeper updates reuse the same I/O page.
        let mut ancestors = [NO_BLOCK; LEVELS as usize];
        let mut path = vec![NO_BLOCK; usize::from(depth) * RADIX_SIZE];
        let mut block = root;
        for level in (1..=depth).rev() {
            if block == NO_BLOCK {
                break;
            }
            let height = usize::from(level) - 1;
            ancestors[height] = block;
            self.read_branch(store, block, level, prefix(index, level), scratch)?;
            let links = &mut path[height * RADIX_SIZE..(height + 1) * RADIX_SIZE];
            for (id, link) in links.iter_mut().enumerate() {
                *link = get64(scratch, HEADER + id * 8);
            }
            block = links[slot(index, level)];
        }
        if block != NO_BLOCK {
            self.read_node(store, block, 0, prefix(index, 0), scratch)?;
        }
        let leaf_slot = slot(index, 0);
        let old = if block == NO_BLOCK {
            None
        } else {
            Self::record(scratch, leaf_slot)?
        };
        if old.is_none() && window.is_none() {
            return Ok(());
        }
        self.header(updated, 0, prefix(index, 0));
        let mut at = HEADER;
        for id in 0..LEAF_SIZE {
            let before = at;
            if id == leaf_slot {
                if let Some(window) = window {
                    at += window.encode(&mut updated[at..CRC_AT])?;
                }
            } else if block != NO_BLOCK
                && let Some(record) = Self::record(scratch, id)?
            {
                let end = at + record.len();
                if end > CRC_AT {
                    return Err(Error::Corrupt);
                }
                updated[at..end].copy_from_slice(record);
                at = end;
            }
            if at != before {
                updated[10] |= 1 << id;
            }
        }
        if block != NO_BLOCK && *scratch == *Self::sealed(updated) {
            return Ok(());
        }
        let mut next = if at == HEADER {
            NO_BLOCK
        } else {
            store.allocate(Self::sealed(updated))?
        };
        if block != NO_BLOCK {
            store.retire(block)?;
        }
        for level in 1..=depth {
            let height = usize::from(level) - 1;
            let links = &mut path[height * RADIX_SIZE..(height + 1) * RADIX_SIZE];
            links[slot(index, level)] = next;
            next = if links.iter().all(|&link| link == NO_BLOCK) {
                NO_BLOCK
            } else {
                self.write_branch(store, level, prefix(index, level), links, updated)?
            };
            if ancestors[height] != NO_BLOCK {
                store.retire(ancestors[height])?;
            }
        }
        while depth > 0 && next != NO_BLOCK {
            self.read_branch(store, next, depth, 0, scratch)?;
            let first = get64(scratch, HEADER);
            if first == NO_BLOCK
                || scratch[HEADER + 8..HEADER + RADIX_SIZE * 8]
                    .iter()
                    .any(|&byte| byte != 0)
            {
                break;
            }
            store.retire(next)?;
            next = first;
            depth -= 1;
        }
        self.root = next;
        self.depth = if next == NO_BLOCK { 0 } else { depth };
        Ok(())
    }

    fn window(raw: &Block, slot: usize, blocks: u64) -> Result<Option<Window>, Error> {
        let Some(record) = Self::record(raw, slot)? else {
            return Ok(None);
        };
        let (window, consumed) = Window::decode(record, blocks)?;
        if consumed != record.len() || window.is_empty() {
            return Err(Error::Corrupt);
        }
        Ok(Some(window))
    }

    fn record(raw: &Block, slot: usize) -> Result<Option<&[u8]>, Error> {
        let mut at = HEADER;
        let mut record = None;
        let bitmap = raw[10];
        if bitmap == 0 || bitmap >> LEAF_SIZE != 0 {
            return Err(Error::Corrupt);
        }
        for id in 0..LEAF_SIZE {
            if bitmap & (1 << id) == 0 {
                continue;
            }
            if at + 4 > CRC_AT {
                return Err(Error::Corrupt);
            }
            let len = usize::from(u16::from_le_bytes([raw[at + 2], raw[at + 3]]));
            if len < 24 || len > MAX_WINDOW_SIZE || at + len > CRC_AT {
                return Err(Error::Corrupt);
            }
            if slot == id {
                record = Some(&raw[at..at + len]);
            }
            at += len;
        }
        if raw[at..CRC_AT].iter().any(|&byte| byte != 0) {
            return Err(Error::Corrupt);
        }
        Ok(record)
    }

    fn read_node(
        self,
        store: &impl Store,
        block: u64,
        level: u8,
        prefix: u64,
        out: &mut Block,
    ) -> Result<(), Error> {
        if !format::valid_pointer(block, store.blocks()) {
            return Err(Error::Corrupt);
        }
        store.read(block, out)?;
        if &out[..8] != MAGIC
            || out[8] != level
            || get64(out, 16) != self.owner
            || get64(out, 24) != prefix
            || out[9] != 0
            || out[11..16] != [0; 5]
            || format::checksum(&out[..CRC_AT]).to_le_bytes() != out[CRC_AT..]
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn read_branch(
        self,
        store: &impl Store,
        block: u64,
        level: u8,
        prefix: u64,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        self.read_node(store, block, level, prefix, scratch)?;
        if scratch[10] != 0
            || scratch[HEADER + RADIX_SIZE * 8..CRC_AT]
                .iter()
                .any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        let last = slot(MAX_INDEX, level);
        let mut found = false;
        for id in 0..RADIX_SIZE {
            let link = get64(scratch, HEADER + id * 8);
            if link != NO_BLOCK {
                if id > last || !format::valid_pointer(link, store.blocks()) || link == block {
                    return Err(Error::Corrupt);
                }
                found = true;
            }
        }
        if !found {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn header(self, out: &mut Block, level: u8, prefix: u64) {
        out.fill(0);
        out[..8].copy_from_slice(MAGIC);
        out[8] = level;
        put64(out, 16, self.owner);
        put64(out, 24, prefix);
    }

    fn sealed(out: &mut Block) -> &Block {
        let checksum = format::checksum(&out[..CRC_AT]);
        out[CRC_AT..].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    fn write_branch(
        self,
        store: &mut impl Store,
        level: u8,
        prefix: u64,
        links: &[u64],
        out: &mut Block,
    ) -> Result<u64, Error> {
        self.header(out, level, prefix);
        for (index, &link) in links.iter().enumerate() {
            put64(out, HEADER + index * 8, link);
        }
        store.allocate(Self::sealed(out))
    }
}

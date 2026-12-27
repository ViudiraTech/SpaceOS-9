/*
 *
 *       src/vfs/quota/tree.rs
 *       Quota files of the formats vfsv0 and vfsv1
 *
 *       2026/12/27 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! A quota file is a radix tree over the ID, four levels of 256 block numbers,
//! whose leaves hold the usage and the limits of a few IDs each. By Linux
//! `fs/quota/quota_tree.c` and `quota_v2.c`.

use alloc::{vec, vec::Vec};

/// Blocks of the tree, whatever those of the filesystem are.
const BLOCK: usize = 1 << BLOCK_BITS;
const BLOCK_BITS: u32 = 10;
/// The root; block 0 holds the file header.
const ROOT: u32 = 1;
const DEPTH: usize = 4;
const FANOUT: usize = BLOCK / 4;
/// `struct qt_disk_dqdbheader`: next and previous leaf with room, and the
/// number of entries in use.
const LEAF_HEADER: usize = 16;
const INFO_OFFSET: u64 = 8;
const MAGIC: [u32; 3] = [0xd9c0_1f11, 0xd9c0_1927, 0xd9c0_3f14];

/// The file contradicts itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corrupt(pub &'static str);

/// Where the quota file is stored.
pub trait Storage {
    type Error: From<Corrupt>;
    fn size(&mut self) -> Result<u64, Self::Error>;
    /// Holes, and what is past the end, read as zeros.
    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Self::Error>;
    /// Never crosses a multiple of 1 KiB.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), Self::Error>;
}

/// What one ID uses and may use, with space in bytes. Limits of 0 are none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub space: u64,
    pub space_soft: u64,
    pub space_hard: u64,
    /// When the soft limit turns into a hard one, in seconds, or 0.
    pub space_time: i64,
    pub inodes: u64,
    pub inode_soft: u64,
    pub inode_hard: u64,
    pub inode_time: i64,
}

impl Usage {
    /// Linux `DQ_FAKE`: an entry only for its usage.
    pub fn unlimited(&self) -> bool {
        [
            self.space_soft,
            self.space_hard,
            self.inode_soft,
            self.inode_hard,
        ] == [0; 4]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// vfsv0, `struct v2r0_disk_dqblk`.
    V0,
    /// vfsv1, `struct v2r1_disk_dqblk`.
    V1,
}

fn get32(raw: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(raw[at..at + 4].try_into().unwrap())
}

fn get64(raw: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(raw[at..at + 8].try_into().unwrap())
}

fn put32(raw: &mut [u8], at: usize, value: u32) {
    raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(raw: &mut [u8], at: usize, value: u64) {
    raw[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn unused(entry: &[u8]) -> bool {
    entry.iter().all(|&byte| byte == 0)
}

impl Format {
    fn entry_size(self) -> usize {
        match self {
            Self::V0 => 48,
            Self::V1 => 72,
        }
    }

    fn per_leaf(self) -> usize {
        (BLOCK - LEAF_HEADER) / self.entry_size()
    }

    /// The largest limits on space and inodes that the format can store.
    pub fn maximum(self) -> (u64, u64) {
        match self {
            Self::V0 => (u64::from(u32::MAX) << BLOCK_BITS, u64::from(u32::MAX)),
            Self::V1 => (i64::MAX as u64, i64::MAX as u64),
        }
    }

    fn encode(self, id: u32, usage: &Usage) -> Vec<u8> {
        let mut raw = vec![0u8; self.entry_size()];
        let limits = [
            usage.inode_hard,
            usage.inode_soft,
            usage.inodes,
            usage.space_hard.div_ceil(BLOCK as u64),
            usage.space_soft.div_ceil(BLOCK as u64),
        ];
        let rest = [
            usage.space,
            usage.space_time as u64,
            usage.inode_time as u64,
        ];
        put32(&mut raw, 0, id);
        let mut at = match self {
            Self::V0 => 4,
            Self::V1 => 8,
        };
        for limit in limits {
            match self {
                Self::V0 => put32(&mut raw, at, limit as u32),
                Self::V1 => put64(&mut raw, at, limit),
            }
            at += if self == Self::V0 { 4 } else { 8 };
        }
        for value in rest {
            put64(&mut raw, at, value);
            at += 8;
        }
        // All zeros mean a free entry, so that of ID 0 needs a mark.
        if unused(&raw) {
            put64(&mut raw, at - 8, 1);
        }
        raw
    }

    fn decode(self, raw: &[u8]) -> Usage {
        let word = |index: usize| match self {
            Self::V0 => u64::from(get32(raw, 4 + index * 4)),
            Self::V1 => get64(raw, 8 + index * 8),
        };
        let rest = raw.len() - 24;
        let mut usage = Usage {
            inode_hard: word(0),
            inode_soft: word(1),
            inodes: word(2),
            space_hard: word(3) << BLOCK_BITS,
            space_soft: word(4) << BLOCK_BITS,
            space: get64(raw, rest),
            space_time: get64(raw, rest + 8) as i64,
            inode_time: get64(raw, rest + 16) as i64,
        };
        if usage.inode_time == 1 && unused(&raw[..rest + 16]) {
            usage.inode_time = 0;
        }
        usage
    }
}

/// An open quota file.
#[derive(Clone, Debug)]
pub struct Tree {
    pub format: Format,
    /// Seconds from exceeding a soft limit until it is enforced.
    pub space_grace: u32,
    pub inode_grace: u32,
    blocks: u32,
    /// Heads of the lists of unused blocks, and of leaves with room.
    free_block: u32,
    free_leaf: u32,
    /// `write_info` has something to do.
    pub changed: bool,
}

fn slot(id: u32, depth: usize) -> usize {
    (id >> (8 * (DEPTH - 1 - depth))) as usize % FANOUT
}

type Path = [u32; DEPTH + 1];

impl Tree {
    /// Read the header of a quota file for users (0), groups (1) or projects
    /// (2). `None` if it is not one, or of the other format.
    pub fn open<S: Storage>(
        file: &mut S,
        kind: usize,
        format: Format,
    ) -> Result<Option<Self>, S::Error> {
        let mut raw = [0u8; 32];
        file.read(0, &mut raw)?;
        let version = match format {
            Format::V0 => 0,
            Format::V1 => 1,
        };
        if get32(&raw, 0) != MAGIC[kind] || get32(&raw, 4) != version {
            return Ok(None);
        }
        let tree = Self {
            format,
            space_grace: get32(&raw, 8),
            inode_grace: get32(&raw, 12),
            blocks: get32(&raw, 20),
            free_block: get32(&raw, 24),
            free_leaf: get32(&raw, 28),
            changed: false,
        };
        if u64::from(tree.blocks) << BLOCK_BITS > file.size()? {
            return Err(Corrupt("more blocks than the file has").into());
        }
        for head in [tree.free_block, tree.free_leaf] {
            if head != 0 && (head <= ROOT || head >= tree.blocks) {
                return Err(Corrupt("a list starts outside of the file").into());
            }
        }
        Ok(Some(tree))
    }

    pub fn write_info<S: Storage>(&mut self, file: &mut S) -> Result<(), S::Error> {
        let mut raw = [0u8; 24];
        let words = [
            self.space_grace,
            self.inode_grace,
            0,
            self.blocks,
            self.free_block,
            self.free_leaf,
        ];
        for (index, word) in words.into_iter().enumerate() {
            put32(&mut raw, index * 4, word);
        }
        file.write(INFO_OFFSET, &raw)?;
        self.changed = false;
        Ok(())
    }

    fn load<S: Storage>(&self, file: &mut S, block: u32) -> Result<Vec<u8>, S::Error> {
        let mut raw = vec![0u8; BLOCK];
        file.read(u64::from(block) << BLOCK_BITS, &mut raw)?;
        Ok(raw)
    }

    fn load_leaf<S: Storage>(&self, file: &mut S, block: u32) -> Result<Vec<u8>, S::Error> {
        let raw = self.load(file, block)?;
        if get32(&raw, 0) >= self.blocks
            || get32(&raw, 4) >= self.blocks
            || Self::entries(&raw) > self.format.per_leaf()
        {
            return Err(Corrupt("a leaf has a bad header").into());
        }
        Ok(raw)
    }

    fn store<S: Storage>(&self, file: &mut S, block: u32, raw: &[u8]) -> Result<(), S::Error> {
        file.write(u64::from(block) << BLOCK_BITS, raw)
    }

    fn entries(leaf: &[u8]) -> usize {
        usize::from(u16::from_le_bytes([leaf[8], leaf[9]]))
    }

    fn set_entries(leaf: &mut [u8], count: usize) {
        leaf[8..10].copy_from_slice(&(count as u16).to_le_bytes());
    }

    fn entry_offset(&self, index: usize) -> usize {
        LEAF_HEADER + index * self.format.entry_size()
    }

    fn entry<'a>(&self, leaf: &'a [u8], index: usize) -> &'a [u8] {
        &leaf[self.entry_offset(index)..][..self.format.entry_size()]
    }

    /// The child for `id` of a node at the end of `path`, or 0.
    fn child(&self, node: &[u8], id: u32, path: &[u32]) -> Result<u32, Corrupt> {
        let child = get32(node, slot(id, path.len() - 1) * 4);
        if child >= self.blocks || (child != 0 && (child <= ROOT || path.contains(&child))) {
            return Err(Corrupt("a node leads to a bad block"));
        }
        Ok(child)
    }

    /// `get_free_dqblk`
    fn take_block<S: Storage>(&mut self, file: &mut S) -> Result<u32, S::Error> {
        let block = if self.free_block != 0 {
            let block = self.free_block;
            self.free_block = get32(&self.load_leaf(file, block)?, 0);
            block
        } else {
            // Make sure that there is space for it.
            self.store(file, self.blocks, &[0; BLOCK])?;
            self.blocks += 1;
            self.blocks - 1
        };
        self.changed = true;
        Ok(block)
    }

    /// `put_free_dqblk`
    fn give_block<S: Storage>(&mut self, file: &mut S, block: u32) -> Result<(), S::Error> {
        let mut raw = [0u8; BLOCK];
        put32(&mut raw, 0, self.free_block);
        self.store(file, block, &raw)?;
        self.free_block = block;
        self.changed = true;
        Ok(())
    }

    /// `remove_free_dqentry`: take a leaf off the list of those with room.
    fn unlist<S: Storage>(
        &mut self,
        file: &mut S,
        leaf: &mut [u8],
        block: u32,
    ) -> Result<(), S::Error> {
        let (next, previous) = (get32(leaf, 0), get32(leaf, 4));
        if next != 0 {
            let mut other = self.load(file, next)?;
            put32(&mut other, 4, previous);
            self.store(file, next, &other)?;
        }
        if previous != 0 {
            let mut other = self.load(file, previous)?;
            put32(&mut other, 0, next);
            self.store(file, previous, &other)?;
        } else {
            self.free_leaf = next;
            self.changed = true;
        }
        leaf[..8].fill(0);
        self.store(file, block, leaf)
    }

    /// `insert_free_dqentry`: put it back at the head.
    fn list<S: Storage>(
        &mut self,
        file: &mut S,
        leaf: &mut [u8],
        block: u32,
    ) -> Result<(), S::Error> {
        put32(leaf, 0, self.free_leaf);
        put32(leaf, 4, 0);
        self.store(file, block, leaf)?;
        if self.free_leaf != 0 {
            let mut other = self.load(file, self.free_leaf)?;
            put32(&mut other, 4, block);
            self.store(file, self.free_leaf, &other)?;
        }
        self.free_leaf = block;
        self.changed = true;
        Ok(())
    }

    /// Where the entry of `id` is in the file.
    pub fn find<S: Storage>(&self, file: &mut S, id: u32) -> Result<Option<u64>, S::Error> {
        let mut path = [ROOT; DEPTH + 1];
        for depth in 0..DEPTH {
            let node = self.load(file, path[depth])?;
            path[depth + 1] = self.child(&node, id, &path[..=depth])?;
            if path[depth + 1] == 0 {
                return Ok(None);
            }
        }
        let leaf = self.load(file, path[DEPTH])?;
        (0..self.format.per_leaf())
            .find(|&index| {
                let entry = self.entry(&leaf, index);
                !unused(entry) && get32(entry, 0) == id
            })
            .map(|index| {
                Some((u64::from(path[DEPTH]) << BLOCK_BITS) + self.entry_offset(index) as u64)
            })
            .ok_or_else(|| Corrupt("an ID leads to a leaf without it").into())
    }

    pub fn read<S: Storage>(&self, file: &mut S, offset: u64) -> Result<Usage, S::Error> {
        let mut raw = vec![0u8; self.format.entry_size()];
        file.read(offset, &mut raw)?;
        Ok(self.format.decode(&raw))
    }

    pub fn write<S: Storage>(
        &self,
        file: &mut S,
        offset: u64,
        id: u32,
        usage: &Usage,
    ) -> Result<(), S::Error> {
        file.write(offset, &self.format.encode(id, usage))
    }

    /// Add an entry for an ID that has none, and return where it is.
    pub fn insert<S: Storage>(
        &mut self,
        file: &mut S,
        id: u32,
        usage: &Usage,
    ) -> Result<u64, S::Error> {
        if self.blocks <= ROOT {
            return Err(Corrupt("there is no root").into());
        }
        let mut path = [0; DEPTH + 1];
        path[0] = ROOT;
        let offset = self.insert_below(file, id, &mut path, 0)?;
        self.write(file, offset, id, usage)?;
        Ok(offset)
    }

    /// `do_insert_tree`
    fn insert_below<S: Storage>(
        &mut self,
        file: &mut S,
        id: u32,
        path: &mut Path,
        depth: usize,
    ) -> Result<u64, S::Error> {
        let fresh = path[depth] == 0;
        let mut node = if fresh {
            let block = self.take_block(file)?;
            if path[..depth].contains(&block) {
                return Err(Corrupt("a block is both free and used").into());
            }
            path[depth] = block;
            vec![0u8; BLOCK]
        } else {
            self.load(file, path[depth])?
        };
        let child = self.child(&node, id, &path[..=depth])?;
        path[depth + 1] = child;
        let result = if depth + 1 < DEPTH {
            self.insert_below(file, id, path, depth + 1)
        } else if child != 0 {
            Err(Corrupt("an entry exists already").into())
        } else {
            self.place(file).map(|(leaf, offset)| {
                path[DEPTH] = leaf;
                offset
            })
        };
        match result {
            Ok(offset) => {
                if child == 0 {
                    put32(&mut node, slot(id, depth) * 4, path[depth + 1]);
                    self.store(file, path[depth], &node)?;
                }
                Ok(offset)
            }
            Err(error) => {
                if fresh {
                    let _ = self.give_block(file, path[depth]);
                }
                Err(error)
            }
        }
    }

    /// `find_free_dqentry`: claim an entry in a leaf with room.
    fn place<S: Storage>(&mut self, file: &mut S) -> Result<(u32, u64), S::Error> {
        let (block, mut leaf) = if self.free_leaf != 0 {
            (self.free_leaf, self.load_leaf(file, self.free_leaf)?)
        } else {
            let block = self.take_block(file)?;
            self.free_leaf = block;
            (block, vec![0u8; BLOCK])
        };
        let count = Self::entries(&leaf);
        let index = (0..self.format.per_leaf())
            .find(|&index| unused(self.entry(&leaf, index)))
            .ok_or(Corrupt("a leaf with room is full"))?;
        if count + 1 >= self.format.per_leaf() {
            self.unlist(file, &mut leaf, block)?;
        }
        Self::set_entries(&mut leaf, count + 1);
        self.store(file, block, &leaf)?;
        let offset = (u64::from(block) << BLOCK_BITS) + self.entry_offset(index) as u64;
        Ok((block, offset))
    }

    /// Remove the entry of `id`, which is at `offset`.
    pub fn remove<S: Storage>(
        &mut self,
        file: &mut S,
        id: u32,
        offset: u64,
    ) -> Result<(), S::Error> {
        let mut path = [0; DEPTH + 1];
        path[0] = ROOT;
        self.remove_below(file, id, offset, &mut path, 0)
    }

    /// `remove_tree`. Leaves 0 in `path` for a block that is gone.
    fn remove_below<S: Storage>(
        &mut self,
        file: &mut S,
        id: u32,
        offset: u64,
        path: &mut Path,
        depth: usize,
    ) -> Result<(), S::Error> {
        let mut node = self.load(file, path[depth])?;
        let child = self.child(&node, id, &path[..=depth])?;
        if child == 0 {
            return Err(Corrupt("an entry is not in the tree").into());
        }
        if depth + 1 < DEPTH {
            path[depth + 1] = child;
            self.remove_below(file, id, offset, path, depth + 1)?;
        } else {
            // One ID leads to a leaf through one reference, which goes.
            self.vacate(file, child, offset)?;
            path[depth + 1] = 0;
        }
        if path[depth + 1] == 0 {
            put32(&mut node, slot(id, depth) * 4, 0);
            if path[depth] != ROOT && unused(&node) {
                self.give_block(file, path[depth])?;
                path[depth] = 0;
            } else {
                self.store(file, path[depth], &node)?;
            }
        }
        Ok(())
    }

    /// `free_dqentry`
    fn vacate<S: Storage>(
        &mut self,
        file: &mut S,
        block: u32,
        offset: u64,
    ) -> Result<(), S::Error> {
        let within = (offset % BLOCK as u64) as usize;
        let mut leaf = self.load_leaf(file, block)?;
        let count = Self::entries(&leaf);
        if offset >> BLOCK_BITS != u64::from(block) || count == 0 {
            return Err(Corrupt("an entry is in another leaf").into());
        }
        Self::set_entries(&mut leaf, count - 1);
        leaf[within..within + self.format.entry_size()].fill(0);
        if count == 1 {
            self.unlist(file, &mut leaf, block)?;
            self.give_block(file, block)
        } else if count == self.format.per_leaf() {
            self.list(file, &mut leaf, block)
        } else {
            self.store(file, block, &leaf)
        }
    }

    /// The first ID from `id` on that has an entry.
    pub fn next<S: Storage>(&self, file: &mut S, id: u32) -> Result<Option<u32>, S::Error> {
        let mut path = [0; DEPTH];
        path[0] = ROOT;
        self.next_below(file, id, &mut path, 0)
    }

    fn next_below<S: Storage>(
        &self,
        file: &mut S,
        id: u32,
        path: &mut [u32; DEPTH],
        depth: usize,
    ) -> Result<Option<u32>, S::Error> {
        let span = 1u64 << (8 * (DEPTH - 1 - depth));
        let node = self.load(file, path[depth])?;
        let mut id = u64::from(id);
        for _ in slot(id as u32, depth)..FANOUT {
            let child = self.child(&node, id as u32, &path[..=depth])?;
            if child != 0 {
                if depth + 1 == DEPTH {
                    return Ok(Some(id as u32));
                }
                path[depth + 1] = child;
                let found = self.next_below(file, id as u32, path, depth + 1)?;
                if found.is_some() {
                    return Ok(found);
                }
            }
            id = (id / span + 1) * span;
        }
        Ok(None)
    }
}

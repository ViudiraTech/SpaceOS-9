//! Sparse CoW free-space bitmap. Every logical node has reserved shadow
//! slots, so updating the allocator itself never consumes free data blocks.

use alloc::{boxed::Box, collections::BTreeMap};

use super::commit::Device;
use super::format::{
    ALLOC_FANOUT, ALLOC_HEADER, ALLOC_LEAF_BITS, Anchor, BLOCK_SIZE, Block, CRC_AT, Error,
    NO_BLOCK, allocator_copies, allocator_level, allocator_root, checksum, first_object_block,
    put32, put64, u32_at, u64_at, valid_pointer,
};

const MAGIC: &[u8; 8] = b"SPFS5ALC";
const LINK_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Link {
    block: u64,
    free: u64,
}

#[derive(Clone, Copy)]
struct Geometry {
    blocks: u64,
    first: u64,
    depth: u8,
}

impl Geometry {
    fn new(blocks: u64) -> Self {
        Self {
            blocks,
            first: first_object_block(blocks),
            depth: allocator_root(blocks).0,
        }
    }

    fn span(level: u8) -> u64 {
        ALLOC_LEAF_BITS * ALLOC_FANOUT.pow(u32::from(level))
    }

    fn bounds(self, level: u8, index: u64) -> (u64, u64) {
        let span = Self::span(level);
        let start = index * span;
        (start.max(self.first), (start + span).min(self.blocks - 1))
    }

    fn capacity(self, level: u8, index: u64) -> u64 {
        let (start, end) = self.bounds(level, index);
        end.saturating_sub(start)
    }

    fn slots(self, level: u8, index: u64) -> Result<core::ops::Range<u64>, Error> {
        let (start, nodes) = allocator_level(self.blocks, level).ok_or(Error::Corrupt)?;
        if index >= nodes {
            return Err(Error::Corrupt);
        }
        let copies = allocator_copies(self.blocks);
        let start = start + index * copies;
        Ok(start..start + copies)
    }
}

fn empty_page() -> Box<Block> {
    alloc::vec![0; BLOCK_SIZE]
        .into_boxed_slice()
        .try_into()
        .unwrap()
}

fn branch_link(raw: &Block, child: u64) -> Link {
    let at = ALLOC_HEADER + child as usize * LINK_SIZE;
    Link {
        block: u64_at(raw, at),
        free: u64_at(raw, at + 8),
    }
}

fn put_link(raw: &mut Block, child: u64, link: Link) {
    let at = ALLOC_HEADER + child as usize * LINK_SIZE;
    put64(raw, at, link.block);
    put64(raw, at + 8, link.free);
}

fn validate_header(raw: &Block, anchor: Anchor, level: u8, index: u64) -> Result<u64, Error> {
    if &raw[..8] != MAGIC
        || raw[8..24] != anchor.uuid
        || raw[48] != level
        || raw[49..ALLOC_HEADER].iter().any(|&byte| byte != 0)
        || u64_at(raw, 32) != index
        || checksum(&raw[..CRC_AT]) != u32_at(raw, CRC_AT)
    {
        return Err(Error::Corrupt);
    }
    let generation = u64_at(raw, 24);
    if generation == 0 {
        return Err(Error::Corrupt);
    }
    Ok(generation)
}

fn seal(raw: &mut Block, anchor: Anchor, level: u8, index: u64, free: u64) {
    raw[..8].copy_from_slice(MAGIC);
    raw[8..24].copy_from_slice(&anchor.uuid);
    put64(raw, 24, anchor.generation);
    put64(raw, 32, index);
    put64(raw, 40, free);
    raw[48] = level;
    let crc = checksum(&raw[..CRC_AT]);
    put32(raw, CRC_AT, crc);
}

fn check_node(
    raw: &Block,
    anchor: Anchor,
    g: Geometry,
    level: u8,
    index: u64,
) -> Result<u64, Error> {
    if validate_header(raw, anchor, level, index)? > anchor.generation {
        return Err(Error::Corrupt);
    }
    let capacity = g.capacity(level, index);
    let free = u64_at(raw, 40);
    if free > capacity {
        return Err(Error::Corrupt);
    }
    if level == 0 {
        let (start, end) = g.bounds(0, index);
        let base = index * ALLOC_LEAF_BITS;
        let lo = start.saturating_sub(base).min(ALLOC_LEAF_BITS);
        let hi = end.saturating_sub(base).min(ALLOC_LEAF_BITS);
        let mut used = 0;
        for (offset, &byte) in raw[ALLOC_HEADER..CRC_AT].iter().enumerate() {
            let first = offset as u64 * 8;
            let mask = if hi <= lo || first >= hi || first + 8 <= lo {
                0
            } else {
                (0xffu16 << lo.saturating_sub(first) & (0xffu16 >> (first + 8).saturating_sub(hi)))
                    as u8
            };
            if byte & !mask != 0 {
                return Err(Error::Corrupt);
            }
            used += u64::from(byte.count_ones());
        }
        if free + used != capacity {
            return Err(Error::Corrupt);
        }
    } else {
        let (_, count) = allocator_level(g.blocks, level - 1).ok_or(Error::Corrupt)?;
        let mut sum = 0u64;
        for child in 0..ALLOC_FANOUT {
            let i = index * ALLOC_FANOUT + child;
            let link = branch_link(raw, child);
            if i >= count {
                if link != Link::default() {
                    return Err(Error::Corrupt);
                }
                continue;
            }
            let space = g.capacity(level - 1, i);
            if link.block == NO_BLOCK {
                if link.free != 0 {
                    return Err(Error::Corrupt);
                }
                sum += space;
            } else {
                if !g.slots(level - 1, i)?.contains(&link.block) || link.free > space {
                    return Err(Error::Corrupt);
                }
                sum += link.free;
            }
        }
        if sum != free
            || raw[ALLOC_HEADER + ALLOC_FANOUT as usize * LINK_SIZE..CRC_AT]
                .iter()
                .any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
    }
    Ok(free)
}

fn read_node(
    device: &impl Device,
    anchor: Anchor,
    g: Geometry,
    level: u8,
    index: u64,
    block: u64,
    raw: &mut Block,
) -> Result<u64, Error> {
    if !g.slots(level, index)?.contains(&block) {
        return Err(Error::Corrupt);
    }
    device.read(block, raw)?;
    check_node(raw, anchor, g, level, index)
}

pub fn initialize(
    device: &impl Device,
    mut anchor: Anchor,
    raw: &mut Block,
) -> Result<Anchor, Error> {
    let g = Geometry::new(device.blocks());
    if anchor.generation != 1
        || anchor.blocks != g.blocks
        || !super::format::valid_volume_size(g.blocks)
        || !valid_pointer(anchor.objects, g.blocks)
        || anchor.orphans != NO_BLOCK
        || anchor.retired != NO_BLOCK
    {
        return Err(Error::Invalid);
    }
    anchor.free_space = g.slots(g.depth, 0)?.start;
    if !anchor.valid(g.blocks) {
        return Err(Error::Invalid);
    }
    let mut link = Link::default();
    let mut index = anchor.objects / ALLOC_LEAF_BITS;
    for level in 0..=g.depth {
        raw.fill(0);
        if level == 0 {
            set_bit(raw, anchor.objects % ALLOC_LEAF_BITS, true);
        } else {
            put_link(raw, index % ALLOC_FANOUT, link);
            index /= ALLOC_FANOUT;
        }
        link = Link {
            block: g.slots(level, index)?.start,
            free: g.capacity(level, index) - 1,
        };
        seal(raw, anchor, level, index, link.free);
        device.write(link.block, raw)?;
    }
    Ok(anchor)
}

fn bit(raw: &Block, index: u64) -> bool {
    raw[ALLOC_HEADER + index as usize / 8] & (1 << (index % 8)) != 0
}

fn set_bit(raw: &mut Block, index: u64, used: bool) {
    let byte = &mut raw[ALLOC_HEADER + index as usize / 8];
    let mask = 1 << (index % 8);
    if used {
        *byte |= mask;
    } else {
        *byte &= !mask;
    }
}

struct Node {
    original: Link,
    free: u64,
    dirty: bool,
    raw: Box<Block>,
}

pub(super) struct Bitmap<'a, D> {
    device: &'a D,
    anchor: Anchor,
    geometry: Geometry,
    nodes: BTreeMap<(u8, u64), Node>,
}

impl<'a, D: Device> Bitmap<'a, D> {
    pub fn open(device: &'a D, anchor: Anchor) -> Result<Self, Error> {
        let geometry = Geometry::new(anchor.blocks);
        let mut bitmap = Self {
            device,
            anchor,
            geometry,
            nodes: BTreeMap::new(),
        };
        let mut raw = empty_page();
        let free = read_node(
            device,
            anchor,
            geometry,
            geometry.depth,
            0,
            anchor.free_space,
            &mut raw,
        )?;
        bitmap.nodes.insert(
            (geometry.depth, 0),
            Node {
                original: Link {
                    block: anchor.free_space,
                    free,
                },
                free,
                dirty: false,
                raw,
            },
        );
        Ok(bitmap)
    }

    fn load(&mut self, level: u8, index: u64) -> Result<(), Error> {
        let key = (level, index);
        if self.nodes.contains_key(&key) {
            return Ok(());
        }
        self.load(level + 1, index / ALLOC_FANOUT)?;
        let parent = &self.nodes[&(level + 1, index / ALLOC_FANOUT)];
        let link = branch_link(&parent.raw, index % ALLOC_FANOUT);
        let mut raw = empty_page();
        let free = if link.block == NO_BLOCK {
            self.geometry.capacity(level, index)
        } else {
            let free = read_node(
                self.device,
                self.anchor,
                self.geometry,
                level,
                index,
                link.block,
                &mut raw,
            )?;
            if free != link.free {
                return Err(Error::Corrupt);
            }
            free
        };
        self.nodes.insert(
            key,
            Node {
                original: link,
                free,
                dirty: false,
                raw,
            },
        );
        Ok(())
    }

    pub fn free(&self) -> u64 {
        self.nodes[&(self.geometry.depth, 0)].free
    }

    pub fn visit_used(
        &self,
        raw: &mut Block,
        mut visit: impl FnMut(u64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut pending =
            alloc::vec![(self.geometry.depth, 0, self.anchor.free_space, self.free())];
        while let Some((level, index, block, expected)) = pending.pop() {
            let free = read_node(
                self.device,
                self.anchor,
                self.geometry,
                level,
                index,
                block,
                raw,
            )?;
            if free != expected {
                return Err(Error::Corrupt);
            }
            if level == 0 {
                let base = index * ALLOC_LEAF_BITS;
                let (start, end) = self.geometry.bounds(0, index);
                for address in start..end {
                    if bit(raw, address - base) {
                        visit(address)?;
                    }
                }
            } else {
                for child in 0..ALLOC_FANOUT {
                    let link = branch_link(raw, child);
                    if link.block != NO_BLOCK {
                        pending.push((
                            level - 1,
                            index * ALLOC_FANOUT + child,
                            link.block,
                            link.free,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn used(&mut self, block: u64) -> Result<bool, Error> {
        if !valid_pointer(block, self.geometry.blocks) {
            return Err(Error::Corrupt);
        }
        self.load(0, block / ALLOC_LEAF_BITS)?;
        Ok(bit(
            &self.nodes[&(0, block / ALLOC_LEAF_BITS)].raw,
            block % ALLOC_LEAF_BITS,
        ))
    }

    pub fn change(&mut self, block: u64, used: bool) -> Result<(), Error> {
        if self.used(block)? == used {
            return Err(Error::Corrupt);
        }
        let mut index = block / ALLOC_LEAF_BITS;
        set_bit(
            &mut self.nodes.get_mut(&(0, index)).unwrap().raw,
            block % ALLOC_LEAF_BITS,
            used,
        );
        for level in 0..=self.geometry.depth {
            let node = self.nodes.get_mut(&(level, index)).unwrap();
            node.dirty = true;
            node.free = if used { node.free - 1 } else { node.free + 1 };
            index /= ALLOC_FANOUT;
        }
        Ok(())
    }

    pub fn allocate(&mut self) -> Result<u64, Error> {
        if self.free() == 0 {
            return Err(Error::Exhausted);
        }
        let mut index = 0;
        for level in (1..=self.geometry.depth).rev() {
            let mut found = None;
            for child in 0..ALLOC_FANOUT {
                let i = index * ALLOC_FANOUT + child;
                let space = self.geometry.capacity(level - 1, i);
                if space == 0 {
                    continue;
                }
                let free = if let Some(node) = self.nodes.get(&(level - 1, i)) {
                    node.free
                } else {
                    let link = branch_link(&self.nodes[&(level, index)].raw, child);
                    if link.block == NO_BLOCK {
                        space
                    } else {
                        link.free
                    }
                };
                if free != 0 {
                    found = Some(i);
                    break;
                }
            }
            index = found.ok_or(Error::Corrupt)?;
            self.load(level - 1, index)?;
        }
        let (start, end) = self.geometry.bounds(0, index);
        let base = index * ALLOC_LEAF_BITS;
        let leaf = &self.nodes[&(0, index)].raw;
        let mut found = None;
        for i in (start - base) / 8..(end - base).div_ceil(8) {
            let mut free = !leaf[ALLOC_HEADER + i as usize];
            while free != 0 {
                let block = base + i * 8 + u64::from(free.trailing_zeros());
                if start <= block && block < end {
                    found = Some(block);
                    break;
                }
                free &= free - 1;
            }
            if found.is_some() {
                break;
            }
        }
        let block = found.ok_or(Error::Corrupt)?;
        self.change(block, true)?;
        Ok(block)
    }

    pub fn persist(
        mut self,
        checkpoint: Anchor,
        next: Anchor,
        scratch: &mut Block,
    ) -> Result<u64, Error> {
        let g = self.geometry;
        // Resolve checkpoint paths only for changed nodes. Shared subtrees can
        // be far older than the checkpoint generation and must stay intact.
        let mut retained = BTreeMap::new();
        retained.insert((g.depth, 0), checkpoint.free_space);
        for (&(level, index), node) in self.nodes.iter().rev() {
            if !node.dirty || level == 0 {
                continue;
            }
            let block = retained[&(level, index)];
            if block != NO_BLOCK {
                read_node(self.device, checkpoint, g, level, index, block, scratch)?;
            }
            for child in 0..ALLOC_FANOUT {
                let id = index * ALLOC_FANOUT + child;
                if self
                    .nodes
                    .get(&(level - 1, id))
                    .is_some_and(|child| child.dirty)
                {
                    retained.insert(
                        (level - 1, id),
                        if block == NO_BLOCK {
                            NO_BLOCK
                        } else {
                            branch_link(scratch, child).block
                        },
                    );
                }
            }
        }
        let dirty: alloc::vec::Vec<_> = self
            .nodes
            .iter()
            .filter_map(|(&key, node)| node.dirty.then_some(key))
            .collect();
        let mut root = self.anchor.free_space;
        for (level, index) in dirty {
            let node = self.nodes.get_mut(&(level, index)).unwrap();
            let mut replacement = Link::default();
            if level == g.depth || node.free != g.capacity(level, index) {
                let mut target = None;
                for slot in g.slots(level, index)? {
                    if slot == retained[&(level, index)] || slot == node.original.block {
                        continue;
                    }
                    self.device.read(slot, scratch)?;
                    let live = validate_header(scratch, self.anchor, level, index).is_ok_and(
                        |generation| {
                            generation > checkpoint.generation
                                && generation <= self.anchor.generation
                        },
                    );
                    if !live {
                        target = Some(slot);
                        break;
                    }
                }
                let target = target.ok_or(Error::Corrupt)?;
                seal(&mut node.raw, next, level, index, node.free);
                self.device.write(target, &node.raw)?;
                replacement = Link {
                    block: target,
                    free: node.free,
                };
            }
            if level == g.depth {
                root = replacement.block;
            } else {
                let parent = self
                    .nodes
                    .get_mut(&(level + 1, index / ALLOC_FANOUT))
                    .unwrap();
                put_link(&mut parent.raw, index % ALLOC_FANOUT, replacement);
            }
        }
        Ok(root)
    }
}

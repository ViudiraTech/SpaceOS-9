//! Packed CoW directory B+tree. Branch entries store each child's minimum
//! name; leaves store byte-exact names and inode numbers. No hash collisions
//! or directory-wide rewrites are needed for a lookup or rename.

use alloc::{boxed::Box, vec, vec::Vec};

use super::format::{
    BLOCK_SIZE, Block, CRC_AT, Error, NO_BLOCK, checksum, put16, put32, put64, u16_at, u32_at,
    u64_at, valid_pointer,
};
use super::objects::Kind;
use super::tree::Store;

const MAGIC: &[u8; 8] = b"SPFS5DIR";
const HEADER: usize = 32;
const ENTRY: usize = 12;
const MAX_LEVEL: u8 = 16;
pub const NAME_MAX: usize = 255;

pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name != b"."
        && name != b".."
        && !name.iter().any(|&b| b == 0 || b == b'/')
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target {
    pub ino: u64,
    pub kind: Kind,
}

struct Entry {
    name: Box<[u8]>,
    address: u64,
    kind: u8,
}

impl Entry {
    fn bytes(&self) -> usize {
        ENTRY + self.name.len()
    }
    fn target(&self) -> Result<Target, Error> {
        Ok(Target {
            ino: self.address,
            kind: Kind::parse(self.kind)?,
        })
    }
}

struct Node {
    level: u8,
    entries: Vec<Entry>,
}

impl Node {
    fn read(store: &impl Store, owner: u64, block: u64, raw: &mut Block) -> Result<Self, Error> {
        if !valid_pointer(block, store.blocks()) {
            return Err(Error::Corrupt);
        }
        store.read(block, raw)?;
        let level = raw[16];
        let count = usize::from(u16_at(raw, 18));
        if &raw[..8] != MAGIC
            || u64_at(raw, 8) != owner
            || level > MAX_LEVEL
            || count == 0
            || count > (CRC_AT - HEADER) / (ENTRY + 1)
            || raw[17] != 0
            || raw[20..HEADER].iter().any(|&byte| byte != 0)
            || checksum(&raw[..CRC_AT]) != u32_at(raw, CRC_AT)
        {
            return Err(Error::Corrupt);
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(count);
        let mut at = HEADER;
        for _ in 0..count {
            if at + ENTRY > CRC_AT {
                return Err(Error::Corrupt);
            }
            let address = u64_at(raw, at);
            let len = usize::from(raw[at + 8]);
            let kind = raw[at + 9];
            let end = at + ENTRY + len;
            if end > CRC_AT
                || u16_at(raw, at + 10) != 0
                || (level == 0 && (address == 0 || Kind::parse(kind).is_err()))
                || (level != 0
                    && (kind != 0 || address == block || !valid_pointer(address, store.blocks())))
            {
                return Err(Error::Corrupt);
            }
            let name = &raw[at + ENTRY..end];
            if !valid_name(name)
                || entries
                    .last()
                    .is_some_and(|prev| prev.name.as_ref() >= name)
            {
                return Err(Error::Corrupt);
            }
            entries.push(Entry {
                name: name.into(),
                address,
                kind,
            });
            at = end;
        }
        if raw[at..CRC_AT].iter().any(|&byte| byte != 0) {
            return Err(Error::Corrupt);
        }
        Ok(Self { level, entries })
    }

    fn write(&self, store: &mut impl Store, owner: u64, raw: &mut Block) -> Result<Entry, Error> {
        if self.entries.is_empty() || self.bytes() > CRC_AT - HEADER {
            return Err(Error::Invalid);
        }
        raw.fill(0);
        raw[..8].copy_from_slice(MAGIC);
        put64(raw, 8, owner);
        raw[16] = self.level;
        put16(raw, 18, self.entries.len() as u16);
        let mut at = HEADER;
        for entry in &self.entries {
            put64(raw, at, entry.address);
            raw[at + 8] = entry.name.len() as u8;
            raw[at + 9] = entry.kind;
            let end = at + entry.bytes();
            raw[at + ENTRY..end].copy_from_slice(&entry.name);
            at = end;
        }
        let crc = checksum(&raw[..CRC_AT]);
        put32(raw, CRC_AT, crc);
        Ok(Entry {
            name: self.entries[0].name.clone(),
            address: store.allocate(raw)?,
            kind: 0,
        })
    }

    fn bytes(&self) -> usize {
        self.entries.iter().map(Entry::bytes).sum()
    }
    fn search(&self, name: &[u8]) -> Result<usize, usize> {
        self.entries
            .binary_search_by(|entry| entry.name.as_ref().cmp(name))
    }
    fn child(&self, name: &[u8]) -> usize {
        self.search(name)
            .unwrap_or_else(|slot| slot.saturating_sub(1))
    }

    fn replace(
        mut self,
        store: &mut impl Store,
        owner: u64,
        raw: &mut Block,
    ) -> Result<Vec<Entry>, Error> {
        if self.entries.is_empty() {
            return Ok(Vec::new());
        }
        let size = self.bytes();
        if size <= CRC_AT - HEADER {
            return Ok(vec![self.write(store, owner, raw)?]);
        }
        let mut prefix = 0;
        let at = self
            .entries
            .iter()
            .position(|entry| {
                prefix += entry.bytes();
                prefix >= size / 2
            })
            .ok_or(Error::Corrupt)?
            + 1;
        let right = Self {
            level: self.level,
            entries: self.entries.split_off(at),
        };
        Ok(vec![
            self.write(store, owner, raw)?,
            right.write(store, owner, raw)?,
        ])
    }
}

#[derive(Clone, Copy)]
pub struct Directory {
    pub root: u64,
    pub owner: u64,
}

impl Directory {
    fn walk(
        self,
        store: &impl Store,
        name: &[u8],
        raw: &mut Block,
        mut parent: impl FnMut(u64, Node, usize),
    ) -> Result<(u64, Node), Error> {
        let mut block = self.root;
        let mut bound: Option<(u8, Box<[u8]>, Option<Box<[u8]>>)> = None;
        if block == NO_BLOCK {
            return Ok((
                block,
                Node {
                    level: 0,
                    entries: Vec::new(),
                },
            ));
        }
        loop {
            let node = Node::read(store, self.owner, block, raw)?;
            if let Some((level, ref low, ref high)) = bound
                && (node.level != level
                    || node.entries[0].name != *low
                    || high
                        .as_ref()
                        .is_some_and(|upper| node.entries.last().unwrap().name >= *upper))
            {
                return Err(Error::Corrupt);
            }
            if node.level == 0 {
                return Ok((block, node));
            }
            let slot = node.child(name);
            let next = node.entries[slot].address;
            let stop = node
                .entries
                .get(slot + 1)
                .map(|e| e.name.clone())
                .or_else(|| bound.take().and_then(|(_, _, high)| high));
            bound = Some((node.level - 1, node.entries[slot].name.clone(), stop));
            parent(block, node, slot);
            block = next;
        }
    }

    pub fn first(self, store: &impl Store, raw: &mut Block) -> Result<Option<Box<[u8]>>, Error> {
        let (_, leaf) = self.walk(store, &[], raw, |_, _, _| {})?;
        Ok(leaf.entries.into_iter().next().map(|entry| entry.name))
    }

    pub fn get(
        self,
        store: &impl Store,
        name: &[u8],
        raw: &mut Block,
    ) -> Result<Option<Target>, Error> {
        if !valid_name(name) {
            return Err(Error::Invalid);
        }
        let (_, leaf) = self.walk(store, name, raw, |_, _, _| {})?;
        leaf.search(name)
            .ok()
            .map(|at| leaf.entries[at].target())
            .transpose()
    }

    /// Insert, replace, or remove one name. Return the previous entry. The
    /// caller decides whether to publish the transaction and link counts.
    pub fn set(
        &mut self,
        store: &mut impl Store,
        name: &[u8],
        target: Option<Target>,
        raw: &mut Block,
    ) -> Result<Option<Target>, Error> {
        if !valid_name(name) || target.is_some_and(|entry| entry.ino == 0) {
            return Err(Error::Invalid);
        }
        let mut path = Vec::new();
        let (mut old, mut node) = self.walk(store, name, raw, |block, node, slot| {
            path.push((block, node, slot))
        })?;
        let at = node.search(name);
        let previous = at
            .ok()
            .map(|slot| node.entries[slot].target())
            .transpose()?;
        if target == previous {
            return Ok(previous);
        }
        let at = match at {
            Ok(at) => {
                node.entries.remove(at);
                at
            }
            Err(at) => at,
        };
        if let Some(target) = target {
            node.entries.insert(
                at,
                Entry {
                    name: name.into(),
                    address: target.ino,
                    kind: target.kind as u8,
                },
            );
        }
        loop {
            let level = node.level;
            if path.is_empty() && level != 0 && node.entries.len() == 1 {
                self.root = node.entries[0].address;
                store.retire(old)?;
                return Ok(previous);
            }
            let links = node.replace(store, self.owner, raw)?;
            if old != NO_BLOCK {
                store.retire(old)?;
            }
            let Some((block, mut parent, slot)) = path.pop() else {
                self.root = match links.len() {
                    0 => NO_BLOCK,
                    1 => links[0].address,
                    _ if level == MAX_LEVEL => return Err(Error::Exhausted),
                    _ => {
                        Node {
                            level: level + 1,
                            entries: links,
                        }
                        .write(store, self.owner, raw)?
                        .address
                    }
                };
                return Ok(previous);
            };
            parent.entries.splice(slot..=slot, links);
            old = block;
            node = parent;
        }
    }

    pub fn visit(
        self,
        store: &impl Store,
        raw: &mut Block,
        emit: impl FnMut(&[u8], Target) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.walk_nodes(store, raw, |_| Ok(()), emit)
    }

    pub fn walk_nodes(
        self,
        store: &impl Store,
        raw: &mut Block,
        mut mark: impl FnMut(u64) -> Result<(), Error>,
        mut emit: impl FnMut(&[u8], Target) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.root == NO_BLOCK {
            return Ok(());
        }
        mark(self.root)?;
        let root = Node::read(store, self.owner, self.root, raw)?;
        let mut path = vec![(root, 0usize)];
        let mut last: Option<Box<[u8]>> = None;
        while let Some((node, at)) = path.last_mut() {
            let Some(entry) = node.entries.get(*at) else {
                path.pop();
                continue;
            };
            *at += 1;
            if node.level == 0 {
                if last.as_ref().is_some_and(|name| *name >= entry.name) {
                    return Err(Error::Corrupt);
                }
                emit(&entry.name, entry.target()?)?;
                last = Some(entry.name.clone());
            } else {
                mark(entry.address)?;
                let child = Node::read(store, self.owner, entry.address, raw)?;
                if child.level + 1 != node.level || child.entries[0].name != entry.name {
                    return Err(Error::Corrupt);
                }
                path.push((child, 0));
            }
        }
        Ok(())
    }
}

const _: () = assert!(ENTRY + NAME_MAX < (BLOCK_SIZE - HEADER) / 4);

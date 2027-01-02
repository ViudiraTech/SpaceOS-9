//! Extended attributes use an inode-owned name index and immutable value
//! chains. This preserves binary ACLs and values up to the Linux 64 KiB limit.

use alloc::{collections::BTreeSet, vec::Vec};

use super::directory::{Directory, Target};
use super::format::{
    Block, CRC_AT, Error, NO_BLOCK, checksum, put32, put64, u32_at, u64_at, valid_pointer,
};
use super::objects::Kind;
use super::tree::Store;

const MAGIC: &[u8; 8] = b"SPFS5XAV";
const HEADER: usize = 40;
const CHUNK: usize = CRC_AT - HEADER;
pub const VALUE_MAX: usize = 65_536;

pub fn index(id: u64, root: u64) -> Directory {
    Directory {
        owner: id | (1 << 63),
        root,
    }
}

pub fn write(
    store: &mut impl Store,
    id: u64,
    value: &[u8],
    raw: &mut Block,
) -> Result<Target, Error> {
    if value.len() > VALUE_MAX {
        return Err(Error::Invalid);
    }
    let mut next = NO_BLOCK;
    // Empty attributes still have a value record and a visible name.
    for index in (0..value.len().div_ceil(CHUNK).max(1)).rev() {
        let from = index * CHUNK;
        let end = (from + CHUNK).min(value.len());
        raw.fill(0);
        raw[..8].copy_from_slice(MAGIC);
        put64(raw, 8, id);
        put64(raw, 16, next);
        put32(raw, 24, value.len() as u32);
        put32(raw, 28, from as u32);
        put32(raw, 32, (end - from) as u32);
        raw[HEADER..HEADER + end - from].copy_from_slice(&value[from..end]);
        let crc = checksum(&raw[..CRC_AT]);
        put32(raw, CRC_AT, crc);
        next = store.allocate(raw)?;
    }
    Ok(Target {
        ino: next,
        kind: Kind::Regular,
    })
}

pub fn read(
    store: &impl Store,
    id: u64,
    target: Target,
    raw: &mut Block,
) -> Result<(Vec<u8>, Vec<u64>), Error> {
    if target.kind != Kind::Regular {
        return Err(Error::Corrupt);
    }
    let mut next = target.ino;
    let mut value = Vec::new();
    let mut blocks = Vec::new();
    let mut seen = BTreeSet::new();
    let mut length = None;
    while next != NO_BLOCK {
        if !valid_pointer(next, store.blocks()) || !seen.insert(next) {
            return Err(Error::Corrupt);
        }
        store.read(next, raw)?;
        let total = u32_at(raw, 24) as usize;
        let at = u32_at(raw, 28) as usize;
        let count = u32_at(raw, 32) as usize;
        if &raw[..8] != MAGIC
            || u64_at(raw, 8) != id
            || total > VALUE_MAX
            || *length.get_or_insert(total) != total
            || at != value.len()
            || at > total
            || count != (total - at).min(CHUNK)
            || u32_at(raw, 36) != 0
            || checksum(&raw[..CRC_AT]) != u32_at(raw, CRC_AT)
            || raw[HEADER + count..CRC_AT].iter().any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        value.extend_from_slice(&raw[HEADER..HEADER + count]);
        blocks.push(next);
        next = u64_at(raw, 16);
        if (value.len() == total) != (next == NO_BLOCK) {
            return Err(Error::Corrupt);
        }
    }
    if length.is_none() {
        return Err(Error::Corrupt);
    }
    Ok((value, blocks))
}

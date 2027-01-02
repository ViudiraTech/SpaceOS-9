//! Bounded CoW redo journal. A descriptor publishes the new object, free
//! space, orphan and deferred-retirement roots together. Those trees are
//! already on disk before the commit block can become durable; replay never
//! writes individual objects or applies allocation deltas twice.

use super::format::{
    Anchor, Block, CRC_AT, Error, JOURNAL_START, checksum, journal_slots, put16, put32, put64,
    u16_at, u32_at, u64_at,
};

const DESCRIPTOR_MAGIC: [u8; 8] = *b"SPFS5TXD";
const COMMIT_MAGIC: [u8; 8] = *b"SPFS5TXC";
const VERSION: u16 = 1;

pub(super) fn slot(blocks: u64, generation: u64) -> u64 {
    generation % journal_slots(blocks)
}

pub(super) fn address(slot: u64) -> u64 {
    JOURNAL_START + 2 * slot
}

fn seal(raw: &mut Block) -> u32 {
    let crc = checksum(&raw[..CRC_AT]);
    put32(raw, CRC_AT, crc);
    crc
}

fn sealed(raw: &Block) -> bool {
    checksum(&raw[..CRC_AT]) == u32_at(raw, CRC_AT)
}

pub(super) struct Commit {
    pub generation: u64,
    descriptor_crc: u32,
}

impl Commit {
    pub(super) fn encode(anchor: &Anchor, descriptor_crc: u32, raw: &mut Block) {
        raw.fill(0);
        raw[..8].copy_from_slice(&COMMIT_MAGIC);
        raw[8..24].copy_from_slice(&anchor.uuid);
        put64(raw, 24, anchor.generation);
        put64(raw, 32, anchor.blocks);
        put32(raw, 40, descriptor_crc);
        put16(raw, 44, VERSION);
        seal(raw);
    }

    pub(super) fn read(
        raw: &Block,
        checkpoint: &Anchor,
        index: u64,
    ) -> Result<Option<Self>, Error> {
        if raw[..8] != COMMIT_MAGIC || raw[8..24] != checkpoint.uuid || !sealed(raw) {
            return Ok(None);
        }
        let generation = u64_at(raw, 24);
        if generation <= checkpoint.generation {
            return Ok(None);
        }
        if u16_at(raw, 44) != VERSION {
            return Err(Error::Unsupported);
        }
        if u64_at(raw, 32) != checkpoint.blocks
            || slot(checkpoint.blocks, generation) != index
            || raw[46..CRC_AT].iter().any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        Ok(Some(Self {
            generation,
            descriptor_crc: u32_at(raw, 40),
        }))
    }

    pub(super) fn replay(&self, raw: &Block, previous: &Anchor) -> Result<Anchor, Error> {
        if raw[..8] != DESCRIPTOR_MAGIC
            || raw[8..24] != previous.uuid
            || !sealed(raw)
            || u32_at(raw, CRC_AT) != self.descriptor_crc
            || u64_at(raw, 24) != self.generation
            || u64_at(raw, 32) != previous.blocks
            || u64_at(raw, 40) != previous.generation
            || u64_at(raw, 48) != previous.objects
            || u64_at(raw, 56) != previous.free_space
            || u64_at(raw, 64) != previous.orphans
            || u64_at(raw, 72) != previous.retired
            || u64_at(raw, 80) != previous.reclaim_through
        {
            return Err(Error::Corrupt);
        }
        if u16_at(raw, 128) != VERSION {
            return Err(Error::Unsupported);
        }
        if raw[130..CRC_AT].iter().any(|&byte| byte != 0) {
            return Err(Error::Corrupt);
        }
        let next = Anchor {
            generation: self.generation,
            objects: u64_at(raw, 88),
            free_space: u64_at(raw, 96),
            orphans: u64_at(raw, 104),
            retired: u64_at(raw, 112),
            reclaim_through: u64_at(raw, 120),
            ..*previous
        };
        if !next.valid(previous.blocks) || !next.follows(previous) {
            return Err(Error::Corrupt);
        }
        Ok(next)
    }
}

pub(super) fn descriptor(previous: &Anchor, next: &Anchor, raw: &mut Block) -> u32 {
    raw.fill(0);
    raw[..8].copy_from_slice(&DESCRIPTOR_MAGIC);
    raw[8..24].copy_from_slice(&next.uuid);
    put64(raw, 24, next.generation);
    put64(raw, 32, next.blocks);
    put64(raw, 40, previous.generation);
    put64(raw, 48, previous.objects);
    put64(raw, 56, previous.free_space);
    put64(raw, 64, previous.orphans);
    put64(raw, 72, previous.retired);
    put64(raw, 80, previous.reclaim_through);
    put64(raw, 88, next.objects);
    put64(raw, 96, next.free_space);
    put64(raw, 104, next.orphans);
    put64(raw, 112, next.retired);
    put64(raw, 120, next.reclaim_through);
    put16(raw, 128, VERSION);
    seal(raw)
}

//! Transactional block storage shared by SPFS objects and image tools.

use alloc::{boxed::Box, collections::BTreeSet};

use super::allocator::{self, Bitmap};
use super::commit::{CommitHead, Device};
use super::format::{
    Anchor, BLOCK_SIZE, Block, CRC_AT, Error, NO_BLOCK, checksum, first_object_block,
    journal_slots, put32, put64, u32_at, u64_at, valid_pointer, valid_volume_size,
};
use super::tree::Store;

const RETIRE_MAGIC: &[u8; 8] = b"SPFS5RET";
const RETIRE_HEADER: usize = 56;
const PER_PAGE: usize = (CRC_AT - RETIRE_HEADER) / 8;
const MAX_RETIREMENTS: usize = 2048;
const MAX_PENDING_PAGES: usize = 1024;
const RETIRE_RESERVE: u64 = (MAX_RETIREMENTS + MAX_PENDING_PAGES).div_ceil(PER_PAGE) as u64;
const DELETE_RESERVE: u64 = 24;

fn page() -> Box<Block> {
    alloc::vec![0; BLOCK_SIZE]
        .into_boxed_slice()
        .try_into()
        .unwrap()
}

pub struct Volume<D> {
    device: D,
    head: CommitHead,
}

impl<D: Device> Volume<D> {
    /// Format previously unused storage. The caller supplies the first object
    /// tree block and is responsible for exclusive access to the device.
    pub fn initialize(device: &D, uuid: [u8; 16], root: &Block) -> Result<(), Error> {
        let blocks = device.blocks();
        if !valid_volume_size(blocks) || uuid == [0; 16] {
            return Err(Error::Invalid);
        }
        let mut raw = page();
        let objects = first_object_block(blocks);
        device.write(objects, root)?;
        let anchor = allocator::initialize(
            device,
            Anchor {
                blocks,
                generation: 1,
                uuid,
                compat: 0,
                ro_compat: 0,
                incompat: 0,
                objects,
                free_space: NO_BLOCK,
                orphans: NO_BLOCK,
                retired: NO_BLOCK,
                reclaim_through: 0,
            },
            &mut raw,
        )?;
        CommitHead::initialize(device, anchor, &mut raw)
    }

    pub fn open(device: D, writable: bool) -> Result<Self, Error> {
        // Check the allocator and active roots before enabling writes or
        // mirroring a recovered checkpoint into both anchor slots.
        let mut raw = page();
        let mut other = page();
        let mut head = CommitHead::scan(&device, writable, &mut raw, &mut other)?;
        let recovered = head.anchor();
        let mut map = Bitmap::open(&device, recovered)?;
        for root in [recovered.objects, recovered.orphans, recovered.retired] {
            if root != NO_BLOCK && !map.used(root)? {
                return Err(Error::Corrupt);
            }
        }
        drop(map);
        head.activate(&device, &mut raw)?;
        Ok(Self { device, head })
    }

    pub fn anchor(&self) -> Anchor {
        self.head.anchor()
    }

    pub fn checkpoint(&mut self) -> Result<(), Error> {
        self.head.checkpoint(&self.device, &mut page())
    }

    pub fn view(&self) -> impl Store + '_ {
        ReadView(&self.device)
    }

    pub fn free_blocks(&self) -> Result<u64, Error> {
        Ok(Bitmap::open(&self.device, self.head.anchor())?.free())
    }

    pub fn check_blocks(&self, mut seen: BTreeSet<u64>) -> Result<(), Error> {
        let anchor = self.head.anchor();
        let mut map = Bitmap::open(&self.device, anchor)?;
        let mut raw = page();
        let retired = retirement_list(&self.device, anchor, &mut map, &mut raw)?;
        for block in retired.0.into_iter().chain(retired.1) {
            if !seen.insert(block) {
                return Err(Error::Corrupt);
            }
        }
        map.visit_used(&mut raw, |block| {
            if !seen.remove(&block) {
                return Err(Error::Corrupt);
            }
            Ok(())
        })?;
        if !seen.is_empty() {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub fn begin(&mut self, kind: Budget) -> Result<Transaction<'_, D>, Error> {
        self.head.check_writable(&self.device)?;
        let anchor = self.head.anchor();
        let generation = anchor.generation.checked_add(1).ok_or(Error::Exhausted)?;
        let mut map = Bitmap::open(&self.device, anchor)?;
        let scratch = page();
        let ahead = generation - self.head.reclaimable_through();
        if ahead > journal_slots(anchor.blocks)
            || (anchor.retired != NO_BLOCK && map.free() <= RETIRE_RESERVE + DELETE_RESERVE)
        {
            self.head.checkpoint(&self.device, &mut page())?;
        }
        let retirement_head = anchor.retired;
        let mut carry = BTreeSet::new();
        let mut retained = retirement_head;
        // Exclusive borrowing also excludes every live `view()` of previous
        // roots. Never clear bits based on generation alone if that changes.
        if retirement_head != NO_BLOCK && self.head.reclaimable_through() == anchor.generation {
            let mut read = page();
            reclaim(&self.device, anchor, &mut map, &mut read, &mut carry)?;
            retained = NO_BLOCK;
        }
        Ok(Transaction {
            device: &self.device,
            head: &mut self.head,
            map,
            new: BTreeSet::new(),
            retired: BTreeSet::new(),
            carry,
            retained,
            generation,
            kind,
            scratch,
            failed: None,
        })
    }
}

pub enum Budget {
    /// Normal writes must leave room for metadata changes needed by deletion.
    Data,
    /// The caller is freeing space, not growing the live data set.
    Delete,
}

struct ReadView<'a, D>(&'a D);

impl<D: Device> Store for ReadView<'_, D> {
    fn blocks(&self) -> u64 {
        self.0.blocks()
    }
    fn read(&self, block: u64, raw: &mut Block) -> Result<(), Error> {
        if !valid_pointer(block, self.blocks()) {
            return Err(Error::Corrupt);
        }
        self.0.read(block, raw)
    }
    fn read_run(&self, block: u64, raw: &mut [u8]) -> Result<(), Error> {
        let count = (raw.len() / BLOCK_SIZE) as u64;
        if count == 0
            || !raw.len().is_multiple_of(BLOCK_SIZE)
            || !valid_pointer(block, self.blocks())
            || block
                .checked_add(count - 1)
                .is_none_or(|last| !valid_pointer(last, self.blocks()))
        {
            return Err(Error::Corrupt);
        }
        self.0.read_run(block, raw)
    }
    fn allocate(&mut self, _: &Block) -> Result<u64, Error> {
        Err(Error::ReadOnly)
    }
    fn retire(&mut self, _: u64) -> Result<(), Error> {
        Err(Error::ReadOnly)
    }
}

fn retirement_list(
    device: &impl Device,
    anchor: Anchor,
    map: &mut Bitmap<'_, impl Device>,
    raw: &mut Block,
) -> Result<(BTreeSet<u64>, BTreeSet<u64>), Error> {
    let mut carry = BTreeSet::new();
    let mut blocks = BTreeSet::new();
    let mut next = anchor.retired;
    let mut newest = anchor.generation;
    while next != NO_BLOCK {
        if carry.len() == MAX_PENDING_PAGES || !carry.insert(next) || !map.used(next)? {
            return Err(Error::Corrupt);
        }
        device.read(next, raw)?;
        let count = u32_at(raw, 40) as usize;
        let generation = u64_at(raw, 24);
        if &raw[..8] != RETIRE_MAGIC
            || raw[8..24] != anchor.uuid
            || generation < 2
            || generation > newest
            || u64_at(raw, 48) != next
            || !(1..=PER_PAGE).contains(&count)
            || raw[44..48] != [0; 4]
            || checksum(&raw[..CRC_AT]) != u32_at(raw, CRC_AT)
            || raw[RETIRE_HEADER + count * 8..CRC_AT]
                .iter()
                .any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        newest = generation;
        for index in 0..count {
            let block = u64_at(raw, RETIRE_HEADER + index * 8);
            if block == anchor.objects || block == anchor.orphans || !blocks.insert(block) {
                return Err(Error::Corrupt);
            }
        }
        next = u64_at(raw, 32);
    }
    if !carry.is_disjoint(&blocks) {
        return Err(Error::Corrupt);
    }
    Ok((blocks, carry))
}

fn reclaim(
    device: &impl Device,
    anchor: Anchor,
    map: &mut Bitmap<'_, impl Device>,
    raw: &mut Block,
    carry: &mut BTreeSet<u64>,
) -> Result<(), Error> {
    let (blocks, pages) = retirement_list(device, anchor, map, raw)?;
    for block in blocks {
        map.change(block, false)?;
    }
    // The list pages themselves are still referenced by the durable root.
    *carry = pages;
    Ok(())
}

pub struct Transaction<'a, D: Device> {
    device: &'a D,
    head: &'a mut CommitHead,
    map: Bitmap<'a, D>,
    new: BTreeSet<u64>,
    retired: BTreeSet<u64>,
    carry: BTreeSet<u64>,
    retained: u64,
    generation: u64,
    kind: Budget,
    scratch: Box<Block>,
    failed: Option<Error>,
}

impl<D: Device> Transaction<'_, D> {
    fn reserve(&mut self) -> Result<u64, Error> {
        let reserve = RETIRE_RESERVE
            + if matches!(self.kind, Budget::Data) {
                DELETE_RESERVE
            } else {
                0
            };
        if self.map.free() <= reserve {
            return Err(Error::Exhausted);
        }
        let block = self.map.allocate()?;
        self.new.insert(block);
        Ok(block)
    }

    fn allocate_data(&mut self, data: &Block) -> Result<u64, Error> {
        let block = self.reserve()?;
        self.device.write(block, data)?;
        Ok(block)
    }

    fn allocate_data_pages(&mut self, data: &[&Block], blocks: &mut [u64]) -> Result<(), Error> {
        if data.len() != blocks.len() {
            return Err(Error::Invalid);
        }
        for block in blocks.iter_mut() {
            *block = self.reserve()?;
        }
        let mut start = 0;
        let mut buffer = alloc::vec::Vec::new();
        while start < blocks.len() {
            let count = blocks[start + 1..]
                .iter()
                .take(31)
                .enumerate()
                .take_while(|&(i, block)| *block == blocks[start] + (i + 1) as u64)
                .count()
                + 1;
            if count == 1 {
                self.device.write(blocks[start], data[start])?;
            } else {
                buffer.clear();
                for page in &data[start..start + count] {
                    buffer.extend_from_slice(page.as_slice());
                }
                self.device.write_run(blocks[start], &buffer)?;
            }
            start += count;
        }
        Ok(())
    }

    fn retire_block(&mut self, block: u64) -> Result<(), Error> {
        if self.new.remove(&block) {
            return self.map.change(block, false);
        }
        if self.retired.len() == MAX_RETIREMENTS {
            return Err(Error::Exhausted);
        }
        if !self.map.used(block)? || self.carry.contains(&block) || !self.retired.insert(block) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub fn commit(mut self, objects: u64, orphans: u64) -> Result<Anchor, Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let current = self.head.anchor();
        let mut next = Anchor {
            generation: self.generation,
            objects,
            orphans,
            retired: self.retained,
            reclaim_through: self.head.reclaimable_through(),
            ..current
        };
        if !next.valid(self.device.blocks()) {
            return Err(Error::Invalid);
        }
        for (root, previous) in [(objects, current.objects), (orphans, current.orphans)] {
            if root != NO_BLOCK
                && ((root != previous && !self.new.contains(&root))
                    || !self.map.used(root)?
                    || self.retired.contains(&root))
            {
                return Err(Error::Corrupt);
            }
        }
        self.retired.append(&mut self.carry);
        let mut entries = self.retired.into_iter().peekable();
        while entries.peek().is_some() {
            let block = self.map.allocate()?;
            let raw = &mut self.scratch;
            raw.fill(0);
            let mut count = 0;
            for entry in entries.by_ref().take(PER_PAGE) {
                put64(raw.as_mut(), RETIRE_HEADER + count * 8, entry);
                count += 1;
            }
            raw[..8].copy_from_slice(RETIRE_MAGIC);
            raw[8..24].copy_from_slice(&next.uuid);
            put64(raw.as_mut(), 24, next.generation);
            put64(raw.as_mut(), 32, next.retired);
            put32(raw.as_mut(), 40, count as u32);
            put64(raw.as_mut(), 48, block);
            let crc = checksum(&raw[..CRC_AT]);
            put32(raw.as_mut(), CRC_AT, crc);
            self.device.write(block, raw)?;
            next.retired = block;
        }
        next.free_space =
            self.map
                .persist(self.head.checkpoint_anchor(), next, &mut self.scratch)?;
        self.head.publish(self.device, next, &mut self.scratch)?;
        Ok(next)
    }
}

impl<D: Device> Store for Transaction<'_, D> {
    fn blocks(&self) -> u64 {
        self.device.blocks()
    }
    fn read(&self, block: u64, raw: &mut Block) -> Result<(), Error> {
        ReadView(self.device).read(block, raw)
    }
    fn allocate(&mut self, data: &Block) -> Result<u64, Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.allocate_data(data);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }
    fn allocate_pages(&mut self, data: &[&Block], blocks: &mut [u64]) -> Result<(), Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.allocate_data_pages(data, blocks);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }
    fn retire(&mut self, block: u64) -> Result<(), Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.retire_block(block);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }
}

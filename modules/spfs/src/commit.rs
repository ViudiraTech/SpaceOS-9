//! Durable commit and recovery for SPFS CoW transactions.

use super::format::{
    Anchor, BLOCK_SIZE, Block, Error, MAX_JOURNAL_SLOTS, journal_slots, select_anchor,
};
use super::journal::{self, Commit};

pub trait Device {
    fn blocks(&self) -> u64;
    fn read(&self, index: u64, buffer: &mut Block) -> Result<(), Error>;
    fn write(&self, index: u64, buffer: &Block) -> Result<(), Error>;
    fn flush(&self) -> Result<(), Error>;

    fn read_run(&self, start: u64, bytes: &mut [u8]) -> Result<(), Error> {
        if !bytes.len().is_multiple_of(BLOCK_SIZE)
            || start
                .checked_add((bytes.len() / BLOCK_SIZE) as u64)
                .is_none_or(|end| end > self.blocks())
        {
            return Err(Error::Invalid);
        }
        for (i, block) in bytes.chunks_exact_mut(BLOCK_SIZE).enumerate() {
            self.read(start + i as u64, block.try_into().unwrap())?;
        }
        Ok(())
    }
    fn write_run(&self, start: u64, bytes: &[u8]) -> Result<(), Error> {
        if !bytes.len().is_multiple_of(BLOCK_SIZE)
            || start
                .checked_add((bytes.len() / BLOCK_SIZE) as u64)
                .is_none_or(|end| end > self.blocks())
        {
            return Err(Error::Invalid);
        }
        for (i, block) in bytes.chunks_exact(BLOCK_SIZE).enumerate() {
            self.write(start + i as u64, block.try_into().unwrap())?;
        }
        Ok(())
    }
}

pub struct CommitHead {
    anchor: Anchor,
    checkpoint: Anchor,
    slot: usize,
    mirrored: bool,
    writable: bool,
    failed: bool,
}

impl CommitHead {
    /// Fresh format only. Initial CoW roots must already have been written.
    /// A newly formatted volume must have a new UUID and no older valid anchors.
    pub fn initialize(device: &impl Device, anchor: Anchor, raw: &mut Block) -> Result<(), Error> {
        if anchor.generation != 1 || anchor.reclaim_through != 0 || !anchor.valid(device.blocks()) {
            return Err(Error::Invalid);
        }
        anchor.check_features(true)?;
        raw.fill(0);
        for index in 0..journal_slots(anchor.blocks) {
            let at = journal::address(index);
            device.write(at, raw)?;
            device.write(at + 1, raw)?;
        }
        device.flush()?;
        anchor.encode(raw)?;
        device.write(0, raw)?;
        device.flush()?;
        device.write(anchor.blocks - 1, raw)?;
        device.flush()
    }

    pub fn load(
        device: &impl Device,
        writable: bool,
        first: &mut Block,
        last: &mut Block,
    ) -> Result<Self, Error> {
        let mut head = Self::scan(device, writable, first, last)?;
        head.activate(device, first)?;
        Ok(head)
    }

    /// Read and validate the complete ring, even if the first pending slot
    /// appears empty. A later valid commit after a gap must not be silently lost.
    pub(super) fn scan(
        device: &impl Device,
        writable: bool,
        first: &mut Block,
        last: &mut Block,
    ) -> Result<Self, Error> {
        let blocks = device.blocks();
        if !super::format::valid_volume_size(blocks) {
            return Err(Error::Invalid);
        }
        device.read(0, first)?;
        device.read(blocks - 1, last)?;
        let (checkpoint, slot) = select_anchor(first, last, blocks, writable)?;
        let mirrored = first == last;
        let slots = journal_slots(blocks);
        let mut pending: [Option<Commit>; MAX_JOURNAL_SLOTS] = [const { None }; MAX_JOURNAL_SLOTS];
        let mut latest = 0;
        for index in 0..slots {
            device.read(journal::address(index) + 1, first)?;
            if let Some(commit) = Commit::read(first, &checkpoint, index)? {
                let distance = commit.generation - checkpoint.generation;
                if distance > slots {
                    return Err(Error::Corrupt);
                }
                pending[distance as usize - 1] = Some(commit);
                latest = latest.max(distance as usize);
            }
        }
        let mut anchor = checkpoint;
        for entry in &pending[..latest] {
            let commit = entry.as_ref().ok_or(Error::Corrupt)?;
            device.read(
                journal::address(journal::slot(blocks, commit.generation)),
                first,
            )?;
            anchor = commit.replay(first, &anchor)?;
        }
        Ok(Self {
            anchor,
            checkpoint,
            slot,
            mirrored,
            writable,
            failed: true,
        })
    }

    pub(super) fn activate(
        &mut self,
        device: &impl Device,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        if self.writable {
            // On a retry after a failed flush, visible writes may still be
            // volatile. Establish a durable baseline before enabling reuse.
            device.flush()?;
            if !self.mirrored {
                self.write_checkpoints(device, scratch)?;
            }
        }
        self.failed = false;
        Ok(())
    }

    pub fn anchor(&self) -> Anchor {
        self.anchor
    }

    pub fn checkpoint_anchor(&self) -> Anchor {
        self.checkpoint
    }

    /// Only trust this on a writable mount. A block retired in generation N
    /// can be reused if this returns at least N and no live reader pins it.
    pub fn reclaimable_through(&self) -> u64 {
        if self.writable && !self.failed {
            self.checkpoint.generation
        } else {
            0
        }
    }

    /// Commit submitted CoW blocks on the same device. On success the commit
    /// block is durable; checkpoints can lag without weakening fsync. Root
    /// readers and writers must be serialized by the filesystem.
    pub fn publish(
        &mut self,
        device: &impl Device,
        next: Anchor,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        self.check_writable(device)?;
        if !next.valid(device.blocks())
            || !next.follows(&self.anchor)
            || next.reclaim_through > self.checkpoint.generation
        {
            return Err(Error::Invalid);
        }
        if next.generation - self.checkpoint.generation > journal_slots(next.blocks) {
            self.write_checkpoints(device, scratch)?;
        }
        let address = journal::address(journal::slot(next.blocks, next.generation));
        let crc = journal::descriptor(&self.anchor, &next, scratch);
        let result = device.write(address, scratch).and_then(|()| device.flush());
        self.check_io(result)?;
        // The first flush includes both the descriptor and every preceding
        // CoW write. An older marker in a reused slot is below the checkpoint.
        Commit::encode(&next, crc, scratch);
        let result = device
            .write(address + 1, scratch)
            .and_then(|()| device.flush());
        self.check_io(result)?;
        self.anchor = next;
        Ok(())
    }

    /// Both copies must reach disk before recycling any journal slot or any
    /// block that may still be referenced by the older checkpoint.
    pub fn checkpoint(&mut self, device: &impl Device, scratch: &mut Block) -> Result<(), Error> {
        self.check_writable(device)?;
        if self.anchor.generation != self.checkpoint.generation {
            self.write_checkpoints(device, scratch)?;
        }
        Ok(())
    }

    pub(super) fn check_writable(&self, device: &impl Device) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Io);
        }
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        if self.anchor.blocks != device.blocks() {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    fn check_io(&mut self, result: Result<(), Error>) -> Result<(), Error> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn write_checkpoints(
        &mut self,
        device: &impl Device,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        self.anchor.encode(scratch)?;
        let last = self.anchor.blocks - 1;
        let (first, second) = if self.slot == 0 { (last, 0) } else { (0, last) };
        let result = device.write(first, scratch).and_then(|()| device.flush());
        self.check_io(result)?;
        let result = device.write(second, scratch).and_then(|()| device.flush());
        self.check_io(result)?;
        self.checkpoint = self.anchor;
        self.mirrored = true;
        Ok(())
    }
}

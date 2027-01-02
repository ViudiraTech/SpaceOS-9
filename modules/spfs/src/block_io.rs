//! SPFS block I/O over the kernel's uncached block-device interface.

use alloc::sync::Arc;

use crate::block::{BlockDevice, BlockError};

use super::commit::Device;
use super::format::{BLOCK_SIZE, Block, Error, valid_volume_size};

pub struct BlockIo {
    device: Arc<dyn BlockDevice>,
    sectors_per_block: usize,
    blocks: u64,
    read_only: bool,
}

impl BlockIo {
    pub fn new(device: Arc<dyn BlockDevice>) -> Result<Self, Error> {
        let geometry = device.geometry();
        if geometry.block_size == 0 || !BLOCK_SIZE.is_multiple_of(geometry.block_size) {
            return Err(Error::Unsupported);
        }
        let sectors_per_block = BLOCK_SIZE / geometry.block_size;
        let blocks = geometry.total_blocks / sectors_per_block as u64;
        if !valid_volume_size(blocks) {
            return Err(Error::Invalid);
        }
        Ok(Self {
            device,
            sectors_per_block,
            blocks,
            read_only: geometry.read_only,
        })
    }

    fn lba(&self, index: u64) -> Result<u64, Error> {
        if index >= self.blocks {
            return Err(Error::Invalid);
        }
        // `blocks` was rounded down from the device's sector count.
        Ok(index * self.sectors_per_block as u64)
    }
}

fn io_error(error: BlockError) -> Error {
    match error {
        BlockError::ReadOnly => Error::ReadOnly,
        _ => Error::Io,
    }
}

impl Device for BlockIo {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&self, index: u64, buffer: &mut Block) -> Result<(), Error> {
        self.device
            .read_blocks(self.lba(index)?, self.sectors_per_block, buffer)
            .map_err(io_error)
    }

    fn write(&self, index: u64, buffer: &Block) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.device
            .write_blocks(self.lba(index)?, self.sectors_per_block, buffer)
            .map_err(io_error)
    }

    fn read_run(&self, index: u64, buffer: &mut [u8]) -> Result<(), Error> {
        self.device
            .read_blocks(
                self.lba(index)?,
                buffer.len() / BLOCK_SIZE * self.sectors_per_block,
                buffer,
            )
            .map_err(io_error)
    }

    fn write_run(&self, index: u64, buffer: &[u8]) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.device
            .write_blocks(
                self.lba(index)?,
                buffer.len() / BLOCK_SIZE * self.sectors_per_block,
                buffer,
            )
            .map_err(io_error)
    }

    fn flush(&self) -> Result<(), Error> {
        self.device.flush().map_err(io_error)
    }
}

/*
 *       src/drm/edid/ddc.rs
 *       Read an EDID over a connector's E-DDC I²C adapter
 *
 *       Copyright (C) ViudiraTech, based on the Apache 2.0 license.
 */

use super::{BLOCK, Edid, block_valid, extension_count, valid_base};
use crate::hardware::i2c::{Adapter, Error, Message};
use alloc::vec::Vec;

/// Read the validated EDID without changing its bytes. The adapter must be
/// owned by the connector probe for the whole read, including block retries.
pub fn read(bus: &mut impl Adapter) -> Result<Vec<u8>, Error> {
    let base = read_block(bus, 0)?;
    let mut blocks = usize::from(base[126]) + 1;
    let mut bytes = base.to_vec();
    if blocks > 1 {
        let first = read_block(bus, 1)?;
        blocks = extension_count(&base, &first) + 1;
        bytes.reserve_exact(blocks * BLOCK - BLOCK);
        bytes.extend_from_slice(&first);
        for index in 2..blocks {
            bytes.extend_from_slice(&read_block(bus, index)?);
        }
    }
    debug_assert!(Edid::new(&bytes).is_some());
    Ok(bytes)
}

fn read_block(bus: &mut impl Adapter, index: usize) -> Result<[u8; BLOCK], Error> {
    const EDID: u8 = 0x50;
    const SEGMENT: u8 = 0x30;
    let segment = [(index / 2) as u8];
    let offset = [((index % 2) * BLOCK) as u8];
    let mut data = [0; BLOCK];
    let mut last = Error::Io;
    for _ in 0..5 {
        let mut messages = [
            Message::Write(SEGMENT, &segment),
            Message::Write(EDID, &offset),
            Message::Read(EDID, &mut data),
        ];
        // Segment zero is implicit; some older DDC monitors NACK 0x30.
        match bus.transfer(&mut messages[usize::from(segment[0] == 0)..]) {
            Ok(()) if block_valid(&data) && (index != 0 || valid_base(&data)) => return Ok(data),
            Ok(()) => last = Error::Protocol,
            Err(e @ (Error::NoDevice | Error::Invalid)) => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct Sink {
        bytes: Vec<u8>,
        reads: Vec<(u8, u8)>,
    }

    impl Adapter for Sink {
        fn transfer(&mut self, messages: &mut [Message<'_>]) -> Result<(), Error> {
            let (segment, messages) = match messages.split_first_mut() {
                Some((Message::Write(0x30, segment), rest)) if segment.len() == 1 => {
                    (segment[0], rest)
                }
                _ => (0, messages),
            };
            let [Message::Write(0x50, offset), Message::Read(0x50, dst)] = messages else {
                panic!("not a combined DDC read")
            };
            assert_eq!(offset.len(), 1);
            let offset = offset[0];
            self.reads.push((segment, offset));
            let start = usize::from(segment) * 256 + usize::from(offset);
            dst.copy_from_slice(&self.bytes[start..start + BLOCK]);
            Ok(())
        }
    }

    #[test]
    fn reads_extension_override_and_segment() {
        let mut bytes = vec![0; 4 * BLOCK];
        bytes[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        bytes[18] = 1;
        bytes[126] = 1;
        bytes[128..135].copy_from_slice(&[2, 3, 7, 0, 0xe2, 0x78, 3]);
        bytes[256] = 0x70;
        bytes[384] = 0xf0;
        for b in bytes.chunks_exact_mut(BLOCK) {
            b[127] = 0u8.wrapping_sub(b[..127].iter().copied().fold(0, u8::wrapping_add));
        }
        let mut sink = Sink {
            bytes: bytes.clone(),
            reads: Vec::new(),
        };
        assert_eq!(read(&mut sink), Ok(bytes));
        assert_eq!(sink.reads, [(0, 0), (0, 128), (1, 0), (1, 128)]);
    }
}

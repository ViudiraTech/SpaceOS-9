/*
 *       src/drm/dp_aux.rs
 *       Native DisplayPort AUX and I²C-over-AUX helpers
 *
 *       Copyright (C) ViudiraTech, based on the Apache 2.0 license.
 */

use crate::hardware::i2c::{Adapter, Error, Message};

pub const MAX_PAYLOAD: usize = 16;
const I2C_WRITE: u8 = 0;
const I2C_READ: u8 = 1;
const I2C_WRITE_STATUS: u8 = 2;
const MOT: u8 = 4;
const NATIVE_WRITE: u8 = 8;
const NATIVE_READ: u8 = 9;
const DPCD_LEN: u32 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The unshifted four-bit AUX reply (native and I²C status bits).
    pub code: u8,
    /// Bytes read or acknowledged by the sink, excluding headers.
    pub count: usize,
}

/// Controller-specific execution of one AUX packet, including its timeout.
/// Native/I²C writes take their payload from `data`; reads fill it. For
/// WRITE_STATUS, its length is the unacknowledged byte count to check, not
/// bytes to write again. Empty data is a bare I²C address packet.
pub trait Controller {
    fn transfer(&mut self, request: u8, address: u32, data: &mut [u8]) -> Result<Reply, Error>;
    fn delay_us(&mut self, us: u32);
}

/// Exclusive AUX channel. Use the same owner/lock for DPCD and I²C so that
/// native requests cannot be interleaved with an I²C MOT transaction.
pub struct Aux<C>(C);

impl<C: Controller> Aux<C> {
    pub fn new(controller: C) -> Self {
        Self(controller)
    }

    pub fn read_dpcd(&mut self, address: u32, data: &mut [u8]) -> Result<(), Error> {
        validate_dpcd(address, data.len())?;
        for (i, chunk) in data.chunks_mut(MAX_PAYLOAD).enumerate() {
            self.native(NATIVE_READ, address + (i * MAX_PAYLOAD) as u32, chunk)?;
        }
        Ok(())
    }

    pub fn write_dpcd(&mut self, address: u32, data: &[u8]) -> Result<(), Error> {
        validate_dpcd(address, data.len())?;
        let mut tmp = [0; MAX_PAYLOAD];
        for (i, chunk) in data.chunks(MAX_PAYLOAD).enumerate() {
            tmp[..chunk.len()].copy_from_slice(chunk);
            self.native(
                NATIVE_WRITE,
                address + (i * MAX_PAYLOAD) as u32,
                &mut tmp[..chunk.len()],
            )?;
        }
        Ok(())
    }

    fn native(&mut self, request: u8, address: u32, data: &mut [u8]) -> Result<(), Error> {
        let mut last = Error::Protocol;
        for _ in 0..32 {
            last = match self.0.transfer(request, address, data) {
                Ok(Reply { code: 0, count }) if count == data.len() => return Ok(()),
                Ok(Reply { code: 1, .. }) => return Err(Error::Nack),
                Ok(Reply { code: 2, .. }) => Error::Busy,
                Ok(_) => Error::Protocol,
                Err(e @ (Error::Busy | Error::Timeout | Error::Io)) => e,
                Err(e) => return Err(e),
            };
            self.0.delay_us(500);
        }
        Err(last)
    }

    fn i2c_packet(
        &mut self,
        request: &mut u8,
        address: u8,
        data: &mut [u8],
    ) -> Result<usize, Error> {
        for _ in 0..16 {
            match self.0.transfer(*request, address.into(), data) {
                Ok(Reply { code: 0, count }) if count <= data.len() => {
                    if count != data.len() {
                        write_status(request);
                    }
                    return Ok(count);
                }
                Ok(Reply { code: 1 | 4, .. }) if data.is_empty() && *request & MOT != 0 => {
                    return Err(Error::NoDevice);
                }
                Ok(Reply { code: 1 | 4, .. }) => return Err(Error::Nack),
                Ok(Reply { code: 8, .. }) => {
                    if !data.is_empty() {
                        write_status(request);
                    }
                }
                Ok(Reply { code: 2, .. }) | Err(Error::Busy) => {}
                Ok(_) => return Err(Error::Protocol),
                Err(e) => return Err(e),
            }
            self.0.delay_us(500);
        }
        Err(Error::Timeout)
    }

    fn i2c_data(&mut self, start: u8, address: u8, mut data: &mut [u8]) -> Result<usize, Error> {
        let mut request = start | MOT;
        let mut recommended = data.len();
        while !data.is_empty() {
            let n = self.i2c_packet(&mut request, address, data)?;
            if n == 0 {
                return Err(Error::Protocol);
            }
            recommended = recommended.min(n);
            data = &mut data[n..];
        }
        Ok(recommended)
    }
}

fn validate_dpcd(address: u32, len: usize) -> Result<(), Error> {
    if address >= DPCD_LEN || len > (DPCD_LEN - address) as usize {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}

fn write_status(request: &mut u8) {
    if *request & !MOT == I2C_WRITE {
        *request = (*request & MOT) | I2C_WRITE_STATUS;
    }
}

impl<C: Controller> Adapter for Aux<C> {
    fn transfer(&mut self, messages: &mut [Message<'_>]) -> Result<(), Error> {
        if messages.is_empty() {
            return Ok(());
        }
        if messages.iter().any(|m| m.address() > 127) {
            return Err(Error::Invalid);
        }
        let mut address = 0;
        let mut op = I2C_WRITE;
        let result = (|| {
            for msg in messages {
                address = msg.address();
                op = if matches!(msg, Message::Read(..)) {
                    I2C_READ
                } else {
                    I2C_WRITE
                };
                self.i2c_packet(&mut (op | MOT), address, &mut [])?;
                let mut limit = MAX_PAYLOAD;
                match msg {
                    Message::Read(_, data) => {
                        let mut data = &mut **data;
                        while !data.is_empty() {
                            let n = data.len().min(limit);
                            let (chunk, rest) = data.split_at_mut(n);
                            limit = self.i2c_data(op, address, chunk)?;
                            data = rest;
                        }
                    }
                    Message::Write(_, data) => {
                        let mut data = *data;
                        let mut tmp = [0; MAX_PAYLOAD];
                        while !data.is_empty() {
                            let n = data.len().min(limit);
                            let (chunk, rest) = data.split_at(n);
                            tmp[..n].copy_from_slice(chunk);
                            limit = self.i2c_data(op, address, &mut tmp[..n])?;
                            data = rest;
                        }
                    }
                }
            }
            Ok(())
        })();
        // Explicit address-only packet without MOT terminates the transaction,
        // including after a partial transfer or a NACK.
        let stop = self.i2c_packet(&mut op, address, &mut []).map(|_| ());
        result.and(stop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    struct Mock {
        calls: Vec<(u8, u32, usize)>,
        replies: alloc::collections::VecDeque<Reply>,
    }

    impl Controller for Mock {
        fn transfer(&mut self, op: u8, address: u32, data: &mut [u8]) -> Result<Reply, Error> {
            self.calls.push((op, address, data.len()));
            let reply = self.replies.pop_front().unwrap_or(Reply {
                code: 0,
                count: data.len(),
            });
            if op & !MOT == I2C_READ {
                data[..reply.count].fill(0xa5);
            }
            Ok(reply)
        }
        fn delay_us(&mut self, _: u32) {}
    }

    #[test]
    fn combined_read_defer_write_status_and_partial_chunk() {
        let mut aux = Aux::new(Mock {
            calls: Vec::new(),
            replies: vec![
                Reply { code: 0, count: 0 },
                Reply { code: 8, count: 0 },
                Reply { code: 0, count: 1 },
                Reply { code: 0, count: 0 },
                Reply { code: 0, count: 8 },
            ]
            .into(),
        });
        let mut buf = [0; 24];
        aux.transfer(&mut [Message::Write(0x50, &[128]), Message::Read(0x50, &mut buf)])
            .unwrap();
        assert_eq!(buf, [0xa5; 24]);
        assert_eq!(
            aux.0.calls,
            [
                (4, 0x50, 0),
                (4, 0x50, 1),
                (6, 0x50, 1),
                (5, 0x50, 0),
                (5, 0x50, 16),
                (5, 0x50, 8),
                (5, 0x50, 8),
                (1, 0x50, 0)
            ]
        );
    }

    #[test]
    fn nack_still_stops_and_dpcd_does_not_wrap() {
        let mut aux = Aux::new(Mock {
            calls: Vec::new(),
            replies: vec![Reply { code: 4, count: 0 }].into(),
        });
        assert_eq!(
            aux.transfer(&mut [Message::Write(0x50, &[])]),
            Err(Error::NoDevice)
        );
        assert_eq!(aux.0.calls, [(4, 0x50, 0), (0, 0x50, 0)]);
        assert_eq!(
            aux.read_dpcd(DPCD_LEN - 16, &mut [0; 17]),
            Err(Error::Invalid)
        );
        aux.read_dpcd(0x200, &mut [0; 17]).unwrap();
        assert_eq!(&aux.0.calls[2..], &[(9, 0x200, 16), (9, 0x210, 1)]);
    }
}

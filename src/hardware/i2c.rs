/*
 *       src/hardware/i2c.rs
 *       Combined I²C transactions and open-drain GPIO adapters
 *
 *       Copyright (C) ViudiraTech, based on the Apache 2.0 license.
 */

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Busy,
    ArbitrationLost,
    NoDevice,
    Nack,
    Timeout,
    Protocol,
    Io,
}

pub enum Message<'a> {
    Write(u8, &'a [u8]),
    Read(u8, &'a mut [u8]),
}

impl Message<'_> {
    pub fn address(&self) -> u8 {
        match self {
            Self::Write(address, _) | Self::Read(address, _) => *address,
        }
    }
}

/// Each call is one bus transaction: repeated START between messages, STOP
/// after the last message or on failure (except after losing arbitration).
/// Addresses are unshifted 7-bit addresses. The caller serializes use of the
/// physical bus; an adapter must not be shared behind multiple locks.
pub trait Adapter {
    fn transfer(&mut self, messages: &mut [Message<'_>]) -> Result<(), Error>;
}

/// Open-drain pins: `true` releases a line, never actively drives it high.
/// Read methods sample the physical line, not the output latch. The driver
/// must configure the mux and power domain before handing over the pins.
pub trait OpenDrain {
    fn set_sda(&mut self, released: bool);
    fn set_scl(&mut self, released: bool);
    fn sda(&mut self) -> bool;
    fn scl(&mut self) -> bool;
    fn delay_us(&mut self, us: u32);
}

pub struct BitBang<P> {
    pins: P,
    half_period_us: u32,
    stretch_us: u32,
}

impl<P: OpenDrain> BitBang<P> {
    pub fn new(pins: P, half_period_us: u32, stretch_us: u32) -> Self {
        Self {
            pins,
            half_period_us: half_period_us.max(5),
            stretch_us,
        }
    }

    fn pause(&mut self) {
        self.pins.delay_us(self.half_period_us);
    }

    fn raise_clock(&mut self) -> Result<(), Error> {
        self.pins.set_scl(true);
        for delay in 0..=self.stretch_us {
            if self.pins.scl() {
                return Ok(());
            }
            if delay < self.stretch_us {
                self.pins.delay_us(1);
            }
        }
        Err(Error::Timeout)
    }

    fn start(&mut self, first: bool) -> Result<(), Error> {
        self.pins.set_sda(true);
        self.pause();
        self.raise_clock()?;
        self.pause();
        if !self.pins.sda() {
            return Err(if first {
                Error::Busy
            } else {
                Error::ArbitrationLost
            });
        }
        self.pins.set_sda(false);
        self.pause();
        self.pins.set_scl(false);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Error> {
        self.pins.set_scl(false);
        self.pins.set_sda(false);
        self.pause();
        let result = self.raise_clock();
        self.pause();
        self.pins.set_sda(true);
        self.pause();
        result
    }

    fn send_bit(&mut self, high: bool) -> Result<(), Error> {
        self.pins.set_sda(high);
        self.pause();
        self.raise_clock()?;
        self.pause();
        if high && !self.pins.sda() {
            return Err(Error::ArbitrationLost);
        }
        self.pins.set_scl(false);
        Ok(())
    }

    fn read_bit(&mut self) -> Result<bool, Error> {
        self.pins.set_sda(true);
        self.pause();
        self.raise_clock()?;
        self.pause();
        let bit = self.pins.sda();
        self.pins.set_scl(false);
        Ok(bit)
    }

    fn write_byte(&mut self, byte: u8, nack: Error) -> Result<(), Error> {
        for bit in (0..8).rev() {
            self.send_bit(byte & (1 << bit) != 0)?;
        }
        if self.read_bit()? { Err(nack) } else { Ok(()) }
    }

    fn messages(&mut self, messages: &mut [Message<'_>]) -> Result<(), Error> {
        for (index, message) in messages.iter_mut().enumerate() {
            self.start(index == 0)?;
            self.write_byte(
                (message.address() << 1) | u8::from(matches!(message, Message::Read(..))),
                Error::NoDevice,
            )?;
            match message {
                Message::Write(_, data) => {
                    for byte in *data {
                        self.write_byte(*byte, Error::Nack)?;
                    }
                }
                Message::Read(_, data) => {
                    let last = data.len().saturating_sub(1);
                    for (index, byte) in data.iter_mut().enumerate() {
                        let mut value = 0;
                        for _ in 0..8 {
                            value = (value << 1) | u8::from(self.read_bit()?);
                        }
                        *byte = value;
                        self.send_bit(index == last)?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl<P: OpenDrain> Adapter for BitBang<P> {
    fn transfer(&mut self, messages: &mut [Message<'_>]) -> Result<(), Error> {
        if messages.is_empty() {
            return Ok(());
        }
        if messages.iter().any(|m| m.address() > 0x7f) {
            return Err(Error::Invalid);
        }
        let result = self.messages(messages);
        if matches!(result, Err(Error::ArbitrationLost | Error::Busy)) {
            self.pins.set_sda(true);
            self.pins.set_scl(true);
            result
        } else {
            result.and(self.stop())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::VecDeque, vec};

    struct Pins {
        sda: bool,
        scl: bool,
        data: VecDeque<bool>,
        held_low: bool,
        starts: usize,
        stops: usize,
    }

    impl OpenDrain for Pins {
        fn set_sda(&mut self, released: bool) {
            if self.scl && !self.held_low && released != self.sda {
                if released {
                    self.stops += 1;
                } else {
                    self.starts += 1;
                }
            }
            self.sda = released;
        }
        fn set_scl(&mut self, released: bool) {
            self.scl = released;
        }
        fn sda(&mut self) -> bool {
            self.data.pop_front().unwrap_or(self.sda)
        }
        fn scl(&mut self) -> bool {
            self.scl && !self.held_low
        }
        fn delay_us(&mut self, _: u32) {}
    }

    #[test]
    fn repeated_start_ack_and_read_last_nack() {
        let samples = vec![
            true, true, true, false, // START, 0xa0's ones and ACK
            true, false, // offset 0x80 and ACK
            true, true, true, true, false, // repeated START, 0xa1 and ACK
            true, false, true, false, false, true, false, true, true, // 0xa5, final NACK
        ];
        let pins = Pins {
            sda: true,
            scl: true,
            data: samples.into(),
            held_low: false,
            starts: 0,
            stops: 0,
        };
        let mut bus = BitBang::new(pins, 5, 10);
        let mut read = [0];
        bus.transfer(&mut [
            Message::Write(0x50, &[0x80]),
            Message::Read(0x50, &mut read),
        ])
        .unwrap();
        assert_eq!(read, [0xa5]);
        assert_eq!((bus.pins.starts, bus.pins.stops), (2, 1));
        assert!(bus.pins.data.is_empty());
    }

    #[test]
    fn timeout_releases_bus_and_arbitration_loss_does_not_stop() {
        let pins = Pins {
            sda: true,
            scl: true,
            data: vec![true, false].into(),
            held_low: false,
            starts: 0,
            stops: 0,
        };
        let mut bus = BitBang::new(pins, 5, 3);
        assert_eq!(
            bus.transfer(&mut [Message::Write(0x50, &[])]),
            Err(Error::ArbitrationLost)
        );
        assert_eq!(bus.pins.stops, 0);
        bus.pins.held_low = true;
        assert_eq!(
            bus.transfer(&mut [Message::Write(0x50, &[])]),
            Err(Error::Timeout)
        );
        assert!(bus.pins.sda && bus.pins.scl);
    }
}

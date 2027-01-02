/*
 *
 *       src/pci/device.rs
 *       Firmware-assigned PCI resources and device snapshots
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{Address, ConfigSpace, PciError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bar {
    Io { base: u32 },
    Memory32 { base: u32, prefetchable: bool },
    Memory64 { base: u64, prefetchable: bool },
    Unsupported { raw: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeBuses {
    pub primary: u8,
    pub secondary: u8,
    pub subordinate: u8,
}

/// Firmware addresses and sizes sampled before any driver is probed.
#[derive(Clone, Copy, Debug)]
pub struct DeviceInfo {
    pub address: Address,
    pub vendor_id: u16,
    pub device_id: u16,
    pub revision: u8,
    pub class: u8,
    pub subclass: u8,
    pub programming_interface: u8,
    pub header_type: u8,
    pub multifunction: bool,
    pub subsystem_vendor_id: Option<u16>,
    pub subsystem_device_id: Option<u16>,
    pub interrupt_pin: u8,
    pub interrupt_line: u8,
    pub bars: [Option<Bar>; 6],
    pub sizes: [u64; 6],
    pub bridge: Option<BridgeBuses>,
}

impl DeviceInfo {
    pub(super) fn read(
        address: Address,
        config: &ConfigSpace<'_>,
    ) -> Result<Option<Self>, PciError> {
        let identity = config.read_u32(0x00)?;
        let vendor_id = identity as u16;
        if vendor_id == 0xffff || vendor_id == 0 {
            return Ok(None);
        }
        let class = config.read_u32(0x08)?;
        let header = config.read_u8(0x0e)?;
        let header_type = header & 0x7f;
        let subsystem = if header_type == 0 {
            Some(config.read_u32(0x2c)?)
        } else {
            None
        };
        let bridge = if header_type == 1 {
            let buses = config.read_u32(0x18)?;
            Some(BridgeBuses {
                primary: buses as u8,
                secondary: (buses >> 8) as u8,
                subordinate: (buses >> 16) as u8,
            })
        } else {
            None
        };
        let mut bars = [None; 6];
        let bar_count = match header_type {
            0 => 6,
            1 => 2,
            _ => 0,
        };
        let mut index = 0;
        while index < bar_count {
            let raw = config.read_u32(0x10 + index as u16 * 4)?;
            if raw == 0 || raw == u32::MAX {
                index += 1;
                continue;
            }
            // A 64-bit BAR occupies two slots; retain its low-slot index even
            // though reading its upper half advances the enumeration cursor.
            let low_index = index;
            let bar = if raw & 1 != 0 {
                Bar::Io { base: raw & !3 }
            } else {
                let prefetchable = raw & 8 != 0;
                match (raw >> 1) & 3 {
                    0 => Bar::Memory32 {
                        base: raw & !15,
                        prefetchable,
                    },
                    2 if index + 1 < bar_count => {
                        let high = config.read_u32(0x10 + (index + 1) as u16 * 4)?;
                        index += 1;
                        Bar::Memory64 {
                            base: (u64::from(high) << 32) | u64::from(raw & !15),
                            prefetchable,
                        }
                    }
                    _ => Bar::Unsupported { raw },
                }
            };
            bars[low_index] = Some(bar);
            index += 1;
        }
        Ok(Some(Self {
            address,
            vendor_id,
            device_id: (identity >> 16) as u16,
            revision: class as u8,
            programming_interface: (class >> 8) as u8,
            subclass: (class >> 16) as u8,
            class: (class >> 24) as u8,
            header_type,
            multifunction: header & 0x80 != 0,
            subsystem_vendor_id: subsystem.map(|value| value as u16),
            subsystem_device_id: subsystem.map(|value| (value >> 16) as u16),
            interrupt_pin: config.read_u8(0x3d)?,
            interrupt_line: config.read_u8(0x3c)?,
            bars,
            sizes: [0; 6],
            bridge,
        }))
    }
}

impl DeviceInfo {
    /// Probe assigned BARs under the exclusive ECAM guard. Never size a BAR
    /// from a sysfs read. Save both halves before writing a 64-bit BAR.
    pub(super) fn size_bars(&mut self, cfg: &mut ConfigSpace<'_>) -> Result<(), PciError> {
        let command = cfg.read_u16(4)?;
        cfg.write_u16(4, command & !3)?;
        let result = (|| {
            for (index, bar) in self.bars.iter().enumerate() {
                let (bits, mask) = match bar {
                    Some(Bar::Io { .. }) => (32, !3u64),
                    Some(Bar::Memory32 { .. }) => (32, !15),
                    Some(Bar::Memory64 { .. }) => (64, !15),
                    _ => continue,
                };
                let off = 0x10 + index as u16 * 4;
                let low = cfg.read_u32(off)?;
                let high = if bits == 64 {
                    Some(cfg.read_u32(off + 4)?)
                } else {
                    None
                };
                let probe = (|| {
                    cfg.write_u32(off, u32::MAX)?;
                    if high.is_some() {
                        cfg.write_u32(off + 4, u32::MAX)?;
                    }
                    let mut value = u64::from(cfg.read_u32(off)?);
                    if high.is_some() {
                        value |= u64::from(cfg.read_u32(off + 4)?) << 32;
                    }
                    Ok::<_, PciError>(value)
                })();
                let restore_low = cfg.write_u32(off, low);
                if let Some(high) = high {
                    cfg.write_u32(off + 4, high)?;
                }
                restore_low?;
                let value = probe?;
                if value as u32 == u32::MAX {
                    continue;
                }
                let decoded = value & mask;
                self.sizes[index] = decoded & decoded.wrapping_neg();
            }
            Ok(())
        })();
        cfg.write_u16(4, command)?;
        result
    }

    pub fn resources(&self) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
        self.bars.iter().zip(self.sizes).map(|(bar, size)| {
            let (start, flags) = match *bar {
                Some(Bar::Io { base }) => (u64::from(base), 0x101),
                Some(Bar::Memory32 { base, prefetchable }) => (
                    u64::from(base),
                    0x200 | if prefetchable { 0x2008 } else { 0 },
                ),
                Some(Bar::Memory64 { base, prefetchable }) => {
                    (base, 0x100204 | if prefetchable { 0x2008 } else { 0 })
                }
                _ => return (0, 0, 0),
            };
            if start == 0 || size == 0 {
                return (0, 0, 0);
            }
            (start, start.saturating_add(size - 1), flags)
        })
    }
}

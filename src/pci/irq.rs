/*
 *
 *       src/pci/irq.rs
 *       Device Tree PCI INTx routing (`of_irq_parse_pci` + standard bridge swizzle)
 *
 *       2026/12/13 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Resolves PCI legacy INTx pins (INTA..INTD) to platform interrupt controller
//! lines (GIC SPI/PPI on AArch64, PLIC source on RISC-V) via the Device Tree
//! `interrupt-map` / `interrupt-map-mask` properties, following Linux
//! `drivers/pci/of_irq.c` (`of_irq_parse_pci`) and IEEE 1275 PCI Bus Binding.

use super::{Address, DeviceInfo};
use crate::{boot, hardware::fdt::Fdt};

/// Resolved platform IRQ for a PCI device's INTx pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIrq {
    /// Platform IRQ number (GIC INTID or PLIC source ID).
    pub irq: u32,
    /// True if edge-triggered, false if level-triggered.
    pub edge: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciIrqError {
    NoPin,
    NoFirmware,
    NoHostBridge,
    MalformedMap,
    NotMapped,
}

/// Apply standard PCI-to-PCI bridge interrupt swizzling (`pci_common_swizzle`):
/// walking upward from a device behind secondary buses to the root bus.
fn swizzle_to_root(device: &DeviceInfo) -> (Address, u8) {
    let mut address = device.address;
    let mut pin = device.interrupt_pin;
    let all = super::devices();
    for _ in 0..32 {
        let Some(bridge) = all.iter().find(|candidate| {
            candidate.address.segment() == address.segment()
                && candidate.bridge.is_some_and(|b| {
                    address.bus() >= b.secondary
                        && address.bus() <= b.subordinate
                        && b.primary != address.bus()
                        // Prefer the immediate parent bridge (secondary == cur bus)
                        // or narrowest enclosing bridge.
                        && b.secondary == address.bus()
                })
        }) else {
            break;
        };
        // Standard PCI Local Bus Spec / Linux `pci_swizzle_interrupt_pin`:
        // pin = (((pin - 1) + PCI_SLOT(devfn)) % 4) + 1.
        pin = ((pin - 1 + address.device()) % 4) + 1;
        address = bridge.address;
    }
    (address, pin)
}

fn cell(bytes: &[u8], index: usize) -> Result<u32, PciIrqError> {
    let slice = bytes
        .get(index * 4..index * 4 + 4)
        .ok_or(PciIrqError::MalformedMap)?;
    Ok(u32::from_be_bytes(slice.try_into().unwrap()))
}

/// Resolve a PCI device's legacy INTx pin via Device Tree `interrupt-map`.
pub fn resolve_irq(device: &DeviceInfo) -> Result<PciIrq, PciIrqError> {
    if !(1..=4).contains(&device.interrupt_pin) {
        return Err(PciIrqError::NoPin);
    }
    let dtb = boot::dtb_address().ok_or(PciIrqError::NoFirmware)?;
    let fdt = Fdt::from_boot_address(dtb).map_err(|_| PciIrqError::NoFirmware)?;
    let host = fdt
        .find_compatible("pci-host-ecam-generic")
        .or_else(|| {
            fdt.all_nodes().find(|node| {
                node.property("device_type")
                    .and_then(|p| p.as_str())
                    .is_some_and(|dt| dt == "pci")
                    && node.property("interrupt-map").is_some()
            })
        })
        .ok_or(PciIrqError::NoHostBridge)?;

    let addr_cells = host.cell("#address-cells").unwrap_or(3) as usize;
    let irq_cells = host.cell("#interrupt-cells").unwrap_or(1) as usize;
    if addr_cells != 3 || irq_cells != 1 {
        return Err(PciIrqError::MalformedMap);
    }

    let mask = host
        .property("interrupt-map-mask")
        .ok_or(PciIrqError::MalformedMap)?
        .value;
    let map = host
        .property("interrupt-map")
        .ok_or(PciIrqError::MalformedMap)?
        .value;
    if mask.len() < 16 {
        return Err(PciIrqError::MalformedMap);
    }

    let (root_addr, pin) = swizzle_to_root(device);
    let key = [
        (u32::from(root_addr.bus()) << 16)
            | (u32::from(root_addr.device()) << 11)
            | (u32::from(root_addr.function()) << 8),
        0,
        0,
        u32::from(pin),
    ];

    let mut index = 0usize;
    while index * 4 < map.len() {
        let phandle = cell(map, index + 4)?;
        let parent = fdt
            .find_by_phandle(phandle)
            .ok_or(PciIrqError::MalformedMap)?;
        let parent_ac = parent.cell("#address-cells").unwrap_or(0) as usize;
        let parent_ic = parent
            .cell("#interrupt-cells")
            .ok_or(PciIrqError::MalformedMap)? as usize;
        if parent_ac > 4 || parent_ic == 0 || parent_ic > 4 {
            return Err(PciIrqError::MalformedMap);
        }
        let matches = (0..4).all(|i| {
            cell(map, index + i)
                .ok()
                .zip(cell(mask, i).ok())
                .is_some_and(|(v, m)| (v & m) == (key[i] & m))
        });
        let spec_start = index + 5 + parent_ac;
        let next = spec_start + parent_ic;
        if next * 4 > map.len() {
            return Err(PciIrqError::MalformedMap);
        }
        if matches {
            return match parent_ic {
                // RISC-V PLIC: <irq>
                1 => Ok(PciIrq {
                    irq: cell(map, spec_start)?,
                    edge: false,
                }),
                // Generic 2-cell controller: <irq flags>
                2 => {
                    let irq = cell(map, spec_start)?;
                    let flags = cell(map, spec_start + 1)?;
                    Ok(PciIrq {
                        irq,
                        edge: (flags & 0x3) != 0,
                    })
                }
                // Arm GICv2/v3: <type(0=SPI,1=PPI) number flags>
                3 => {
                    let kind = cell(map, spec_start)?;
                    let number = cell(map, spec_start + 1)?;
                    let flags = cell(map, spec_start + 2)?;
                    let irq = match kind {
                        0 => number.checked_add(32).ok_or(PciIrqError::MalformedMap)?,
                        1 => number.checked_add(16).ok_or(PciIrqError::MalformedMap)?,
                        _ => return Err(PciIrqError::NotMapped),
                    };
                    // DT GIC flags bits [1:0] = edge (rising/falling), bits [3:2] = level.
                    Ok(PciIrq {
                        irq,
                        edge: (flags & 0x3) != 0,
                    })
                }
                _ => Err(PciIrqError::NotMapped),
            };
        }
        index = next;
    }
    Err(PciIrqError::NotMapped)
}

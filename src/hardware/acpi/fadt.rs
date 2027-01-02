/*
 *
 *       src/hardware/acpi/fadt.rs
 *       Fixed ACPI description table views
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{
    AcpiError,
    sdt::{Table, le_u16, le_u32, le_u64, read_table},
};

/// ACPI Generic Address Structure (GAS) address-space IDs (ACPI 6.5 §5.2.3.2).
pub const GAS_SYSTEM_MEMORY: u8 = 0x00;
pub const GAS_SYSTEM_IO: u8 = 0x01;
pub const GAS_PCI_CONFIG: u8 = 0x02;
pub const GAS_EMBEDDED_CONTROL: u8 = 0x03;
pub const GAS_SMBUS: u8 = 0x04;
pub const GAS_SYSTEM_CMOS: u8 = 0x05;
pub const GAS_PCI_BAR_TARGET: u8 = 0x06;
pub const GAS_IPMI: u8 = 0x07;
pub const GAS_GPIO: u8 = 0x08;
pub const GAS_GENERIC_SERIAL_BUS: u8 = 0x09;
pub const GAS_PCC: u8 = 0x0A;
pub const GAS_FUNCTIONAL_FIXED_HW: u8 = 0x7F;

/// FADT fixed feature flag bits (ACPI 6.5 Table 5.10).
pub const FADT_FLAG_RESET_REG_SUP: u32 = 1 << 10;
pub const FADT_FLAG_HW_REDUCED_ACPI: u32 = 1 << 20;

/// 12-byte ACPI Generic Address Structure (GAS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GenericAddress {
    pub address_space_id: u8,
    pub register_bit_width: u8,
    pub register_bit_offset: u8,
    pub access_size: u8,
    pub address: u64,
}

impl GenericAddress {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 12 {
            return None;
        }
        Some(Self {
            address_space_id: bytes[0],
            register_bit_width: bytes[1],
            register_bit_offset: bytes[2],
            access_size: bytes[3],
            address: le_u64(&bytes[4..12]),
        })
    }

    pub const fn system_io(port: u32, bit_width: u8) -> Self {
        Self {
            address_space_id: GAS_SYSTEM_IO,
            register_bit_width: bit_width,
            register_bit_offset: 0,
            access_size: 0,
            address: port as u64,
        }
    }

    pub const fn is_present(&self) -> bool {
        self.address != 0
    }
}

#[derive(Clone, Copy)]
pub struct Fadt {
    table: Table,
}

impl Fadt {
    pub(super) fn new(table: Table) -> Result<Self, AcpiError> {
        if table.bytes().len() < 116 {
            return Err(AcpiError::Length);
        }
        Ok(Self { table })
    }

    pub fn revision(&self) -> u8 {
        self.table.bytes()[8]
    }

    pub fn table_len(&self) -> usize {
        self.table.bytes().len()
    }

    fn gas_at(&self, offset: usize) -> Option<GenericAddress> {
        let bytes = self.table.bytes();
        let end = offset.checked_add(12)?;
        if bytes.len() < end {
            return None;
        }
        GenericAddress::parse(&bytes[offset..end])
    }

    pub fn facs_phys(&self) -> Option<u64> {
        let bytes = self.table.bytes();
        if self.revision() >= 2 && bytes.len() >= 140 {
            let extended = le_u64(&bytes[132..140]);
            if extended != 0 {
                return Some(extended);
            }
        }
        let legacy = u64::from(le_u32(&bytes[36..40]));
        (legacy != 0).then_some(legacy)
    }

    pub fn dsdt_phys(&self) -> Option<u64> {
        let bytes = self.table.bytes();
        if self.revision() >= 2 && bytes.len() >= 148 {
            let extended = le_u64(&bytes[140..148]);
            if extended != 0 {
                return Some(extended);
            }
        }
        let legacy = u64::from(le_u32(&bytes[40..44]));
        (legacy != 0).then_some(legacy)
    }

    pub fn sci_interrupt(&self) -> u16 {
        le_u16(&self.table.bytes()[46..48])
    }

    pub fn smi_cmd(&self) -> u32 {
        le_u32(&self.table.bytes()[48..52])
    }

    pub fn acpi_enable(&self) -> u8 {
        self.table.bytes()[52]
    }

    pub fn acpi_disable(&self) -> u8 {
        self.table.bytes()[53]
    }

    pub fn s4bios_req(&self) -> u8 {
        self.table.bytes()[54]
    }

    pub fn pstate_cnt(&self) -> u8 {
        self.table.bytes()[55]
    }

    pub fn pm1a_evt_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[56..60])
    }

    pub fn pm1b_evt_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[60..64])
    }

    pub fn pm1a_cnt_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[64..68])
    }

    pub fn pm1b_cnt_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[68..72])
    }

    pub fn pm2_cnt_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[72..76])
    }

    pub fn pm_tmr_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[76..80])
    }

    pub fn gpe0_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[80..84])
    }

    pub fn gpe1_blk(&self) -> u32 {
        le_u32(&self.table.bytes()[84..88])
    }

    pub fn pm1_evt_len(&self) -> u8 {
        self.table.bytes()[88]
    }

    pub fn pm1_cnt_len(&self) -> u8 {
        self.table.bytes()[89]
    }

    pub fn pm2_cnt_len(&self) -> u8 {
        self.table.bytes()[90]
    }

    pub fn pm_tmr_len(&self) -> u8 {
        self.table.bytes()[91]
    }

    pub fn gpe0_blk_len(&self) -> u8 {
        self.table.bytes()[92]
    }

    pub fn gpe1_blk_len(&self) -> u8 {
        self.table.bytes()[93]
    }

    pub fn cst_cnt(&self) -> u8 {
        self.table.bytes()[95]
    }

    pub fn flags(&self) -> u32 {
        le_u32(&self.table.bytes()[112..116])
    }

    pub fn reset_reg_supported(&self) -> bool {
        self.flags() & FADT_FLAG_RESET_REG_SUP != 0
    }

    pub fn hardware_reduced(&self) -> bool {
        self.flags() & FADT_FLAG_HW_REDUCED_ACPI != 0
    }

    pub fn reset_reg(&self) -> Option<GenericAddress> {
        self.gas_at(116)
    }

    pub fn reset_value(&self) -> Option<u8> {
        self.table.bytes().get(128).copied()
    }

    pub fn x_pm1a_evt_blk(&self) -> Option<GenericAddress> {
        self.gas_at(148)
    }

    pub fn x_pm1b_evt_blk(&self) -> Option<GenericAddress> {
        self.gas_at(160)
    }

    pub fn x_pm1a_cnt_blk(&self) -> Option<GenericAddress> {
        self.gas_at(172)
    }

    pub fn x_pm1b_cnt_blk(&self) -> Option<GenericAddress> {
        self.gas_at(184)
    }

    pub fn x_pm_tmr_blk(&self) -> Option<GenericAddress> {
        self.gas_at(208)
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn x_gpe0_blk(&self) -> Option<GenericAddress> {
        self.gas_at(220)
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn x_gpe1_blk(&self) -> Option<GenericAddress> {
        self.gas_at(232)
    }

    pub fn sleep_control_reg(&self) -> Option<GenericAddress> {
        self.gas_at(244)
    }

    pub fn sleep_status_reg(&self) -> Option<GenericAddress> {
        self.gas_at(256)
    }

    /// Preferred PM1a control register: `X_PM1a_CNT_BLK` when present and non-zero,
    /// falling back to the legacy 32-bit I/O port `PM1a_CNT_BLK`.
    pub fn effective_pm1a_cnt(&self) -> Option<GenericAddress> {
        if let Some(gas) = self.x_pm1a_cnt_blk()
            && gas.is_present()
        {
            return Some(gas);
        }
        let port = self.pm1a_cnt_blk();
        let width = self.pm1_cnt_len().saturating_mul(8).max(16);
        (port != 0).then_some(GenericAddress::system_io(port, width))
    }

    /// Preferred PM1b control register: `X_PM1b_CNT_BLK` when present and non-zero,
    /// falling back to the legacy 32-bit I/O port `PM1b_CNT_BLK`.
    pub fn effective_pm1b_cnt(&self) -> Option<GenericAddress> {
        if let Some(gas) = self.x_pm1b_cnt_blk()
            && gas.is_present()
        {
            return Some(gas);
        }
        let port = self.pm1b_cnt_blk();
        let width = self.pm1_cnt_len().saturating_mul(8).max(16);
        (port != 0).then_some(GenericAddress::system_io(port, width))
    }

    pub fn dsdt(&self) -> Result<Option<Table>, AcpiError> {
        let Some(physical) = self.dsdt_phys() else {
            return Ok(None);
        };
        let table = read_table(physical)?;
        if table.signature() != b"DSDT" {
            return Err(AcpiError::Signature);
        }
        Ok(Some(table))
    }
}

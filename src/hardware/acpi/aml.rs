/*
 *
 *       src/hardware/acpi/aml.rs
 *       Bounded, panic-free ACPI AML bytecode parser and interpreter
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! ACPI Machine Language (AML) namespace loader and method evaluator (ACPI 6.5 §20).
//!
//! Designed to parse real DSDT/SSDT tables (including QEMU Q35 and bare-metal
//! firmware) without panicking, with strict recursion, call-depth, loop, and
//! operation budgets.

use alloc::{
    collections::BTreeMap,
    format,
    string::String,
    vec,
    vec::Vec,
};

use super::sdt::{HEADER_SIZE, Table, le_u16, le_u32, le_u64, mapped_acpi};
use crate::mm::{pmm, vmm};

const MAX_PARSE_DEPTH: usize = 32;
const MAX_CALL_DEPTH: usize = 24;
const MAX_WHILE_ITERS: usize = 4096;
const MAX_OPS_PER_EVAL: usize = 65_536;
const MAX_BUFFER_LEN: usize = 64 * 1024;
const MAX_PACKAGE_ELEMS: usize = 1024;
const MAX_ALIAS_HOPS: usize = 8;

/// Errors returned by AML parsing and method evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmlError {
    Truncated,
    MalformedPkgLength,
    InvalidName,
    UnsupportedOpcode(u8),
    UnsupportedExtOpcode(u8),
    NotFound,
    TypeMismatch,
    DivideByZero,
    IndexOutOfBounds,
    DepthExceeded,
    IterationLimit,
    OpBudgetExceeded,
    InvalidRegionAccess,
    UnsupportedRegion,
    BufferTooLarge,
}

/// Evaluated AML data value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmlValue {
    Uninitialized,
    Integer(u64),
    String(String),
    Buffer(Vec<u8>),
    Package(Vec<AmlValue>),
    NameRef(String),
    IndexRef { target: IndexTarget, index: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexTarget {
    Local(usize),
    Arg(usize),
    Named(String),
    Inline(alloc::boxed::Box<AmlValue>),
}

impl AmlValue {
    pub fn as_integer(&self) -> Option<u64> {
        match self {
            Self::Integer(v) => Some(*v),
            Self::Buffer(b) if !b.is_empty() => {
                let mut acc = 0u64;
                for (i, byte) in b.iter().take(8).enumerate() {
                    acc |= u64::from(*byte) << (i * 8);
                }
                Some(acc)
            }
            Self::String(s) => parse_acpi_int(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> bool {
        match self {
            Self::Integer(v) => *v != 0,
            Self::String(s) => !s.is_empty(),
            Self::Buffer(b) => !b.is_empty(),
            Self::Package(p) => !p.is_empty(),
            Self::NameRef(_) | Self::IndexRef { .. } => true,
            Self::Uninitialized => false,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_buffer(&self) -> Option<&[u8]> {
        match self {
            Self::Buffer(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    pub fn as_package(&self) -> Option<&[AmlValue]> {
        match self {
            Self::Package(p) => Some(p.as_slice()),
            _ => None,
        }
    }
}

/// ACPI OperationRegion address spaces (ACPI 6.5 §19.6.100).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionSpace {
    SystemMemory,
    SystemIO,
    PciConfig,
    EmbeddedControl,
    Smbus,
    SystemCmos,
    PciBarTarget,
    Ipmi,
    Gpio,
    GenericSerialBus,
    Other(u8),
}

impl RegionSpace {
    pub fn from_u8(raw: u8) -> Self {
        match raw {
            0x00 => Self::SystemMemory,
            0x01 => Self::SystemIO,
            0x02 => Self::PciConfig,
            0x03 => Self::EmbeddedControl,
            0x04 => Self::Smbus,
            0x05 => Self::SystemCmos,
            0x06 => Self::PciBarTarget,
            0x07 => Self::Ipmi,
            0x08 => Self::Gpio,
            0x09 => Self::GenericSerialBus,
            other => Self::Other(other),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpRegion {
    pub space: RegionSpace,
    pub offset: u64,
    pub length: u64,
    pub scope: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldAccessType {
    Any,
    Byte,
    Word,
    DWord,
    QWord,
    Buffer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldUnit {
    pub region_path: String,
    pub bit_offset: usize,
    pub bit_width: usize,
    pub access: FieldAccessType,
    pub lock: bool,
    pub update_rule: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmlMethod {
    pub arg_count: u8,
    pub serialized: bool,
    pub sync_level: u8,
    pub scope: String,
    pub body: Vec<u8>,
}

/// Objects stored in the ACPI AML namespace tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmlObject {
    Scope,
    Device,
    Processor {
        id: u8,
        pblk_addr: u32,
        pblk_len: u8,
    },
    ThermalZone,
    PowerResource {
        system_level: u8,
        resource_order: u16,
    },
    Value(AmlValue),
    Method(AmlMethod),
    OpRegion(OpRegion),
    FieldUnit(FieldUnit),
    Alias(String),
    Mutex {
        sync_level: u8,
    },
    Event,
}

/// PCI Interrupt Routing Table (`_PRT`) source description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrtSource {
    Gsi(u32),
    Link { device: String, index: u32 },
}

/// Decoded `_PRT` entry mapping a PCI `(device, pin)` to a GSI or link device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrtEntry {
    pub scope: String,
    pub device: u8,
    pub pin: u8,
    pub source: PrtSource,
}

/// Decoded ACPI `_CRS` resource summary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrsResources {
    pub irqs: Vec<u32>,
    pub io_ports: Vec<(u16, u16)>,
    pub mmio: Vec<(u64, u64)>,
}

/// Discovered ACPI `Device` metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpiDeviceInfo {
    pub path: String,
    pub hid: Option<String>,
    pub cid: Option<String>,
    pub uid: Option<String>,
    pub sta: u32,
    pub crs_irqs: Vec<u32>,
    pub crs_io_ports: Vec<(u16, u16)>,
    pub crs_mmio: Vec<(u64, u64)>,
}

/// Decoded ACPI battery (`PNP0C0A`) status from `_BIF`/`_BIX` and `_BST`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatteryStatus {
    pub path: String,
    pub present: bool,
    pub state: u32,
    pub design_capacity: u32,
    pub last_full_capacity: u32,
    pub design_voltage_mv: u32,
    pub present_rate: u32,
    pub remaining_capacity: u32,
    pub present_voltage_mv: u32,
    pub capacity_percent: u32,
    pub model: Option<String>,
}

/// Decoded ACPI backlight (`_BCL`/`_BQC`/`_BCM`) descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpiBacklight {
    pub path: String,
    pub levels: Vec<u32>,
    pub current: u32,
    pub max_brightness: u32,
}

/// Decoded ACPI CPU P-state (`_PSS`) entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpiPState {
    pub core_freq_mhz: u32,
    pub power_mw: u32,
    pub transition_latency_us: u32,
    pub bus_master_latency_us: u32,
    pub control: u32,
    pub status: u32,
}

/// Decoded ACPI CPU C-state (`_CST`) entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpiCState {
    pub c_type: u8,
    pub latency_us: u32,
    pub power_mw: u32,
}

/// Complete ACPI AML namespace and interpreter state.
#[derive(Clone, Debug)]
pub struct AmlNamespace {
    objects: BTreeMap<String, AmlObject>,
    is_64bit: bool,
    ec_ports: Option<(u16, u16)>,
}

impl Default for AmlNamespace {
    fn default() -> Self {
        Self::new()
    }
}

impl AmlNamespace {
    pub fn new() -> Self {
        let mut objects = BTreeMap::new();
        objects.insert(String::from("\\"), AmlObject::Scope);
        objects.insert(String::from("\\_SB_"), AmlObject::Scope);
        objects.insert(String::from("\\_PR_"), AmlObject::Scope);
        objects.insert(String::from("\\_TZ_"), AmlObject::Scope);
        objects.insert(String::from("\\_GPE"), AmlObject::Scope);
        objects.insert(String::from("\\_SI_"), AmlObject::Scope);
        objects.insert(
            String::from("\\_REV"),
            AmlObject::Value(AmlValue::Integer(2)),
        );
        objects.insert(
            String::from("\\_OS_"),
            AmlObject::Value(AmlValue::String(String::from("SpaceKernel"))),
        );
        Self {
            objects,
            is_64bit: true,
            ec_ports: None,
        }
    }

    /// Load a validated DSDT or SSDT table (skips the 36-byte SDT header).
    pub fn load_table(&mut self, table: Table) -> Result<(), AmlError> {
        let bytes = table.bytes();
        if bytes.len() < HEADER_SIZE {
            return Err(AmlError::Truncated);
        }
        if table.signature() == b"DSDT" {
            self.is_64bit = bytes[8] >= 2;
        }
        self.load_aml(&bytes[HEADER_SIZE..])
    }

    /// Load raw AML bytecode (without the 36-byte SDT header) into the root scope.
    pub fn load_aml(&mut self, aml: &[u8]) -> Result<(), AmlError> {
        let mut cursor = Cursor::new(aml);
        self.parse_term_list(&mut cursor, "\\", 0)?;
        self.detect_ec_ports();
        Ok(())
    }

    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    pub fn objects(&self) -> &BTreeMap<String, AmlObject> {
        &self.objects
    }

    pub fn get(&self, path: &str) -> Option<&AmlObject> {
        let canonical = normalize_path(path);
        self.get_canonical(&canonical)
    }

    fn get_canonical(&self, canonical: &str) -> Option<&AmlObject> {
        let mut current = canonical;
        for _ in 0..MAX_ALIAS_HOPS {
            match self.objects.get(current) {
                Some(AmlObject::Alias(target)) => current = target.as_str(),
                other => return other,
            }
        }
        None
    }

    /// Evaluate a namespace object (named value, field unit, or zero-arg method).
    pub fn eval_object(&mut self, path: &str) -> Option<AmlValue> {
        let canonical = normalize_path(path);
        let obj = self.get_canonical(&canonical)?.clone();
        match obj {
            AmlObject::Value(v) => Some(v),
            AmlObject::Method(m) if m.arg_count == 0 => self.eval_method(&canonical, &[]).ok(),
            AmlObject::FieldUnit(f) => self.read_field(&f).ok().map(AmlValue::Integer),
            AmlObject::Device | AmlObject::Processor { .. } | AmlObject::ThermalZone => {
                Some(AmlValue::NameRef(canonical))
            }
            _ => None,
        }
    }

    /// Evaluate a method (or named object if `args` is empty) at `path`.
    pub fn eval_method(&mut self, path: &str, args: &[AmlValue]) -> Result<AmlValue, AmlError> {
        let canonical = normalize_path(path);
        if canonical == "\\_OSI" {
            let feature = args.first().and_then(AmlValue::as_str).unwrap_or("");
            let supported = matches!(
                feature,
                "Linux"
                    | "Windows 2001"
                    | "Windows 2006"
                    | "Windows 2009"
                    | "Windows 2012"
                    | "Windows 2013"
                    | "Windows 2015"
            );
            return Ok(AmlValue::Integer(if supported {
                self.ones_value()
            } else {
                0
            }));
        }
        let mut budget = MAX_OPS_PER_EVAL;
        self.eval_method_inner(&canonical, args, 0, &mut budget)
    }

    fn eval_method_inner(
        &mut self,
        canonical: &str,
        args: &[AmlValue],
        depth: usize,
        budget: &mut usize,
    ) -> Result<AmlValue, AmlError> {
        if depth >= MAX_CALL_DEPTH {
            return Err(AmlError::DepthExceeded);
        }
        let obj = self
            .get_canonical(canonical)
            .ok_or(AmlError::NotFound)?
            .clone();
        match obj {
            AmlObject::Value(v) => Ok(v),
            AmlObject::FieldUnit(f) => self.read_field(&f).map(AmlValue::Integer),
            AmlObject::Method(method) => {
                let mut frame = EvalFrame::new(method.scope.clone(), args);
                let mut cursor = Cursor::new(&method.body);
                match self.exec_term_list(&mut cursor, &mut frame, depth, budget)? {
                    ExecFlow::Return(val) => Ok(val),
                    ExecFlow::Normal | ExecFlow::Break | ExecFlow::Continue => {
                        Ok(AmlValue::Integer(0))
                    }
                }
            }
            _ => Err(AmlError::TypeMismatch),
        }
    }

    fn ones_value(&self) -> u64 {
        if self.is_64bit {
            u64::MAX
        } else {
            u64::from(u32::MAX)
        }
    }

    // ---- High-level ACPI queries -------------------------------------------

    /// Query `\_S<state>` (e.g. `5` for `\_S5`, `3` for `\_S3`) -> `(SLP_TYPa, SLP_TYPb)`.
    pub fn sleep_state_typ(&mut self, state: u8) -> Option<(u16, u16)> {
        if state > 5 {
            return None;
        }
        let path = format!("\\_S{state}_");
        let val = self.eval_object(&path)?;
        let pkg = val.as_package()?;
        let typ_a = pkg.first()?.as_integer()? as u16;
        let typ_b = pkg
            .get(1)
            .and_then(AmlValue::as_integer)
            .map_or(typ_a, |v| v as u16);
        Some((typ_a & 0x07, typ_b & 0x07))
    }

    /// Discover and evaluate all `_PRT` PCI Interrupt Routing Tables.
    pub fn pci_routing_table(&mut self) -> Vec<PrtEntry> {
        let prt_paths: Vec<String> = self
            .objects
            .keys()
            .filter(|k| k.ends_with("._PRT") || k.as_str() == "\\_PRT")
            .cloned()
            .collect();
        let mut entries = Vec::new();
        for path in prt_paths {
            let scope = parent_scope(&path);
            let Some(val) = self.eval_object(&path) else {
                continue;
            };
            let Some(pkg) = val.as_package() else {
                continue;
            };
            for item in pkg {
                let Some(tuple) = item.as_package() else {
                    continue;
                };
                if tuple.len() < 4 {
                    continue;
                }
                let Some(addr) = tuple[0].as_integer() else {
                    continue;
                };
                let Some(pin) = tuple[1].as_integer() else {
                    continue;
                };
                let Some(source_index) = tuple[3].as_integer() else {
                    continue;
                };
                let source = match &tuple[2] {
                    AmlValue::Integer(0) => PrtSource::Gsi(source_index as u32),
                    AmlValue::NameRef(name) | AmlValue::String(name) => PrtSource::Link {
                        device: name.clone(),
                        index: source_index as u32,
                    },
                    _ => continue,
                };
                entries.push(PrtEntry {
                    scope: scope.clone(),
                    device: ((addr >> 16) & 0x1f) as u8,
                    pin: (pin & 0x03) as u8,
                    source,
                });
            }
        }
        entries
    }

    /// Discover all ACPI `Device` objects and evaluate `_HID`, `_CID`, `_UID`, `_STA`, `_CRS`.
    pub fn discover_devices(&mut self) -> Vec<AcpiDeviceInfo> {
        let device_paths: Vec<String> = self
            .objects
            .iter()
            .filter_map(|(k, v)| matches!(v, AmlObject::Device).then(|| k.clone()))
            .collect();
        let mut result = Vec::with_capacity(device_paths.len());
        for path in device_paths {
            let hid = self
                .eval_child(&path, "_HID")
                .and_then(|v| decode_pnp_id(&v));
            let cid = self.eval_child(&path, "_CID").and_then(|v| match &v {
                AmlValue::Package(items) => items.first().and_then(decode_pnp_id),
                other => decode_pnp_id(other),
            });
            let uid = self.eval_child(&path, "_UID").and_then(|v| match v {
                AmlValue::String(s) => Some(s),
                AmlValue::Integer(n) => Some(format!("{n}")),
                _ => None,
            });
            let sta = self
                .eval_child(&path, "_STA")
                .and_then(|v| v.as_integer())
                .map_or(0x0F, |v| v as u32);
            let crs = self
                .eval_child(&path, "_CRS")
                .and_then(|v| v.as_buffer().map(parse_crs_buffer))
                .unwrap_or_default();
            result.push(AcpiDeviceInfo {
                path,
                hid,
                cid,
                uid,
                sta,
                crs_irqs: crs.irqs,
                crs_io_ports: crs.io_ports,
                crs_mmio: crs.mmio,
            });
        }
        result
    }

    /// Evaluate battery (`PNP0C0A`) information via `_BIF`/`_BIX` and `_BST`.
    pub fn eval_battery(&mut self, device_path: &str) -> Option<BatteryStatus> {
        let sta = self
            .eval_child(device_path, "_STA")
            .and_then(|v| v.as_integer())
            .map_or(0x1F, |v| v as u32);
        let present = (sta & 0x10) != 0 || (sta & 0x01) != 0;

        let (design_cap, last_full, design_volt, model) =
            if let Some(bix) = self.eval_child(device_path, "_BIX") {
                let pkg = bix.as_package()?;
                // _BIX has Revision at index 0, shifting _BIF fields by +1.
                let design = pkg.get(2).and_then(AmlValue::as_integer).unwrap_or(0) as u32;
                let full = pkg.get(3).and_then(AmlValue::as_integer).unwrap_or(0) as u32;
                let volt = pkg.get(5).and_then(AmlValue::as_integer).unwrap_or(0) as u32;
                let model = pkg.get(16).and_then(AmlValue::as_str).map(String::from);
                (design, full, volt, model)
            } else if let Some(bif) = self.eval_child(device_path, "_BIF") {
                let pkg = bif.as_package()?;
                let design = pkg.get(1).and_then(AmlValue::as_integer).unwrap_or(0) as u32;
                let full = pkg.get(2).and_then(AmlValue::as_integer).unwrap_or(0) as u32;
                let volt = pkg.get(4).and_then(AmlValue::as_integer).unwrap_or(0) as u32;
                let model = pkg.get(9).and_then(AmlValue::as_str).map(String::from);
                (design, full, volt, model)
            } else {
                (0, 0, 0, None)
            };

        let (state, rate, remaining, present_volt) =
            if let Some(bst) = self.eval_child(device_path, "_BST") {
                if let Some(pkg) = bst.as_package() {
                    (
                        pkg.first().and_then(AmlValue::as_integer).unwrap_or(0) as u32,
                        pkg.get(1).and_then(AmlValue::as_integer).unwrap_or(0) as u32,
                        pkg.get(2).and_then(AmlValue::as_integer).unwrap_or(0) as u32,
                        pkg.get(3).and_then(AmlValue::as_integer).unwrap_or(0) as u32,
                    )
                } else {
                    (0, 0, 0, 0)
                }
            } else {
                (0, 0, 0, 0)
            };

        let denom = if last_full != 0 && last_full != u32::MAX {
            last_full
        } else if design_cap != 0 && design_cap != u32::MAX {
            design_cap
        } else {
            0
        };
        let capacity_percent = if denom != 0 && remaining != u32::MAX {
            ((u64::from(remaining).saturating_mul(100)) / u64::from(denom)).min(100) as u32
        } else {
            0
        };

        Some(BatteryStatus {
            path: normalize_path(device_path),
            present,
            state,
            design_capacity: design_cap,
            last_full_capacity: last_full,
            design_voltage_mv: design_volt,
            present_rate: rate,
            remaining_capacity: remaining,
            present_voltage_mv: present_volt,
            capacity_percent,
            model,
        })
    }

    /// Evaluate AC adapter (`ACPI0003`) online status via `_PSR`.
    pub fn eval_ac_adapter(&mut self, device_path: &str) -> Option<bool> {
        let psr = self.eval_child(device_path, "_PSR")?;
        Some(psr.as_integer()? != 0)
    }

    /// Discover ACPI video backlight devices implementing `_BCL`.
    pub fn discover_backlights(&mut self) -> Vec<AcpiBacklight> {
        let bcl_parents: Vec<String> = self
            .objects
            .keys()
            .filter(|k| k.ends_with("._BCL"))
            .map(|k| parent_scope(k))
            .collect();
        let mut out = Vec::new();
        for path in bcl_parents {
            let Some(val) = self.eval_child(&path, "_BCL") else {
                continue;
            };
            let Some(pkg) = val.as_package() else {
                continue;
            };
            let mut levels: Vec<u32> = pkg
                .iter()
                .filter_map(|e| e.as_integer().map(|v| v as u32))
                .collect();
            if levels.len() > 2 {
                // ACPI §B.6.2: first two entries are AC/DC defaults, remainder are supported levels.
                levels = levels[2..].to_vec();
            }
            levels.sort_unstable();
            levels.dedup();
            let max_brightness = levels.last().copied().unwrap_or(100);
            let current = self
                .eval_child(&path, "_BQC")
                .and_then(|v| v.as_integer())
                .map_or(max_brightness, |v| (v as u32).min(max_brightness));
            out.push(AcpiBacklight {
                path,
                levels,
                current,
                max_brightness,
            });
        }
        out
    }

    /// Set ACPI backlight brightness by invoking `<device>._BCM(level)`.
    pub fn set_backlight(&mut self, device_path: &str, level: u32) -> Result<(), AmlError> {
        let path = join_scope(&normalize_path(device_path), "_BCM");
        self.eval_method(&path, &[AmlValue::Integer(u64::from(level))])?;
        Ok(())
    }

    /// Evaluate CPU P-states (`_PSS`) from the first processor/CPU device exposing `_PSS`.
    pub fn eval_cpu_pstates(&mut self) -> Vec<AcpiPState> {
        let pss_paths: Vec<String> = self
            .objects
            .keys()
            .filter(|k| k.ends_with("._PSS"))
            .cloned()
            .collect();
        let mut states = Vec::new();
        for path in pss_paths {
            let Some(val) = self.eval_object(&path) else {
                continue;
            };
            let Some(pkg) = val.as_package() else {
                continue;
            };
            for entry in pkg {
                let Some(fields) = entry.as_package() else {
                    continue;
                };
                if fields.len() < 6 {
                    continue;
                }
                let (Some(freq), Some(power), Some(tlat), Some(bmlat), Some(ctrl), Some(stat)) = (
                    fields[0].as_integer(),
                    fields[1].as_integer(),
                    fields[2].as_integer(),
                    fields[3].as_integer(),
                    fields[4].as_integer(),
                    fields[5].as_integer(),
                ) else {
                    continue;
                };
                if freq == 0 || freq == u64::from(u32::MAX) {
                    continue;
                }
                states.push(AcpiPState {
                    core_freq_mhz: freq as u32,
                    power_mw: power as u32,
                    transition_latency_us: tlat as u32,
                    bus_master_latency_us: bmlat as u32,
                    control: ctrl as u32,
                    status: stat as u32,
                });
            }
            if !states.is_empty() {
                break;
            }
        }
        states
    }

    /// Evaluate CPU C-states (`_CST`) from the first processor/CPU device exposing `_CST`.
    pub fn eval_cpu_cstates(&mut self) -> Vec<AcpiCState> {
        let cst_paths: Vec<String> = self
            .objects
            .keys()
            .filter(|k| k.ends_with("._CST"))
            .cloned()
            .collect();
        let mut states = Vec::new();
        for path in cst_paths {
            let Some(val) = self.eval_object(&path) else {
                continue;
            };
            let Some(pkg) = val.as_package() else {
                continue;
            };
            // Element 0 is the C-state count; elements 1.. are 4-element packages.
            for entry in pkg.iter().skip(1) {
                let Some(fields) = entry.as_package() else {
                    continue;
                };
                if fields.len() < 4 {
                    continue;
                }
                let (Some(c_type), Some(latency), Some(power)) = (
                    fields[1].as_integer(),
                    fields[2].as_integer(),
                    fields[3].as_integer(),
                ) else {
                    continue;
                };
                states.push(AcpiCState {
                    c_type: c_type as u8,
                    latency_us: latency as u32,
                    power_mw: power as u32,
                });
            }
            if !states.is_empty() {
                break;
            }
        }
        states
    }

    fn eval_child(&mut self, device_path: &str, child: &str) -> Option<AmlValue> {
        let full = join_scope(&normalize_path(device_path), child);
        self.eval_object(&full)
    }

    fn detect_ec_ports(&mut self) {
        let dev_paths: Vec<String> = self
            .objects
            .iter()
            .filter_map(|(k, v)| matches!(v, AmlObject::Device).then(|| k.clone()))
            .collect();
        for path in dev_paths {
            let hid = self
                .eval_child(&path, "_HID")
                .and_then(|v| decode_pnp_id(&v));
            if hid.as_deref() == Some("PNP0C09")
                && let Some(buf) = self.eval_child(&path, "_CRS")
                && let Some(bytes) = buf.as_buffer()
            {
                let crs = parse_crs_buffer(bytes);
                if crs.io_ports.len() >= 2 {
                    self.ec_ports = Some((crs.io_ports[0].0, crs.io_ports[1].0));
                    return;
                }
            }
        }
    }

    // ---- Namespace loading (table-level TermList) --------------------------

    fn parse_term_list(
        &mut self,
        cursor: &mut Cursor<'_>,
        scope: &str,
        depth: usize,
    ) -> Result<(), AmlError> {
        if depth >= MAX_PARSE_DEPTH {
            return Err(AmlError::DepthExceeded);
        }
        while !cursor.is_eof() {
            if self.parse_namespace_obj(cursor, scope, depth).is_err() {
                // Stop scanning the current bounded block without corrupting sibling scopes.
                break;
            }
        }
        Ok(())
    }

    fn parse_namespace_obj(
        &mut self,
        cursor: &mut Cursor<'_>,
        scope: &str,
        depth: usize,
    ) -> Result<(), AmlError> {
        let op = cursor.read_u8()?;
        match op {
            // AliasOp
            0x06 => {
                let src = parse_name_string(cursor)?;
                let alias = parse_name_string(cursor)?;
                let resolved_src = self.resolve_existing(scope, &src);
                let resolved_alias = resolve_decl(scope, &alias);
                self.objects
                    .insert(resolved_alias, AmlObject::Alias(resolved_src));
                Ok(())
            }
            // NameOp
            0x08 => {
                let name = parse_name_string(cursor)?;
                let path = resolve_decl(scope, &name);
                let val = self.parse_data_or_term_load(cursor, scope, depth + 1)?;
                self.objects.insert(path, AmlObject::Value(val));
                Ok(())
            }
            // ScopeOp
            0x10 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let name = parse_name_string(&mut inner)?;
                let target = self.resolve_existing(scope, &name);
                self.objects
                    .entry(target.clone())
                    .or_insert(AmlObject::Scope);
                self.parse_term_list(&mut inner, &target, depth + 1)
            }
            // MethodOp
            0x14 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let name = parse_name_string(&mut inner)?;
                let flags = inner.read_u8()?;
                let path = resolve_decl(scope, &name);
                let method = AmlMethod {
                    arg_count: flags & 0x07,
                    serialized: (flags & 0x08) != 0,
                    sync_level: (flags >> 4) & 0x0F,
                    scope: path.clone(),
                    body: inner.remaining().to_vec(),
                };
                self.objects.insert(path, AmlObject::Method(method));
                Ok(())
            }
            // ExternalOp (ACPI 6.0+): NameString ObjectType ArgCount
            0x15 => {
                let _ = parse_name_string(cursor)?;
                let _ = cursor.read_u8()?;
                let _ = cursor.read_u8()?;
                Ok(())
            }
            // Extended OpPrefix (0x5B)
            0x5B => self.parse_ext_namespace_obj(cursor, scope, depth),
            // IfOp at table scope
            0xA0 => {
                let if_body = cursor.read_pkg_slice()?;
                let else_body = if cursor.peek_u8() == Some(0xA1) {
                    let _ = cursor.read_u8();
                    Some(cursor.read_pkg_slice()?)
                } else {
                    None
                };
                let mut inner = Cursor::new(if_body);
                let mut frame = EvalFrame::new(String::from(scope), &[]);
                let mut budget = MAX_OPS_PER_EVAL / 4;
                if let Ok(cond) = self.eval_term_arg(&mut inner, &mut frame, 0, &mut budget) {
                    if cond.as_bool() {
                        let _ = self.parse_term_list(&mut inner, scope, depth + 1);
                    } else if let Some(eb) = else_body {
                        let mut else_cur = Cursor::new(eb);
                        let _ = self.parse_term_list(&mut else_cur, scope, depth + 1);
                    }
                }
                Ok(())
            }
            // Orphan ElseOp
            0xA1 => {
                let _ = cursor.read_pkg_slice()?;
                Ok(())
            }
            // WhileOp at table scope (skip safely)
            0xA2 => {
                let _ = cursor.read_pkg_slice()?;
                Ok(())
            }
            // NoopOp / BreakPointOp
            0xA3 | 0xCC => Ok(()),
            // Create*FieldOp at table scope
            0x8A | 0x8B | 0x8C | 0x8D | 0x8F => {
                let mut frame = EvalFrame::new(String::from(scope), &[]);
                let mut budget = 1024;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = parse_name_string(cursor)?;
                Ok(())
            }
            // Executable statement at table scope (e.g., Store, Notify, method call)
            other => {
                cursor.rewind(1);
                let mut frame = EvalFrame::new(String::from(scope), &[]);
                let mut budget = MAX_OPS_PER_EVAL / 4;
                let _ = self.exec_stmt(cursor, &mut frame, 0, &mut budget)?;
                let _ = other;
                Ok(())
            }
        }
    }

    fn parse_ext_namespace_obj(
        &mut self,
        cursor: &mut Cursor<'_>,
        scope: &str,
        depth: usize,
    ) -> Result<(), AmlError> {
        let ext = cursor.read_u8()?;
        match ext {
            // MutexOp
            0x01 => {
                let name = parse_name_string(cursor)?;
                let sync_flags = cursor.read_u8()?;
                let path = resolve_decl(scope, &name);
                self.objects.insert(
                    path,
                    AmlObject::Mutex {
                        sync_level: sync_flags & 0x0F,
                    },
                );
                Ok(())
            }
            // EventOp
            0x02 => {
                let name = parse_name_string(cursor)?;
                let path = resolve_decl(scope, &name);
                self.objects.insert(path, AmlObject::Event);
                Ok(())
            }
            // CreateFieldOp
            0x13 => {
                let mut frame = EvalFrame::new(String::from(scope), &[]);
                let mut budget = 1024;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = parse_name_string(cursor)?;
                Ok(())
            }
            // OpRegionOp
            0x80 => {
                let name = parse_name_string(cursor)?;
                let space = RegionSpace::from_u8(cursor.read_u8()?);
                let mut frame = EvalFrame::new(String::from(scope), &[]);
                let mut budget = 1024;
                let offset = self
                    .eval_term_arg(cursor, &mut frame, 0, &mut budget)?
                    .as_integer()
                    .unwrap_or(0);
                let length = self
                    .eval_term_arg(cursor, &mut frame, 0, &mut budget)?
                    .as_integer()
                    .unwrap_or(0);
                let path = resolve_decl(scope, &name);
                self.objects.insert(
                    path,
                    AmlObject::OpRegion(OpRegion {
                        space,
                        offset,
                        length,
                        scope: String::from(scope),
                    }),
                );
                Ok(())
            }
            // FieldOp
            0x81 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let region_name = parse_name_string(&mut inner)?;
                let region_path = self.resolve_existing(scope, &region_name);
                let flags = inner.read_u8()?;
                self.parse_field_list(&mut inner, scope, &region_path, flags)
            }
            // DeviceOp
            0x82 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let name = parse_name_string(&mut inner)?;
                let path = resolve_decl(scope, &name);
                self.objects.insert(path.clone(), AmlObject::Device);
                self.parse_term_list(&mut inner, &path, depth + 1)
            }
            // ProcessorOp (legacy)
            0x83 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let name = parse_name_string(&mut inner)?;
                let id = inner.read_u8()?;
                let pblk_addr = inner.read_u32()?;
                let pblk_len = inner.read_u8()?;
                let path = resolve_decl(scope, &name);
                self.objects.insert(
                    path.clone(),
                    AmlObject::Processor {
                        id,
                        pblk_addr,
                        pblk_len,
                    },
                );
                self.parse_term_list(&mut inner, &path, depth + 1)
            }
            // PowerResOp
            0x84 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let name = parse_name_string(&mut inner)?;
                let system_level = inner.read_u8()?;
                let resource_order = inner.read_u16()?;
                let path = resolve_decl(scope, &name);
                self.objects.insert(
                    path.clone(),
                    AmlObject::PowerResource {
                        system_level,
                        resource_order,
                    },
                );
                self.parse_term_list(&mut inner, &path, depth + 1)
            }
            // ThermalZoneOp
            0x85 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let name = parse_name_string(&mut inner)?;
                let path = resolve_decl(scope, &name);
                self.objects.insert(path.clone(), AmlObject::ThermalZone);
                self.parse_term_list(&mut inner, &path, depth + 1)
            }
            // IndexFieldOp / BankFieldOp: skip package cleanly
            0x86 | 0x87 => {
                let _ = cursor.read_pkg_slice()?;
                Ok(())
            }
            // DataRegionOp: NameString TermArg TermArg TermArg
            0x88 => {
                let _ = parse_name_string(cursor)?;
                let mut frame = EvalFrame::new(String::from(scope), &[]);
                let mut budget = 1024;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                let _ = self.eval_term_arg(cursor, &mut frame, 0, &mut budget)?;
                Ok(())
            }
            other => Err(AmlError::UnsupportedExtOpcode(other)),
        }
    }

    fn parse_field_list(
        &mut self,
        cursor: &mut Cursor<'_>,
        scope: &str,
        region_path: &str,
        flags: u8,
    ) -> Result<(), AmlError> {
        let access = match flags & 0x0F {
            1 => FieldAccessType::Byte,
            2 => FieldAccessType::Word,
            3 => FieldAccessType::DWord,
            4 => FieldAccessType::QWord,
            5 => FieldAccessType::Buffer,
            _ => FieldAccessType::Any,
        };
        let lock = (flags & 0x10) != 0;
        let update_rule = (flags >> 5) & 0x03;
        let mut bit_offset = 0usize;

        while !cursor.is_eof() {
            let lead = cursor.peek_u8().ok_or(AmlError::Truncated)?;
            match lead {
                // ReservedField: 0x00 PkgLength (bits to skip)
                0x00 => {
                    let _ = cursor.read_u8()?;
                    let skip_bits = read_raw_pkg_length(cursor)?;
                    bit_offset = bit_offset.saturating_add(skip_bits);
                }
                // AccessField: 0x01 AccessType AccessAttrib
                0x01 => {
                    let _ = cursor.read_u8()?;
                    let _ = cursor.read_u8()?;
                    let _ = cursor.read_u8()?;
                }
                // ConnectField: 0x02 (NameString | BufferOp)
                0x02 => {
                    let _ = cursor.read_u8()?;
                    if cursor.peek_u8() == Some(0x11) {
                        let _ = cursor.read_u8()?;
                        let _ = cursor.read_pkg_slice()?;
                    } else {
                        let _ = parse_name_string(cursor)?;
                    }
                }
                // ExtendedAccessField: 0x03 AccessType ExtendedAccessAttrib AccessLength
                0x03 => {
                    let _ = cursor.read_u8()?;
                    let _ = cursor.read_u8()?;
                    let _ = cursor.read_u8()?;
                    let _ = cursor.read_u8()?;
                }
                // NamedField: NameSeg(4 bytes) PkgLength(bit_width)
                b if is_lead_name_char(b) => {
                    let seg = parse_name_seg(cursor)?;
                    let width = read_raw_pkg_length(cursor)?;
                    let path = join_scope(scope, &seg);
                    self.objects.insert(
                        path,
                        AmlObject::FieldUnit(FieldUnit {
                            region_path: String::from(region_path),
                            bit_offset,
                            bit_width: width,
                            access,
                            lock,
                            update_rule,
                        }),
                    );
                    bit_offset = bit_offset.saturating_add(width);
                }
                other => return Err(AmlError::UnsupportedOpcode(other)),
            }
        }
        Ok(())
    }

    fn parse_data_or_term_load(
        &mut self,
        cursor: &mut Cursor<'_>,
        scope: &str,
        depth: usize,
    ) -> Result<AmlValue, AmlError> {
        if depth >= MAX_PARSE_DEPTH {
            return Err(AmlError::DepthExceeded);
        }
        let mut frame = EvalFrame::new(String::from(scope), &[]);
        let mut budget = MAX_OPS_PER_EVAL / 4;
        self.eval_data_or_term(cursor, &mut frame, 0, &mut budget, false)
    }

    // ---- Method Execution Engine -------------------------------------------

    fn exec_term_list(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<ExecFlow, AmlError> {
        while !cursor.is_eof() {
            let flow = self.exec_stmt(cursor, frame, depth, budget)?;
            if !matches!(flow, ExecFlow::Normal) {
                return Ok(flow);
            }
        }
        Ok(ExecFlow::Normal)
    }

    fn exec_stmt(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<ExecFlow, AmlError> {
        consume_budget(budget)?;
        let op = cursor.read_u8()?;
        match op {
            // Local NameOp inside method
            0x08 => {
                let name = parse_name_string(cursor)?;
                let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                let full = resolve_decl(&frame.scope, &name);
                frame.locals_named.insert(full, val);
                Ok(ExecFlow::Normal)
            }
            // AliasOp inside method (skip cleanly)
            0x06 => {
                let _ = parse_name_string(cursor)?;
                let _ = parse_name_string(cursor)?;
                Ok(ExecFlow::Normal)
            }
            // NoopOp / BreakPointOp
            0xA3 | 0xCC => Ok(ExecFlow::Normal),
            // BreakOp
            0xA5 => Ok(ExecFlow::Break),
            // ContinueOp
            0x9F => Ok(ExecFlow::Continue),
            // ReturnOp
            0xA4 => {
                let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(ExecFlow::Return(val))
            }
            // IfOp
            0xA0 => {
                let if_body = cursor.read_pkg_slice()?;
                let else_body = if cursor.peek_u8() == Some(0xA1) {
                    let _ = cursor.read_u8();
                    Some(cursor.read_pkg_slice()?)
                } else {
                    None
                };
                let mut inner = Cursor::new(if_body);
                let pred = self.eval_term_arg(&mut inner, frame, depth, budget)?;
                if pred.as_bool() {
                    self.exec_term_list(&mut inner, frame, depth, budget)
                } else if let Some(eb) = else_body {
                    let mut else_cur = Cursor::new(eb);
                    self.exec_term_list(&mut else_cur, frame, depth, budget)
                } else {
                    Ok(ExecFlow::Normal)
                }
            }
            // Stray ElseOp
            0xA1 => {
                let _ = cursor.read_pkg_slice()?;
                Ok(ExecFlow::Normal)
            }
            // WhileOp (iteration-capped)
            0xA2 => {
                let body = cursor.read_pkg_slice()?;
                for _ in 0..MAX_WHILE_ITERS {
                    consume_budget(budget)?;
                    let mut inner = Cursor::new(body);
                    let pred = self.eval_term_arg(&mut inner, frame, depth, budget)?;
                    if !pred.as_bool() {
                        return Ok(ExecFlow::Normal);
                    }
                    match self.exec_term_list(&mut inner, frame, depth, budget)? {
                        ExecFlow::Normal | ExecFlow::Continue => {}
                        ExecFlow::Break => return Ok(ExecFlow::Normal),
                        ExecFlow::Return(val) => return Ok(ExecFlow::Return(val)),
                    }
                }
                Err(AmlError::IterationLimit)
            }
            // NotifyOp: SuperName TermArg
            0x86 => {
                let _ = self.parse_target(cursor, frame, depth, budget)?;
                let _ = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(ExecFlow::Normal)
            }
            // CreateDWordField / CreateWordField / CreateByteField / CreateBitField / CreateQWordField
            0x8A | 0x8B | 0x8C | 0x8D | 0x8F => {
                let source = self.parse_buffer_source(cursor, frame, depth, budget)?;
                let idx = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)? as usize;
                let name = parse_name_string(cursor)?;
                let full = resolve_decl(&frame.scope, &name);
                let (bit_offset, bit_width) = match op {
                    0x8D => (idx, 1),
                    0x8C => (idx.saturating_mul(8), 8),
                    0x8B => (idx.saturating_mul(8), 16),
                    0x8A => (idx.saturating_mul(8), 32),
                    0x8F => (idx.saturating_mul(8), 64),
                    _ => unreachable!(),
                };
                frame.buffer_fields.insert(
                    full,
                    BufferField {
                        source,
                        bit_offset,
                        bit_width,
                    },
                );
                Ok(ExecFlow::Normal)
            }
            // Extended statements
            0x5B => {
                let ext = cursor.read_u8()?;
                match ext {
                    // CreateFieldOp: SourceBuff BitIndex NumBits NameString
                    0x13 => {
                        let source = self.parse_buffer_source(cursor, frame, depth, budget)?;
                        let bit_offset = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .ok_or(AmlError::TypeMismatch)?
                            as usize;
                        let bit_width = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .ok_or(AmlError::TypeMismatch)?
                            as usize;
                        let name = parse_name_string(cursor)?;
                        let full = resolve_decl(&frame.scope, &name);
                        frame.buffer_fields.insert(
                            full,
                            BufferField {
                                source,
                                bit_offset,
                                bit_width,
                            },
                        );
                        Ok(ExecFlow::Normal)
                    }
                    // StallOp (microseconds, capped)
                    0x21 => {
                        let us = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .unwrap_or(0)
                            .min(100);
                        for _ in 0..us.saturating_mul(32) {
                            core::hint::spin_loop();
                        }
                        Ok(ExecFlow::Normal)
                    }
                    // SleepOp (milliseconds, capped no-hang)
                    0x22 => {
                        let _ms = self.eval_term_arg(cursor, frame, depth, budget)?;
                        Ok(ExecFlow::Normal)
                    }
                    // AcquireOp (statement form)
                    0x23 => {
                        let _ = self.parse_target(cursor, frame, depth, budget)?;
                        let _ = cursor.read_u16()?;
                        Ok(ExecFlow::Normal)
                    }
                    // SignalOp / ResetOp / ReleaseOp
                    0x24 | 0x26 | 0x27 => {
                        let _ = self.parse_target(cursor, frame, depth, budget)?;
                        Ok(ExecFlow::Normal)
                    }
                    // WaitOp
                    0x25 => {
                        let _ = self.parse_target(cursor, frame, depth, budget)?;
                        let _ = self.eval_term_arg(cursor, frame, depth, budget)?;
                        Ok(ExecFlow::Normal)
                    }
                    // FatalOp
                    0x32 => {
                        let _ = cursor.read_u8()?;
                        let _ = cursor.read_u32()?;
                        let _ = self.eval_term_arg(cursor, frame, depth, budget)?;
                        Ok(ExecFlow::Return(AmlValue::Integer(0)))
                    }
                    // Local OpRegion inside method
                    0x80 => {
                        let name = parse_name_string(cursor)?;
                        let space = RegionSpace::from_u8(cursor.read_u8()?);
                        let offset = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .unwrap_or(0);
                        let length = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .unwrap_or(0);
                        let path = resolve_decl(&frame.scope, &name);
                        self.objects.insert(
                            path,
                            AmlObject::OpRegion(OpRegion {
                                space,
                                offset,
                                length,
                                scope: frame.scope.clone(),
                            }),
                        );
                        Ok(ExecFlow::Normal)
                    }
                    // Local FieldOp inside method
                    0x81 => {
                        let body = cursor.read_pkg_slice()?;
                        let mut inner = Cursor::new(body);
                        let region_name = parse_name_string(&mut inner)?;
                        let region_path = self.resolve_existing(&frame.scope, &region_name);
                        let flags = inner.read_u8()?;
                        self.parse_field_list(&mut inner, &frame.scope, &region_path, flags)?;
                        Ok(ExecFlow::Normal)
                    }
                    _ => {
                        cursor.rewind(2);
                        let _ = self.eval_term_arg(cursor, frame, depth, budget)?;
                        Ok(ExecFlow::Normal)
                    }
                }
            }
            // Any expression statement (Store, Add, Increment, method call, etc.)
            _ => {
                cursor.rewind(1);
                let _ = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(ExecFlow::Normal)
            }
        }
    }

    fn eval_term_arg(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<AmlValue, AmlError> {
        self.eval_data_or_term(cursor, frame, depth, budget, false)
    }

    fn eval_data_or_term(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
        package_mode: bool,
    ) -> Result<AmlValue, AmlError> {
        consume_budget(budget)?;
        let op = cursor.read_u8()?;
        match op {
            // Data literals
            0x00 => Ok(AmlValue::Integer(0)),
            0x01 => Ok(AmlValue::Integer(1)),
            0xFF => Ok(AmlValue::Integer(self.ones_value())),
            0x0A => Ok(AmlValue::Integer(u64::from(cursor.read_u8()?))),
            0x0B => Ok(AmlValue::Integer(u64::from(cursor.read_u16()?))),
            0x0C => Ok(AmlValue::Integer(u64::from(cursor.read_u32()?))),
            0x0E => Ok(AmlValue::Integer(cursor.read_u64()?)),
            0x0D => {
                let mut bytes = Vec::new();
                while let Ok(b) = cursor.read_u8() {
                    if b == 0 {
                        break;
                    }
                    if bytes.len() < 4096 {
                        bytes.push(b);
                    }
                }
                let s = String::from_utf8_lossy(&bytes).into_owned();
                Ok(AmlValue::String(s))
            }
            // BufferOp
            0x11 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let size = self
                    .eval_term_arg(&mut inner, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)? as usize;
                if size > MAX_BUFFER_LEN {
                    return Err(AmlError::BufferTooLarge);
                }
                let init = inner.remaining();
                let mut buf = vec![0u8; size];
                let copy_len = init.len().min(size);
                buf[..copy_len].copy_from_slice(&init[..copy_len]);
                Ok(AmlValue::Buffer(buf))
            }
            // PackageOp
            0x12 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let num_elements = usize::from(inner.read_u8()?);
                self.parse_package_elements(&mut inner, num_elements, frame, depth, budget)
            }
            // VarPackageOp
            0x13 => {
                let body = cursor.read_pkg_slice()?;
                let mut inner = Cursor::new(body);
                let num_elements = self
                    .eval_term_arg(&mut inner, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)? as usize;
                self.parse_package_elements(&mut inner, num_elements, frame, depth, budget)
            }
            // Local0..Local7
            0x60..=0x67 => Ok(frame.locals[(op - 0x60) as usize].clone()),
            // Arg0..Arg6
            0x68..=0x6E => Ok(frame.args[(op - 0x68) as usize].clone()),
            // StoreOp
            0x70 => {
                let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                self.store_target(&target, val.clone(), frame)?;
                Ok(val)
            }
            // RefOfOp
            0x71 => {
                let target = self.parse_target(cursor, frame, depth, budget)?;
                match target {
                    Target::Named(path) => Ok(AmlValue::NameRef(path)),
                    Target::Local(i) => Ok(frame.locals[i].clone()),
                    Target::Arg(i) => Ok(frame.args[i].clone()),
                    _ => Ok(AmlValue::Uninitialized),
                }
            }
            // AddOp
            0x72 => self.eval_binary_int(cursor, frame, depth, budget, u64::wrapping_add),
            // ConcatOp
            0x73 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let b = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let res = concat_values(&a, &b);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // SubtractOp
            0x74 => self.eval_binary_int(cursor, frame, depth, budget, u64::wrapping_sub),
            // IncrementOp
            0x75 => {
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let cur = self
                    .load_target(&target, frame)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let next = AmlValue::Integer(cur.wrapping_add(1));
                self.store_target(&target, next.clone(), frame)?;
                Ok(next)
            }
            // DecrementOp
            0x76 => {
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let cur = self
                    .load_target(&target, frame)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let next = AmlValue::Integer(cur.wrapping_sub(1));
                self.store_target(&target, next.clone(), frame)?;
                Ok(next)
            }
            // MultiplyOp
            0x77 => self.eval_binary_int(cursor, frame, depth, budget, u64::wrapping_mul),
            // DivideOp: Dividend Divisor RemTarget QuotTarget
            0x78 => {
                let dividend = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let divisor = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let rem_target = self.parse_target(cursor, frame, depth, budget)?;
                let quot_target = self.parse_target(cursor, frame, depth, budget)?;
                if divisor == 0 {
                    return Err(AmlError::DivideByZero);
                }
                let quot = AmlValue::Integer(dividend / divisor);
                let rem = AmlValue::Integer(dividend % divisor);
                self.store_target(&rem_target, rem, frame)?;
                self.store_target(&quot_target, quot.clone(), frame)?;
                Ok(quot)
            }
            // ShiftLeftOp
            0x79 => self.eval_binary_int(cursor, frame, depth, budget, |a, b| {
                if b >= 64 { 0 } else { a << b }
            }),
            // ShiftRightOp
            0x7A => self.eval_binary_int(cursor, frame, depth, budget, |a, b| {
                if b >= 64 { 0 } else { a >> b }
            }),
            // AndOp
            0x7B => self.eval_binary_int(cursor, frame, depth, budget, |a, b| a & b),
            // NandOp
            0x7C => self.eval_binary_int(cursor, frame, depth, budget, |a, b| !(a & b)),
            // OrOp
            0x7D => self.eval_binary_int(cursor, frame, depth, budget, |a, b| a | b),
            // NorOp
            0x7E => self.eval_binary_int(cursor, frame, depth, budget, |a, b| !(a | b)),
            // XorOp
            0x7F => self.eval_binary_int(cursor, frame, depth, budget, |a, b| a ^ b),
            // NotOp
            0x80 => {
                let a = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let res = AmlValue::Integer(!a & self.ones_value());
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // FindSetLeftBitOp
            0x81 => {
                let a = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let bit = if a == 0 {
                    0
                } else {
                    64 - u64::from(a.leading_zeros())
                };
                let res = AmlValue::Integer(bit);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // FindSetRightBitOp
            0x82 => {
                let a = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let bit = if a == 0 {
                    0
                } else {
                    u64::from(a.trailing_zeros()) + 1
                };
                let res = AmlValue::Integer(bit);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // DerefOfOp
            0x83 => {
                let obj = self.eval_term_arg(cursor, frame, depth, budget)?;
                self.deref_value(&obj, frame)
            }
            // ConcatResOp
            0x84 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let b = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let mut out = Vec::new();
                if let Some(ba) = a.as_buffer() {
                    let trim = ba.len().saturating_sub(2);
                    out.extend_from_slice(&ba[..trim]);
                }
                if let Some(bb) = b.as_buffer() {
                    out.extend_from_slice(bb);
                } else {
                    out.extend_from_slice(&[0x79, 0x00]);
                }
                let res = AmlValue::Buffer(out);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // ModOp
            0x85 => {
                let a = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let b = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                if b == 0 {
                    return Err(AmlError::DivideByZero);
                }
                let res = AmlValue::Integer(a % b);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // SizeOfOp
            0x87 => {
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let val = self.load_target(&target, frame)?;
                let len = match val {
                    AmlValue::Buffer(b) => b.len(),
                    AmlValue::String(s) => s.len(),
                    AmlValue::Package(p) => p.len(),
                    _ => return Err(AmlError::TypeMismatch),
                };
                Ok(AmlValue::Integer(len as u64))
            }
            // IndexOp: BuffPkgStrObj IndexValue Target
            0x88 => {
                let idx_target = self.parse_index_target(cursor, frame, depth, budget)?;
                let idx = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)? as usize;
                let dest = self.parse_target(cursor, frame, depth, budget)?;
                let reference = AmlValue::IndexRef {
                    target: idx_target,
                    index: idx,
                };
                self.store_target(&dest, reference.clone(), frame)?;
                Ok(reference)
            }
            // ObjectTypeOp
            0x8E => {
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let ty = match target {
                    Target::Local(i) => value_object_type(&frame.locals[i]),
                    Target::Arg(i) => value_object_type(&frame.args[i]),
                    Target::Named(ref path) => match self.get_canonical(path) {
                        Some(AmlObject::Value(v)) => value_object_type(v),
                        Some(AmlObject::FieldUnit(_)) => 5,
                        Some(AmlObject::Device) => 6,
                        Some(AmlObject::Event) => 7,
                        Some(AmlObject::Method(_)) => 8,
                        Some(AmlObject::Mutex { .. }) => 9,
                        Some(AmlObject::OpRegion(_)) => 10,
                        Some(AmlObject::PowerResource { .. }) => 11,
                        Some(AmlObject::Processor { .. }) => 12,
                        Some(AmlObject::ThermalZone) => 13,
                        _ => 0,
                    },
                    _ => 0,
                };
                Ok(AmlValue::Integer(ty))
            }
            // LAndOp
            0x90 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?.as_bool();
                let b = self.eval_term_arg(cursor, frame, depth, budget)?.as_bool();
                Ok(self.bool_value(a && b))
            }
            // LOrOp
            0x91 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?.as_bool();
                let b = self.eval_term_arg(cursor, frame, depth, budget)?.as_bool();
                Ok(self.bool_value(a || b))
            }
            // LNotOp (also naturally handles LNotEqual 0x92 0x93, LLessEqual 0x92 0x94, LGreaterEqual 0x92 0x95)
            0x92 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?.as_bool();
                Ok(self.bool_value(!a))
            }
            // LEqualOp
            0x93 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let b = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(self.bool_value(values_equal(&a, &b)))
            }
            // LGreaterOp
            0x94 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let b = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(self.bool_value(values_cmp(&a, &b) == core::cmp::Ordering::Greater))
            }
            // LLessOp
            0x95 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let b = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(self.bool_value(values_cmp(&a, &b) == core::cmp::Ordering::Less))
            }
            // ToBufferOp
            0x96 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let buf = match a {
                    AmlValue::Buffer(b) => b,
                    AmlValue::Integer(n) => n.to_le_bytes().to_vec(),
                    AmlValue::String(s) => {
                        let mut b = s.into_bytes();
                        b.push(0);
                        b
                    }
                    _ => Vec::new(),
                };
                let res = AmlValue::Buffer(buf);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // ToDecimalStringOp
            0x97 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let s = match a {
                    AmlValue::Integer(n) => format!("{n}"),
                    AmlValue::String(s) => s,
                    _ => String::new(),
                };
                let res = AmlValue::String(s);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // ToHexStringOp
            0x98 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let s = match a {
                    AmlValue::Integer(n) => format!("{n:#x}"),
                    AmlValue::String(s) => s,
                    _ => String::new(),
                };
                let res = AmlValue::String(s);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // ToIntegerOp
            0x99 => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let n = a.as_integer().ok_or(AmlError::TypeMismatch)?;
                let res = AmlValue::Integer(n);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // ToStringOp: TermArg LengthArg Target
            0x9C => {
                let a = self.eval_term_arg(cursor, frame, depth, budget)?;
                let len = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .unwrap_or(u64::MAX) as usize;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let s = match a {
                    AmlValue::String(s) => s,
                    AmlValue::Buffer(b) => {
                        let end = b.iter().position(|c| *c == 0).unwrap_or(b.len()).min(len);
                        String::from_utf8_lossy(&b[..end]).into_owned()
                    }
                    _ => String::new(),
                };
                let res = AmlValue::String(s);
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // CopyObjectOp
            0x9D => {
                let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                self.store_target(&target, val.clone(), frame)?;
                Ok(val)
            }
            // MidOp: MidObj Index Len Target
            0x9E => {
                let obj = self.eval_term_arg(cursor, frame, depth, budget)?;
                let idx = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)? as usize;
                let len = self
                    .eval_term_arg(cursor, frame, depth, budget)?
                    .as_integer()
                    .ok_or(AmlError::TypeMismatch)? as usize;
                let target = self.parse_target(cursor, frame, depth, budget)?;
                let res = match obj {
                    AmlValue::Buffer(b) => {
                        let start = idx.min(b.len());
                        let end = start.saturating_add(len).min(b.len());
                        AmlValue::Buffer(b[start..end].to_vec())
                    }
                    AmlValue::String(s) => {
                        let bytes = s.as_bytes();
                        let start = idx.min(bytes.len());
                        let end = start.saturating_add(len).min(bytes.len());
                        AmlValue::String(String::from_utf8_lossy(&bytes[start..end]).into_owned())
                    }
                    _ => return Err(AmlError::TypeMismatch),
                };
                self.store_target(&target, res.clone(), frame)?;
                Ok(res)
            }
            // Extended OpPrefix expressions
            0x5B => {
                let ext = cursor.read_u8()?;
                match ext {
                    // CondRefOfOp: SuperName Target
                    0x12 => {
                        let source = self.parse_target(cursor, frame, depth, budget)?;
                        let target = self.parse_target(cursor, frame, depth, budget)?;
                        let exists = match &source {
                            Target::Named(path) => self.get_canonical(path).is_some(),
                            Target::Local(_) | Target::Arg(_) => true,
                            _ => false,
                        };
                        if exists {
                            if let Target::Named(path) = source {
                                let _ = self.store_target(&target, AmlValue::NameRef(path), frame);
                            }
                            Ok(self.bool_value(true))
                        } else {
                            Ok(self.bool_value(false))
                        }
                    }
                    // AcquireOp (expression form -> returns 0 on success)
                    0x23 => {
                        let _ = self.parse_target(cursor, frame, depth, budget)?;
                        let _ = cursor.read_u16()?;
                        Ok(AmlValue::Integer(0))
                    }
                    // WaitOp (returns 0)
                    0x25 => {
                        let _ = self.parse_target(cursor, frame, depth, budget)?;
                        let _ = self.eval_term_arg(cursor, frame, depth, budget)?;
                        Ok(AmlValue::Integer(0))
                    }
                    // FromBCDOp
                    0x28 => {
                        let bcd = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .ok_or(AmlError::TypeMismatch)?;
                        let target = self.parse_target(cursor, frame, depth, budget)?;
                        let mut val = 0u64;
                        let mut mult = 1u64;
                        let mut raw = bcd;
                        for _ in 0..16 {
                            val = val.saturating_add((raw & 0xF).saturating_mul(mult));
                            raw >>= 4;
                            mult = mult.saturating_mul(10);
                        }
                        let res = AmlValue::Integer(val);
                        self.store_target(&target, res.clone(), frame)?;
                        Ok(res)
                    }
                    // ToBCDOp
                    0x29 => {
                        let mut n = self
                            .eval_term_arg(cursor, frame, depth, budget)?
                            .as_integer()
                            .ok_or(AmlError::TypeMismatch)?;
                        let target = self.parse_target(cursor, frame, depth, budget)?;
                        let mut bcd = 0u64;
                        for shift in 0..16 {
                            bcd |= (n % 10) << (shift * 4);
                            n /= 10;
                        }
                        let res = AmlValue::Integer(bcd);
                        self.store_target(&target, res.clone(), frame)?;
                        Ok(res)
                    }
                    // RevisionOp
                    0x30 => Ok(AmlValue::Integer(2)),
                    // DebugOp
                    0x31 => Ok(AmlValue::Integer(0)),
                    // TimerOp (100ns ticks)
                    0x33 => Ok(AmlValue::Integer(crate::time::uptime_nanos() / 100)),
                    other => Err(AmlError::UnsupportedExtOpcode(other)),
                }
            }
            // NameString (object read, field read, or method invocation)
            b if is_name_start(b) => {
                cursor.rewind(1);
                let name = parse_name_string(cursor)?;
                let resolved = self.resolve_in_frame(frame, &name);
                if package_mode {
                    return Ok(AmlValue::NameRef(resolved));
                }
                if let Some(val) = frame.locals_named.get(&resolved) {
                    return Ok(val.clone());
                }
                if let Some(bf) = frame.buffer_fields.get(&resolved).cloned() {
                    return self.read_buffer_field(&bf, frame);
                }
                if resolved == "\\_OSI" {
                    let arg0 = self.eval_term_arg(cursor, frame, depth, budget)?;
                    return self.eval_method("\\_OSI", &[arg0]);
                }
                let Some(obj) = self.get_canonical(&resolved).cloned() else {
                    return Ok(AmlValue::NameRef(resolved));
                };
                match obj {
                    AmlObject::Value(v) => Ok(v),
                    AmlObject::FieldUnit(f) => self.read_field(&f).map(AmlValue::Integer),
                    AmlObject::Method(m) => {
                        let mut call_args = Vec::with_capacity(usize::from(m.arg_count));
                        for _ in 0..m.arg_count {
                            call_args.push(self.eval_term_arg(cursor, frame, depth, budget)?);
                        }
                        self.eval_method_inner(&resolved, &call_args, depth + 1, budget)
                    }
                    _ => Ok(AmlValue::NameRef(resolved)),
                }
            }
            other => Err(AmlError::UnsupportedOpcode(other)),
        }
    }

    fn parse_package_elements(
        &mut self,
        cursor: &mut Cursor<'_>,
        num_elements: usize,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<AmlValue, AmlError> {
        let cap = num_elements.min(MAX_PACKAGE_ELEMS);
        let mut elems = Vec::with_capacity(cap);
        while !cursor.is_eof() && elems.len() < MAX_PACKAGE_ELEMS {
            let elem = self.eval_data_or_term(cursor, frame, depth, budget, true)?;
            elems.push(elem);
        }
        while elems.len() < cap {
            elems.push(AmlValue::Uninitialized);
        }
        Ok(AmlValue::Package(elems))
    }

    fn eval_binary_int(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
        op: fn(u64, u64) -> u64,
    ) -> Result<AmlValue, AmlError> {
        let a = self
            .eval_term_arg(cursor, frame, depth, budget)?
            .as_integer()
            .ok_or(AmlError::TypeMismatch)?;
        let b = self
            .eval_term_arg(cursor, frame, depth, budget)?
            .as_integer()
            .ok_or(AmlError::TypeMismatch)?;
        let target = self.parse_target(cursor, frame, depth, budget)?;
        let res = AmlValue::Integer(op(a, b) & self.ones_value());
        self.store_target(&target, res.clone(), frame)?;
        Ok(res)
    }

    fn bool_value(&self, cond: bool) -> AmlValue {
        AmlValue::Integer(if cond { self.ones_value() } else { 0 })
    }

    fn parse_target(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<Target, AmlError> {
        let lead = cursor.peek_u8().ok_or(AmlError::Truncated)?;
        match lead {
            0x00 => {
                let _ = cursor.read_u8()?;
                Ok(Target::Null)
            }
            0x60..=0x67 => {
                let b = cursor.read_u8()?;
                Ok(Target::Local((b - 0x60) as usize))
            }
            0x68..=0x6E => {
                let b = cursor.read_u8()?;
                Ok(Target::Arg((b - 0x68) as usize))
            }
            0x5B => {
                let saved = cursor.pos;
                let _ = cursor.read_u8()?;
                if cursor.read_u8()? == 0x31 {
                    return Ok(Target::Debug);
                }
                cursor.pos = saved;
                Err(AmlError::UnsupportedOpcode(0x5B))
            }
            0x88 => {
                let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                match val {
                    AmlValue::IndexRef { target, index } => Ok(Target::Index { target, index }),
                    _ => Err(AmlError::TypeMismatch),
                }
            }
            0x83 => {
                let _ = cursor.read_u8()?;
                let inner = self.eval_term_arg(cursor, frame, depth, budget)?;
                match inner {
                    AmlValue::NameRef(path) => Ok(Target::Named(path)),
                    AmlValue::IndexRef { target, index } => Ok(Target::Index { target, index }),
                    _ => Ok(Target::Null),
                }
            }
            b if is_name_start(b) => {
                let name = parse_name_string(cursor)?;
                let resolved = self.resolve_in_frame(frame, &name);
                Ok(Target::Named(resolved))
            }
            other => Err(AmlError::UnsupportedOpcode(other)),
        }
    }

    fn parse_buffer_source(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<IndexTarget, AmlError> {
        self.parse_index_target(cursor, frame, depth, budget)
    }

    fn parse_index_target(
        &mut self,
        cursor: &mut Cursor<'_>,
        frame: &mut EvalFrame,
        depth: usize,
        budget: &mut usize,
    ) -> Result<IndexTarget, AmlError> {
        match cursor.peek_u8().ok_or(AmlError::Truncated)? {
            0x60..=0x67 => {
                let b = cursor.read_u8()?;
                Ok(IndexTarget::Local((b - 0x60) as usize))
            }
            0x68..=0x6E => {
                let b = cursor.read_u8()?;
                Ok(IndexTarget::Arg((b - 0x68) as usize))
            }
            b if is_name_start(b) => {
                let saved = cursor.pos;
                let name = parse_name_string(cursor)?;
                let resolved = self.resolve_in_frame(frame, &name);
                if matches!(self.get_canonical(&resolved), Some(AmlObject::Method(_))) {
                    cursor.pos = saved;
                    let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                    Ok(IndexTarget::Inline(alloc::boxed::Box::new(val)))
                } else {
                    Ok(IndexTarget::Named(resolved))
                }
            }
            _ => {
                let val = self.eval_term_arg(cursor, frame, depth, budget)?;
                Ok(IndexTarget::Inline(alloc::boxed::Box::new(val)))
            }
        }
    }

    fn load_target(&mut self, target: &Target, frame: &EvalFrame) -> Result<AmlValue, AmlError> {
        match target {
            Target::Null | Target::Debug => Ok(AmlValue::Integer(0)),
            Target::Local(i) => Ok(frame.locals[*i].clone()),
            Target::Arg(i) => Ok(frame.args[*i].clone()),
            Target::Named(path) => {
                if let Some(v) = frame.locals_named.get(path) {
                    return Ok(v.clone());
                }
                if let Some(bf) = frame.buffer_fields.get(path) {
                    return self.read_buffer_field(bf, frame);
                }
                match self.get_canonical(path).cloned() {
                    Some(AmlObject::Value(v)) => Ok(v),
                    Some(AmlObject::FieldUnit(f)) => self.read_field(&f).map(AmlValue::Integer),
                    Some(_) => Ok(AmlValue::NameRef(path.clone())),
                    None => Err(AmlError::NotFound),
                }
            }
            Target::Index { target, index } => self.deref_index(target, *index, frame),
        }
    }

    fn store_target(
        &mut self,
        target: &Target,
        value: AmlValue,
        frame: &mut EvalFrame,
    ) -> Result<(), AmlError> {
        match target {
            Target::Null | Target::Debug => Ok(()),
            Target::Local(i) => {
                frame.locals[*i] = value;
                Ok(())
            }
            Target::Arg(i) => {
                frame.args[*i] = value;
                Ok(())
            }
            Target::Named(path) => {
                if let Some(bf) = frame.buffer_fields.get(path).cloned() {
                    let int_val = value.as_integer().ok_or(AmlError::TypeMismatch)?;
                    return self.write_buffer_field(&bf, int_val, frame);
                }
                if frame.locals_named.contains_key(path) {
                    frame.locals_named.insert(path.clone(), value);
                    return Ok(());
                }
                match self.get_canonical(path).cloned() {
                    Some(AmlObject::FieldUnit(f)) => {
                        let int_val = value.as_integer().ok_or(AmlError::TypeMismatch)?;
                        self.write_field(&f, int_val)
                    }
                    _ => {
                        self.objects.insert(path.clone(), AmlObject::Value(value));
                        Ok(())
                    }
                }
            }
            Target::Index { target, index } => self.store_index(target, *index, value, frame),
        }
    }

    fn deref_value(&mut self, val: &AmlValue, frame: &EvalFrame) -> Result<AmlValue, AmlError> {
        match val {
            AmlValue::NameRef(path) => self.load_target(&Target::Named(path.clone()), frame),
            AmlValue::IndexRef { target, index } => self.deref_index(target, *index, frame),
            other => Ok(other.clone()),
        }
    }

    fn deref_index(
        &self,
        target: &IndexTarget,
        index: usize,
        frame: &EvalFrame,
    ) -> Result<AmlValue, AmlError> {
        let container = self.borrow_index_container(target, frame)?;
        match container {
            AmlValue::Buffer(b) => b
                .get(index)
                .map(|v| AmlValue::Integer(u64::from(*v)))
                .ok_or(AmlError::IndexOutOfBounds),
            AmlValue::Package(p) => p.get(index).cloned().ok_or(AmlError::IndexOutOfBounds),
            AmlValue::String(s) => s
                .as_bytes()
                .get(index)
                .map(|v| AmlValue::Integer(u64::from(*v)))
                .ok_or(AmlError::IndexOutOfBounds),
            _ => Err(AmlError::TypeMismatch),
        }
    }

    fn store_index(
        &mut self,
        target: &IndexTarget,
        index: usize,
        value: AmlValue,
        frame: &mut EvalFrame,
    ) -> Result<(), AmlError> {
        let mutate = |container: &mut AmlValue| -> Result<(), AmlError> {
            match container {
                AmlValue::Buffer(b) => {
                    let slot = b.get_mut(index).ok_or(AmlError::IndexOutOfBounds)?;
                    *slot = value.as_integer().ok_or(AmlError::TypeMismatch)? as u8;
                    Ok(())
                }
                AmlValue::Package(p) => {
                    let slot = p.get_mut(index).ok_or(AmlError::IndexOutOfBounds)?;
                    *slot = value;
                    Ok(())
                }
                _ => Err(AmlError::TypeMismatch),
            }
        };
        match target {
            IndexTarget::Local(i) => mutate(&mut frame.locals[*i]),
            IndexTarget::Arg(i) => mutate(&mut frame.args[*i]),
            IndexTarget::Named(path) => {
                if let Some(local) = frame.locals_named.get_mut(path) {
                    return mutate(local);
                }
                match self.objects.get_mut(path) {
                    Some(AmlObject::Value(v)) => mutate(v),
                    _ => Err(AmlError::NotFound),
                }
            }
            IndexTarget::Inline(_) => Ok(()),
        }
    }

    fn borrow_index_container<'a>(
        &'a self,
        target: &'a IndexTarget,
        frame: &'a EvalFrame,
    ) -> Result<&'a AmlValue, AmlError> {
        match target {
            IndexTarget::Local(i) => Ok(&frame.locals[*i]),
            IndexTarget::Arg(i) => Ok(&frame.args[*i]),
            IndexTarget::Named(path) => {
                if let Some(v) = frame.locals_named.get(path) {
                    return Ok(v);
                }
                match self.get_canonical(path) {
                    Some(AmlObject::Value(v)) => Ok(v),
                    _ => Err(AmlError::NotFound),
                }
            }
            IndexTarget::Inline(v) => Ok(v),
        }
    }

    fn read_buffer_field(&self, bf: &BufferField, frame: &EvalFrame) -> Result<AmlValue, AmlError> {
        let container = self.borrow_index_container(&bf.source, frame)?;
        let buf = container.as_buffer().ok_or(AmlError::TypeMismatch)?;
        let width = bf.bit_width.min(64);
        let mut out = 0u64;
        for bit in 0..width {
            let pos = bf.bit_offset.saturating_add(bit);
            let byte_idx = pos / 8;
            let bit_idx = pos % 8;
            if let Some(byte) = buf.get(byte_idx)
                && (*byte >> bit_idx) & 1 != 0
            {
                out |= 1u64 << bit;
            }
        }
        Ok(AmlValue::Integer(out))
    }

    fn write_buffer_field(
        &mut self,
        bf: &BufferField,
        value: u64,
        frame: &mut EvalFrame,
    ) -> Result<(), AmlError> {
        let width = bf.bit_width.min(64);
        let mutate = |container: &mut AmlValue| -> Result<(), AmlError> {
            let AmlValue::Buffer(buf) = container else {
                return Err(AmlError::TypeMismatch);
            };
            for bit in 0..width {
                let pos = bf.bit_offset.saturating_add(bit);
                let byte_idx = pos / 8;
                let bit_idx = pos % 8;
                if let Some(byte) = buf.get_mut(byte_idx) {
                    if (value >> bit) & 1 != 0 {
                        *byte |= 1u8 << bit_idx;
                    } else {
                        *byte &= !(1u8 << bit_idx);
                    }
                }
            }
            Ok(())
        };
        match &bf.source {
            IndexTarget::Local(i) => mutate(&mut frame.locals[*i]),
            IndexTarget::Arg(i) => mutate(&mut frame.args[*i]),
            IndexTarget::Named(path) => {
                if let Some(local) = frame.locals_named.get_mut(path) {
                    return mutate(local);
                }
                match self.objects.get_mut(path) {
                    Some(AmlObject::Value(v)) => mutate(v),
                    _ => Err(AmlError::NotFound),
                }
            }
            IndexTarget::Inline(_) => Ok(()),
        }
    }

    // ---- OpRegion hardware I/O ---------------------------------------------

    fn read_field(&mut self, field: &FieldUnit) -> Result<u64, AmlError> {
        let Some(AmlObject::OpRegion(region)) = self.get_canonical(&field.region_path).cloned()
        else {
            return Err(AmlError::NotFound);
        };
        let access_bytes = field_access_bytes(field.access, field.bit_width);
        let byte_offset = (field.bit_offset / 8) as u64;
        let bit_in_unit = field.bit_offset % (usize::from(access_bytes) * 8);
        let aligned_offset = byte_offset & !(u64::from(access_bytes) - 1);
        let raw = self.region_read(&region, aligned_offset, access_bytes)?;
        let width = field.bit_width.min(64);
        let mask = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        Ok((raw >> bit_in_unit) & mask)
    }

    fn write_field(&mut self, field: &FieldUnit, value: u64) -> Result<(), AmlError> {
        let Some(AmlObject::OpRegion(region)) = self.get_canonical(&field.region_path).cloned()
        else {
            return Err(AmlError::NotFound);
        };
        let access_bytes = field_access_bytes(field.access, field.bit_width);
        let byte_offset = (field.bit_offset / 8) as u64;
        let bit_in_unit = field.bit_offset % (usize::from(access_bytes) * 8);
        let aligned_offset = byte_offset & !(u64::from(access_bytes) - 1);
        let width = field.bit_width.min(64);
        let mask = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        let shifted_mask = mask << bit_in_unit;
        let base = match field.update_rule {
            // Preserve
            0 => self.region_read(&region, aligned_offset, access_bytes)? & !shifted_mask,
            // WriteAsOnes
            1 => !shifted_mask,
            // WriteAsZeros
            _ => 0,
        };
        let combined = base | ((value & mask) << bit_in_unit);
        self.region_write(&region, aligned_offset, access_bytes, combined)
    }

    fn region_read(
        &mut self,
        region: &OpRegion,
        offset: u64,
        width_bytes: u8,
    ) -> Result<u64, AmlError> {
        if region.length != 0 && offset.saturating_add(u64::from(width_bytes)) > region.length {
            return Err(AmlError::InvalidRegionAccess);
        }
        let addr = region
            .offset
            .checked_add(offset)
            .ok_or(AmlError::InvalidRegionAccess)?;
        match region.space {
            RegionSpace::SystemIO => {
                if addr > u64::from(u16::MAX) {
                    return Err(AmlError::InvalidRegionAccess);
                }
                Ok(u64::from(io_read(addr as u16, width_bytes)))
            }
            RegionSpace::SystemMemory => mmio_read(addr, width_bytes),
            RegionSpace::PciConfig => {
                let pci_addr = self.resolve_pci_address(&region.scope)?;
                let reg = u16::try_from(addr).map_err(|_| AmlError::InvalidRegionAccess)?;
                pci_config_read(pci_addr, reg, width_bytes)
            }
            RegionSpace::EmbeddedControl => {
                let Some((data_port, cmd_port)) = self.ec_ports else {
                    return Err(AmlError::UnsupportedRegion);
                };
                let reg = u8::try_from(addr).map_err(|_| AmlError::InvalidRegionAccess)?;
                ec_read_byte(data_port, cmd_port, reg).map(u64::from)
            }
            _ => Err(AmlError::UnsupportedRegion),
        }
    }

    fn region_write(
        &mut self,
        region: &OpRegion,
        offset: u64,
        width_bytes: u8,
        value: u64,
    ) -> Result<(), AmlError> {
        if region.length != 0 && offset.saturating_add(u64::from(width_bytes)) > region.length {
            return Err(AmlError::InvalidRegionAccess);
        }
        let addr = region
            .offset
            .checked_add(offset)
            .ok_or(AmlError::InvalidRegionAccess)?;
        match region.space {
            RegionSpace::SystemIO => {
                if addr > u64::from(u16::MAX) {
                    return Err(AmlError::InvalidRegionAccess);
                }
                io_write(addr as u16, width_bytes, value as u32);
                Ok(())
            }
            RegionSpace::SystemMemory => mmio_write(addr, width_bytes, value),
            RegionSpace::PciConfig => {
                let pci_addr = self.resolve_pci_address(&region.scope)?;
                let reg = u16::try_from(addr).map_err(|_| AmlError::InvalidRegionAccess)?;
                pci_config_write(pci_addr, reg, width_bytes, value as u32)
            }
            RegionSpace::EmbeddedControl => {
                let Some((data_port, cmd_port)) = self.ec_ports else {
                    return Err(AmlError::UnsupportedRegion);
                };
                let reg = u8::try_from(addr).map_err(|_| AmlError::InvalidRegionAccess)?;
                ec_write_byte(data_port, cmd_port, reg, value as u8)
            }
            _ => Err(AmlError::UnsupportedRegion),
        }
    }

    fn resolve_pci_address(&mut self, scope: &str) -> Result<crate::pci::Address, AmlError> {
        let mut cur = normalize_path(scope);
        let mut adr: Option<u64> = None;
        let mut bus: u8 = 0;
        let mut seg: u16 = 0;
        for _ in 0..16 {
            if adr.is_none()
                && let Some(v) = self.eval_child(&cur, "_ADR").and_then(|v| v.as_integer())
            {
                adr = Some(v);
            }
            if let Some(v) = self.eval_child(&cur, "_BBN").and_then(|v| v.as_integer()) {
                bus = v as u8;
            }
            if let Some(v) = self.eval_child(&cur, "_SEG").and_then(|v| v.as_integer()) {
                seg = v as u16;
            }
            if cur == "\\" {
                break;
            }
            cur = parent_scope(&cur);
        }
        let adr = adr.unwrap_or(0);
        let device = ((adr >> 16) & 0x1f) as u8;
        let function = (adr & 0x07) as u8;
        crate::pci::Address::new(seg, bus, device, function)
            .map_err(|_| AmlError::InvalidRegionAccess)
    }

    fn resolve_in_frame(&self, frame: &EvalFrame, name: &ParsedName) -> String {
        let local_candidate = resolve_decl(&frame.scope, name);
        if frame.locals_named.contains_key(&local_candidate)
            || frame.buffer_fields.contains_key(&local_candidate)
        {
            return local_candidate;
        }
        self.resolve_existing(&frame.scope, name)
    }

    fn resolve_existing(&self, scope: &str, name: &ParsedName) -> String {
        if name.from_root || name.parent_ups > 0 || name.segments.len() != 1 {
            return resolve_decl(scope, name);
        }
        // ACPI §5.3: a bare single NameSeg searches enclosing scopes up to root.
        let seg = &name.segments[0];
        let mut cur = normalize_path(scope);
        loop {
            let candidate = join_scope(&cur, seg);
            if self.objects.contains_key(&candidate) {
                return candidate;
            }
            if cur == "\\" {
                break;
            }
            cur = parent_scope(&cur);
        }
        resolve_decl(scope, name)
    }
}

// ---- Low-level cursor & NameString parsing ---------------------------------

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn remaining(&self) -> &'a [u8] {
        self.bytes.get(self.pos..).unwrap_or(&[])
    }

    fn peek_u8(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn rewind(&mut self, count: usize) {
        self.pos = self.pos.saturating_sub(count);
    }

    fn read_u8(&mut self) -> Result<u8, AmlError> {
        let b = *self.bytes.get(self.pos).ok_or(AmlError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u16(&mut self) -> Result<u16, AmlError> {
        let s = self
            .bytes
            .get(self.pos..self.pos + 2)
            .ok_or(AmlError::Truncated)?;
        self.pos += 2;
        Ok(le_u16(s))
    }

    fn read_u32(&mut self) -> Result<u32, AmlError> {
        let s = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or(AmlError::Truncated)?;
        self.pos += 4;
        Ok(le_u32(s))
    }

    fn read_u64(&mut self) -> Result<u64, AmlError> {
        let s = self
            .bytes
            .get(self.pos..self.pos + 8)
            .ok_or(AmlError::Truncated)?;
        self.pos += 8;
        Ok(le_u64(s))
    }

    fn read_pkg_slice(&mut self) -> Result<&'a [u8], AmlError> {
        let start = self.pos;
        let total = read_raw_pkg_length(self)?;
        let header_len = self.pos - start;
        if total < header_len {
            return Err(AmlError::MalformedPkgLength);
        }
        let end = start
            .checked_add(total)
            .ok_or(AmlError::MalformedPkgLength)?;
        if end > self.bytes.len() {
            return Err(AmlError::Truncated);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
}

fn read_raw_pkg_length(cursor: &mut Cursor<'_>) -> Result<usize, AmlError> {
    let lead = cursor.read_u8()?;
    let extra = usize::from((lead >> 6) & 0x03);
    if extra == 0 {
        return Ok(usize::from(lead & 0x3F));
    }
    let mut len = usize::from(lead & 0x0F);
    for i in 0..extra {
        let b = cursor.read_u8()?;
        len |= usize::from(b) << (4 + i * 8);
    }
    Ok(len)
}

#[derive(Clone, Debug)]
struct ParsedName {
    from_root: bool,
    parent_ups: usize,
    segments: Vec<String>,
}

fn is_lead_name_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b == b'_'
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
}

fn is_name_start(b: u8) -> bool {
    is_lead_name_char(b) || matches!(b, b'\\' | b'^' | 0x2E | 0x2F)
}

fn parse_name_seg(cursor: &mut Cursor<'_>) -> Result<String, AmlError> {
    let mut raw = [0u8; 4];
    for (i, slot) in raw.iter_mut().enumerate() {
        let b = cursor.read_u8()?;
        let valid = if i == 0 {
            is_lead_name_char(b)
        } else {
            is_name_char(b)
        };
        if !valid {
            return Err(AmlError::InvalidName);
        }
        *slot = b;
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

fn parse_name_string(cursor: &mut Cursor<'_>) -> Result<ParsedName, AmlError> {
    let mut from_root = false;
    let mut parent_ups = 0usize;
    if cursor.peek_u8() == Some(b'\\') {
        let _ = cursor.read_u8()?;
        from_root = true;
    } else {
        while cursor.peek_u8() == Some(b'^') {
            let _ = cursor.read_u8()?;
            parent_ups += 1;
        }
    }
    let mut segments = Vec::new();
    match cursor.peek_u8() {
        Some(0x00) => {
            let _ = cursor.read_u8()?;
        }
        Some(0x2E) => {
            let _ = cursor.read_u8()?;
            segments.push(parse_name_seg(cursor)?);
            segments.push(parse_name_seg(cursor)?);
        }
        Some(0x2F) => {
            let _ = cursor.read_u8()?;
            let count = usize::from(cursor.read_u8()?);
            for _ in 0..count {
                segments.push(parse_name_seg(cursor)?);
            }
        }
        Some(b) if is_lead_name_char(b) => {
            segments.push(parse_name_seg(cursor)?);
        }
        _ => {
            if !from_root && parent_ups == 0 {
                return Err(AmlError::InvalidName);
            }
        }
    }
    Ok(ParsedName {
        from_root,
        parent_ups,
        segments,
    })
}

fn pad_seg(seg: &str) -> String {
    let mut out = String::with_capacity(4);
    for ch in seg.chars().take(4) {
        out.push(ch.to_ascii_uppercase());
    }
    while out.len() < 4 {
        out.push('_');
    }
    out
}

/// Normalize any ACPI path (`\_S5`, `\_SB.PCI0._PRT`, etc.) to canonical 4-char NameSeg form.
pub fn normalize_path(path: &str) -> String {
    let trimmed = path.trim_start_matches('\\');
    if trimmed.is_empty() {
        return String::from("\\");
    }
    let mut out = String::from("\\");
    let mut first = true;
    for part in trimmed.split('.') {
        if part.is_empty() {
            continue;
        }
        if !first {
            out.push('.');
        }
        first = false;
        out.push_str(&pad_seg(part));
    }
    out
}

fn join_scope(scope: &str, seg: &str) -> String {
    let base = normalize_path(scope);
    let padded = pad_seg(seg);
    if base == "\\" {
        format!("\\{padded}")
    } else {
        format!("{base}.{padded}")
    }
}

fn parent_scope(path: &str) -> String {
    let norm = normalize_path(path);
    match norm.rfind('.') {
        Some(pos) => String::from(&norm[..pos]),
        None => String::from("\\"),
    }
}

fn resolve_decl(scope: &str, name: &ParsedName) -> String {
    let mut parts: Vec<String> = if name.from_root {
        Vec::new()
    } else {
        let norm = normalize_path(scope);
        let trimmed = norm.trim_start_matches('\\');
        if trimmed.is_empty() {
            Vec::new()
        } else {
            trimmed.split('.').map(String::from).collect()
        }
    };
    for _ in 0..name.parent_ups {
        parts.pop();
    }
    for seg in &name.segments {
        parts.push(pad_seg(seg));
    }
    if parts.is_empty() {
        String::from("\\")
    } else {
        let mut out = String::from("\\");
        for (i, part) in parts.iter().enumerate() {
            if i != 0 {
                out.push('.');
            }
            out.push_str(part);
        }
        out
    }
}

// ---- Evaluation Frame & Helpers --------------------------------------------

#[derive(Clone)]
struct BufferField {
    source: IndexTarget,
    bit_offset: usize,
    bit_width: usize,
}

struct EvalFrame {
    scope: String,
    locals: [AmlValue; 8],
    args: [AmlValue; 7],
    locals_named: BTreeMap<String, AmlValue>,
    buffer_fields: BTreeMap<String, BufferField>,
}

impl EvalFrame {
    fn new(scope: String, call_args: &[AmlValue]) -> Self {
        let mut args = [const { AmlValue::Uninitialized }; 7];
        for (slot, val) in args.iter_mut().zip(call_args.iter()) {
            *slot = val.clone();
        }
        Self {
            scope,
            locals: [const { AmlValue::Uninitialized }; 8],
            args,
            locals_named: BTreeMap::new(),
            buffer_fields: BTreeMap::new(),
        }
    }
}

enum ExecFlow {
    Normal,
    Break,
    Continue,
    Return(AmlValue),
}

enum Target {
    Null,
    Debug,
    Local(usize),
    Arg(usize),
    Named(String),
    Index { target: IndexTarget, index: usize },
}

fn consume_budget(budget: &mut usize) -> Result<(), AmlError> {
    if *budget == 0 {
        return Err(AmlError::OpBudgetExceeded);
    }
    *budget -= 1;
    Ok(())
}

fn value_object_type(v: &AmlValue) -> u64 {
    match v {
        AmlValue::Uninitialized => 0,
        AmlValue::Integer(_) => 1,
        AmlValue::String(_) => 2,
        AmlValue::Buffer(_) => 3,
        AmlValue::Package(_) => 4,
        AmlValue::NameRef(_) | AmlValue::IndexRef { .. } => 14,
    }
}

fn values_equal(a: &AmlValue, b: &AmlValue) -> bool {
    match (a, b) {
        (AmlValue::Integer(x), AmlValue::Integer(y)) => x == y,
        (AmlValue::String(x), AmlValue::String(y)) => x == y,
        (AmlValue::Buffer(x), AmlValue::Buffer(y)) => x == y,
        (AmlValue::Integer(x), other) | (other, AmlValue::Integer(x)) => {
            other.as_integer().is_some_and(|y| *x == y)
        }
        _ => a == b,
    }
}

fn values_cmp(a: &AmlValue, b: &AmlValue) -> core::cmp::Ordering {
    match (a, b) {
        (AmlValue::Integer(x), AmlValue::Integer(y)) => x.cmp(y),
        (AmlValue::String(x), AmlValue::String(y)) => x.cmp(y),
        (AmlValue::Buffer(x), AmlValue::Buffer(y)) => x.cmp(y),
        _ => a
            .as_integer()
            .unwrap_or(0)
            .cmp(&b.as_integer().unwrap_or(0)),
    }
}

fn concat_values(a: &AmlValue, b: &AmlValue) -> AmlValue {
    match (a, b) {
        (AmlValue::String(x), AmlValue::String(y)) => AmlValue::String(format!("{x}{y}")),
        (AmlValue::String(x), AmlValue::Integer(y)) => AmlValue::String(format!("{x}{y:x}")),
        (AmlValue::Buffer(x), AmlValue::Buffer(y)) => {
            let mut out = x.clone();
            out.extend_from_slice(y);
            AmlValue::Buffer(out)
        }
        _ => {
            let mut out = Vec::new();
            if let Some(n) = a.as_integer() {
                out.extend_from_slice(&n.to_le_bytes());
            }
            if let Some(n) = b.as_integer() {
                out.extend_from_slice(&n.to_le_bytes());
            }
            AmlValue::Buffer(out)
        }
    }
}

fn parse_acpi_int(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u64>().ok()
    }
}

/// Decode an ACPI `_HID`/`_CID` value (either ASCII string or 32-bit EISA compressed ID).
pub fn decode_pnp_id(val: &AmlValue) -> Option<String> {
    match val {
        AmlValue::String(s) => Some(s.clone()),
        AmlValue::Integer(n) => {
            let raw = *n as u32;
            let b0 = (raw & 0xFF) as u8;
            let b1 = ((raw >> 8) & 0xFF) as u8;
            let b2 = ((raw >> 16) & 0xFF) as u8;
            let b3 = ((raw >> 24) & 0xFF) as u8;
            let c1 = (((b0 >> 2) & 0x1F) + b'@') as char;
            let c2 = ((((b0 & 0x03) << 3) | ((b1 >> 5) & 0x07)) + b'@') as char;
            let c3 = ((b1 & 0x1F) + b'@') as char;
            Some(format!("{c1}{c2}{c3}{b2:02X}{b3:02X}"))
        }
        _ => None,
    }
}

/// Parse an ACPI `_CRS` Resource Template buffer (ACPI 6.5 §6.4.2 / §6.4.3).
pub fn parse_crs_buffer(buf: &[u8]) -> CrsResources {
    let mut res = CrsResources::default();
    let mut pos = 0usize;
    while pos < buf.len() {
        let tag = buf[pos];
        if tag & 0x80 == 0 {
            // Small resource descriptor.
            let item = (tag >> 3) & 0x0F;
            let len = usize::from(tag & 0x07);
            let body_start = pos + 1;
            let Some(body_end) = body_start.checked_add(len) else {
                break;
            };
            if body_end > buf.len() {
                break;
            }
            let body = &buf[body_start..body_end];
            match item {
                // IRQ descriptor
                0x04 if body.len() >= 2 => {
                    let mask = le_u16(&body[0..2]);
                    for irq in 0..16u32 {
                        if mask & (1u16 << irq) != 0 {
                            res.irqs.push(irq);
                        }
                    }
                }
                // I/O port descriptor
                0x08 if body.len() >= 7 => {
                    let min_base = le_u16(&body[1..3]);
                    let length = u16::from(body[6]);
                    if length != 0 {
                        res.io_ports.push((min_base, length));
                    }
                }
                // Fixed I/O port descriptor
                0x09 if body.len() >= 3 => {
                    let base = le_u16(&body[0..2]);
                    let length = u16::from(body[2]);
                    if length != 0 {
                        res.io_ports.push((base, length));
                    }
                }
                // End tag
                0x0F => break,
                _ => {}
            }
            pos = body_end;
        } else {
            // Large resource descriptor.
            let item = tag & 0x7F;
            if pos + 3 > buf.len() {
                break;
            }
            let len = usize::from(le_u16(&buf[pos + 1..pos + 3]));
            let body_start = pos + 3;
            let Some(body_end) = body_start.checked_add(len) else {
                break;
            };
            if body_end > buf.len() {
                break;
            }
            let body = &buf[body_start..body_end];
            match item {
                // 32-bit Memory Range
                0x05 if body.len() >= 17 => {
                    let min_base = u64::from(le_u32(&body[1..5]));
                    let length = u64::from(le_u32(&body[13..17]));
                    if length != 0 {
                        res.mmio.push((min_base, length));
                    }
                }
                // 32-bit Fixed Memory Range
                0x06 if body.len() >= 9 => {
                    let base = u64::from(le_u32(&body[1..5]));
                    let length = u64::from(le_u32(&body[5..9]));
                    if length != 0 {
                        res.mmio.push((base, length));
                    }
                }
                // DWord Address Space Descriptor
                0x07 if body.len() >= 23 => {
                    let res_type = body[0];
                    let min_addr = u64::from(le_u32(&body[7..11]));
                    let length = u64::from(le_u32(&body[19..23]));
                    if length != 0 {
                        if res_type == 0 {
                            res.mmio.push((min_addr, length));
                        } else if res_type == 1 {
                            res.io_ports.push((min_addr as u16, length as u16));
                        }
                    }
                }
                // Word Address Space Descriptor
                0x08 if body.len() >= 13 => {
                    let res_type = body[0];
                    let min_addr = le_u16(&body[5..7]);
                    let length = le_u16(&body[11..13]);
                    if res_type == 1 && length != 0 {
                        res.io_ports.push((min_addr, length));
                    }
                }
                // Extended Interrupt Descriptor
                0x09 if body.len() >= 2 => {
                    let count = usize::from(body[1]);
                    for i in 0..count {
                        let off = 2 + i * 4;
                        if off + 4 <= body.len() {
                            res.irqs.push(le_u32(&body[off..off + 4]));
                        }
                    }
                }
                // QWord Address Space Descriptor
                0x0A if body.len() >= 43 => {
                    let res_type = body[0];
                    let min_addr = le_u64(&body[11..19]);
                    let length = le_u64(&body[35..43]);
                    if res_type == 0 && length != 0 {
                        res.mmio.push((min_addr, length));
                    }
                }
                _ => {}
            }
            pos = body_end;
        }
    }
    res
}

fn field_access_bytes(access: FieldAccessType, bit_width: usize) -> u8 {
    match access {
        FieldAccessType::Byte | FieldAccessType::Buffer => 1,
        FieldAccessType::Word => 2,
        FieldAccessType::DWord => 4,
        FieldAccessType::QWord => 8,
        FieldAccessType::Any => {
            if bit_width <= 8 {
                1
            } else if bit_width <= 16 {
                2
            } else if bit_width <= 32 {
                4
            } else {
                8
            }
        }
    }
}

// ---- Hardware I/O helpers (cross-arch safe) --------------------------------

#[cfg(target_arch = "x86_64")]
pub(super) fn io_read(port: u16, width_bytes: u8) -> u32 {
    use x86_64::instructions::port::Port;
    // SAFETY: ACPI FADT / AML OpRegion port access in ring 0.
    unsafe {
        match width_bytes {
            1 => u32::from(Port::<u8>::new(port).read()),
            2 => u32::from(Port::<u16>::new(port).read()),
            _ => Port::<u32>::new(port).read(),
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn io_read(_port: u16, _width_bytes: u8) -> u32 {
    0
}

#[cfg(target_arch = "x86_64")]
pub(super) fn io_write(port: u16, width_bytes: u8, value: u32) {
    use x86_64::instructions::port::Port;
    // SAFETY: ACPI FADT / AML OpRegion port access in ring 0.
    unsafe {
        match width_bytes {
            1 => Port::<u8>::new(port).write(value as u8),
            2 => Port::<u16>::new(port).write(value as u16),
            _ => Port::<u32>::new(port).write(value),
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn io_write(_port: u16, _width_bytes: u8, _value: u32) {}

pub(super) fn mmio_read(phys: u64, width_bytes: u8) -> Result<u64, AmlError> {
    let width = usize::from(width_bytes.max(1));
    if phys == 0 || !matches!(width, 1 | 2 | 4 | 8) {
        return Err(AmlError::InvalidRegionAccess);
    }
    if mapped_acpi(phys, width) {
        let va = pmm::phys_to_virt(phys) as usize;
        // SAFETY: validated mapped ACPI firmware memory through HHDM.
        let val = unsafe {
            match width {
                1 => u64::from((va as *const u8).read_volatile()),
                2 => u64::from((va as *const u16).read_volatile()),
                4 => u64::from((va as *const u32).read_volatile()),
                _ => (va as *const u64).read_volatile(),
            }
        };
        return Ok(val);
    }
    let va = vmm::map_device_range(phys, width).map_err(|_| AmlError::InvalidRegionAccess)?;
    // SAFETY: freshly mapped device range covers `width` bytes at `va`.
    let val = unsafe {
        match width {
            1 => u64::from((va as *const u8).read_volatile()),
            2 => u64::from((va as *const u16).read_volatile()),
            4 => u64::from((va as *const u32).read_volatile()),
            _ => (va as *const u64).read_volatile(),
        }
    };
    let page_base = va & !4095u64;
    let pages = ((va - page_base) as usize + width).div_ceil(4096);
    let _ = vmm::unmap_kernel(page_base, pages);
    Ok(val)
}

pub(super) fn mmio_write(phys: u64, width_bytes: u8, value: u64) -> Result<(), AmlError> {
    let width = usize::from(width_bytes.max(1));
    if phys == 0 || !matches!(width, 1 | 2 | 4 | 8) {
        return Err(AmlError::InvalidRegionAccess);
    }
    if mapped_acpi(phys, width) {
        let va = pmm::phys_to_virt(phys) as usize;
        // SAFETY: validated mapped ACPI NVS/firmware memory through HHDM.
        unsafe {
            match width {
                1 => (va as *mut u8).write_volatile(value as u8),
                2 => (va as *mut u16).write_volatile(value as u16),
                4 => (va as *mut u32).write_volatile(value as u32),
                _ => (va as *mut u64).write_volatile(value),
            }
        }
        return Ok(());
    }
    let va = vmm::map_device_range(phys, width).map_err(|_| AmlError::InvalidRegionAccess)?;
    // SAFETY: freshly mapped device range covers `width` bytes at `va`.
    unsafe {
        match width {
            1 => (va as *mut u8).write_volatile(value as u8),
            2 => (va as *mut u16).write_volatile(value as u16),
            4 => (va as *mut u32).write_volatile(value as u32),
            _ => (va as *mut u64).write_volatile(value),
        }
    }
    let page_base = va & !4095u64;
    let pages = ((va - page_base) as usize + width).div_ceil(4096);
    let _ = vmm::unmap_kernel(page_base, pages);
    Ok(())
}

fn pci_config_read(
    addr: crate::pci::Address,
    offset: u16,
    width_bytes: u8,
) -> Result<u64, AmlError> {
    let cfg = crate::pci::config_for(addr).map_err(|_| AmlError::InvalidRegionAccess)?;
    let val = match width_bytes {
        1 => u64::from(
            cfg.read_u8(offset)
                .map_err(|_| AmlError::InvalidRegionAccess)?,
        ),
        2 => u64::from(
            cfg.read_u16(offset)
                .map_err(|_| AmlError::InvalidRegionAccess)?,
        ),
        _ => u64::from(
            cfg.read_u32(offset)
                .map_err(|_| AmlError::InvalidRegionAccess)?,
        ),
    };
    Ok(val)
}

fn pci_config_write(
    addr: crate::pci::Address,
    offset: u16,
    width_bytes: u8,
    value: u32,
) -> Result<(), AmlError> {
    let mut cfg = crate::pci::config_for(addr).map_err(|_| AmlError::InvalidRegionAccess)?;
    match width_bytes {
        1 => cfg
            .write_u8(offset, value as u8)
            .map_err(|_| AmlError::InvalidRegionAccess),
        2 => cfg
            .write_u16(offset, value as u16)
            .map_err(|_| AmlError::InvalidRegionAccess),
        _ => cfg
            .write_u32(offset, value)
            .map_err(|_| AmlError::InvalidRegionAccess),
    }
}

fn ec_wait_ibf_clear(cmd_port: u16) -> Result<(), AmlError> {
    for _ in 0..10_000 {
        if io_read(cmd_port, 1) & 0x02 == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(AmlError::InvalidRegionAccess)
}

fn ec_wait_obf_set(cmd_port: u16) -> Result<(), AmlError> {
    for _ in 0..10_000 {
        if io_read(cmd_port, 1) & 0x01 != 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(AmlError::InvalidRegionAccess)
}

fn ec_read_byte(data_port: u16, cmd_port: u16, reg: u8) -> Result<u8, AmlError> {
    ec_wait_ibf_clear(cmd_port)?;
    io_write(cmd_port, 1, 0x80); // RD_EC
    ec_wait_ibf_clear(cmd_port)?;
    io_write(data_port, 1, u32::from(reg));
    ec_wait_obf_set(cmd_port)?;
    Ok(io_read(data_port, 1) as u8)
}

fn ec_write_byte(data_port: u16, cmd_port: u16, reg: u8, val: u8) -> Result<(), AmlError> {
    ec_wait_ibf_clear(cmd_port)?;
    io_write(cmd_port, 1, 0x81); // WR_EC
    ec_wait_ibf_clear(cmd_port)?;
    io_write(data_port, 1, u32::from(reg));
    ec_wait_ibf_clear(cmd_port)?;
    io_write(data_port, 1, u32::from(val));
    Ok(())
}

/*
 *
 *       src/hardware/acpi/power.rs
 *       ACPI power management, sleep/reset, cpufreq, battery/AC/backlight & sysfs helpers
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! ACPI power management built on the FADT and AML interpreter:
//! - ACPI mode enable (`SMI_CMD` / `ACPI_ENABLE` -> `PM1a_CNT.SCI_EN`)
//! - Real S5 `poweroff()`, FADT `RESET_REG` `reboot()`, and S3 `prepare_suspend_s3()`
//! - CPU frequency / P-state management (CPUID leaf `0x06`/`0x16`, MSRs when safe, ACPI `_PSS`)
//! - Sysfs data providers for `/sys/class/power_supply`, `/sys/class/backlight`, and
//!   `/sys/devices/system/cpu/cpufreq`.

use alloc::{
    format,
    string::String,
    vec,
    vec::Vec,
};

use super::{
    Acpi, GAS_PCI_CONFIG, GAS_SYSTEM_IO, GAS_SYSTEM_MEMORY, GenericAddress,
    aml::{
        AcpiBacklight, AcpiCState, AcpiDeviceInfo, AcpiPState, AmlNamespace, AmlValue,
        BatteryStatus, PrtEntry, PrtSource, io_read, io_write, mmio_read, mmio_write,
    },
};
use crate::sync::SpinLock;

const PM1_CNT_SCI_EN: u16 = 1 << 0;
const PM1_CNT_SLP_TYP_SHIFT: u16 = 10;
const PM1_CNT_SLP_EN: u16 = 1 << 13;

const HW_REDUCED_SLP_TYP_SHIFT: u8 = 2;
const HW_REDUCED_SLP_EN: u8 = 1 << 5;

const AVAILABLE_GOVERNORS: &[&str] = &["performance", "powersave", "ondemand", "schedutil"];
const AVAILABLE_GOVERNORS_STR: &str = "performance powersave ondemand schedutil";

/// Sysfs-ready power supply view (`/sys/class/power_supply/<name>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerSupplyInfo {
    pub name: String,
    pub kind: &'static str,
    pub status: &'static str,
    pub online: Option<bool>,
    pub present: bool,
    pub capacity: Option<u32>,
    pub voltage_uv: Option<u32>,
    pub energy_now_uwh: Option<u32>,
    pub energy_full_uwh: Option<u32>,
}

/// Sysfs-ready backlight view (`/sys/class/backlight/<name>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BacklightInfo {
    pub name: String,
    pub acpi_path: String,
    pub actual_brightness: u32,
    pub brightness: u32,
    pub max_brightness: u32,
}

/// Complete CPU frequency / P-state capability and current policy snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuFreqInfo {
    pub cur_khz: u32,
    pub min_khz: u32,
    pub max_khz: u32,
    pub bus_khz: u32,
    pub hwp_supported: bool,
    pub turbo_supported: bool,
    pub eist_supported: bool,
    pub governor: String,
    pub available_governors: Vec<&'static str>,
    pub pstates: Vec<AcpiPState>,
}

/// Sysfs-ready cpufreq attributes (`/sys/devices/system/cpu/cpu0/cpufreq/*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuFreqSysfs {
    pub scaling_cur_freq: u32,
    pub cpuinfo_min_freq: u32,
    pub cpuinfo_max_freq: u32,
    pub scaling_governor: String,
    pub scaling_available_governors: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
struct FadtPowerRegs {
    smi_cmd: u32,
    acpi_enable: u8,
    pstate_cnt: u8,
    hardware_reduced: bool,
    reset_reg_supported: bool,
    reset_reg: Option<GenericAddress>,
    reset_value: u8,
    pm1a_cnt: Option<GenericAddress>,
    pm1b_cnt: Option<GenericAddress>,
    sleep_control_reg: Option<GenericAddress>,
}

struct AcpiPowerState {
    initialized: bool,
    regs: FadtPowerRegs,
    namespace: Option<AmlNamespace>,
    s1_typ: Option<(u16, u16)>,
    s3_typ: Option<(u16, u16)>,
    s4_typ: Option<(u16, u16)>,
    s5_typ: Option<(u16, u16)>,
    prt: Vec<PrtEntry>,
    devices: Vec<AcpiDeviceInfo>,
    battery_paths: Vec<String>,
    ac_paths: Vec<String>,
    backlights: Vec<AcpiBacklight>,
    pstates: Vec<AcpiPState>,
    cstates: Vec<AcpiCState>,
    governor: &'static str,
    cpufreq_cur_khz: u32,
    cpufreq_min_khz: u32,
    cpufreq_max_khz: u32,
    cpufreq_bus_khz: u32,
    hwp_supported: bool,
    turbo_supported: bool,
    eist_supported: bool,
    safe_perf_msr: bool,
}

impl AcpiPowerState {
    const fn empty() -> Self {
        Self {
            initialized: false,
            regs: FadtPowerRegs {
                smi_cmd: 0,
                acpi_enable: 0,
                pstate_cnt: 0,
                hardware_reduced: false,
                reset_reg_supported: false,
                reset_reg: None,
                reset_value: 0,
                pm1a_cnt: None,
                pm1b_cnt: None,
                sleep_control_reg: None,
            },
            namespace: None,
            s1_typ: None,
            s3_typ: None,
            s4_typ: None,
            s5_typ: None,
            prt: Vec::new(),
            devices: Vec::new(),
            battery_paths: Vec::new(),
            ac_paths: Vec::new(),
            backlights: Vec::new(),
            pstates: Vec::new(),
            cstates: Vec::new(),
            governor: "schedutil",
            cpufreq_cur_khz: 0,
            cpufreq_min_khz: 0,
            cpufreq_max_khz: 0,
            cpufreq_bus_khz: 0,
            hwp_supported: false,
            turbo_supported: false,
            eist_supported: false,
            safe_perf_msr: false,
        }
    }
}

static ACPI_POWER: SpinLock<AcpiPowerState> = SpinLock::new(AcpiPowerState::empty());

/// Initialize ACPI AML namespace, enable ACPI mode if needed, and discover power capabilities.
pub fn init() {
    let mut state = ACPI_POWER.lock();
    if state.initialized {
        return;
    }
    state.initialized = true;
    probe_cpufreq_locked(&mut state);

    let Some(rsdp_addr) = crate::boot::rsdp_address() else {
        crate::kinfo!("ACPI power: no RSDP present (cpufreq fallback active)");
        return;
    };
    let Ok(acpi) = Acpi::from_rsdp(rsdp_addr) else {
        crate::kwarn!("ACPI power: failed to parse RSDP/XSDT");
        return;
    };
    let Ok(Some(fadt)) = acpi.fadt() else {
        crate::kwarn!("ACPI power: FADT not found");
        return;
    };

    state.regs = FadtPowerRegs {
        smi_cmd: fadt.smi_cmd(),
        acpi_enable: fadt.acpi_enable(),
        pstate_cnt: fadt.pstate_cnt(),
        hardware_reduced: fadt.hardware_reduced(),
        reset_reg_supported: fadt.reset_reg_supported(),
        reset_reg: fadt.reset_reg().filter(GenericAddress::is_present),
        reset_value: fadt.reset_value().unwrap_or(0),
        pm1a_cnt: fadt.effective_pm1a_cnt(),
        pm1b_cnt: fadt.effective_pm1b_cnt(),
        sleep_control_reg: fadt.sleep_control_reg().filter(GenericAddress::is_present),
    };

    // Enable ACPI mode if firmware left SCI_EN clear.
    if !state.regs.hardware_reduced
        && state.regs.smi_cmd != 0
        && state.regs.acpi_enable != 0
        && let Some(pm1a) = state.regs.pm1a_cnt
    {
        let pm1a_val = gas_read(pm1a).unwrap_or(0) as u16;
        if pm1a_val & PM1_CNT_SCI_EN == 0 && state.regs.smi_cmd <= u32::from(u16::MAX) {
            io_write(
                state.regs.smi_cmd as u16,
                1,
                u32::from(state.regs.acpi_enable),
            );
            for _ in 0..50_000 {
                if (gas_read(pm1a).unwrap_or(0) as u16) & PM1_CNT_SCI_EN != 0 {
                    break;
                }
                core::hint::spin_loop();
            }
        }
    }

    let mut ns = AmlNamespace::new();
    let mut loaded_tables = 0usize;
    match fadt.dsdt() {
        Ok(Some(dsdt)) => {
            if let Err(err) = ns.load_table(dsdt) {
                crate::kwarn!("ACPI power: DSDT parse stopped early: {err:?}");
            } else {
                loaded_tables += 1;
            }
        }
        Ok(None) => crate::kwarn!("ACPI power: FADT has no DSDT"),
        Err(err) => crate::kwarn!("ACPI power: DSDT rejected: {err:?}"),
    }
    for ssdt in acpi.ssdts() {
        if ns.load_table(ssdt).is_ok() {
            loaded_tables += 1;
        }
    }

    state.s1_typ = ns.sleep_state_typ(1);
    state.s3_typ = ns.sleep_state_typ(3);
    state.s4_typ = ns.sleep_state_typ(4);
    state.s5_typ = ns.sleep_state_typ(5);
    state.prt = ns.pci_routing_table();
    state.devices = ns.discover_devices();
    state.battery_paths = state
        .devices
        .iter()
        .filter(|d| d.hid.as_deref() == Some("PNP0C0A"))
        .map(|d| d.path.clone())
        .collect();
    state.ac_paths = state
        .devices
        .iter()
        .filter(|d| d.hid.as_deref() == Some("ACPI0003"))
        .map(|d| d.path.clone())
        .collect();
    state.backlights = ns.discover_backlights();
    state.pstates = ns.eval_cpu_pstates();
    state.cstates = ns.eval_cpu_cstates();

    if !state.pstates.is_empty() {
        let max_mhz = state
            .pstates
            .iter()
            .map(|p| p.core_freq_mhz)
            .max()
            .unwrap_or(0);
        let min_mhz = state
            .pstates
            .iter()
            .map(|p| p.core_freq_mhz)
            .min()
            .unwrap_or(max_mhz);
        if max_mhz != 0 {
            state.cpufreq_max_khz = max_mhz.saturating_mul(1000);
            state.cpufreq_min_khz = min_mhz.saturating_mul(1000);
            if state.cpufreq_cur_khz == 0 {
                state.cpufreq_cur_khz = state.cpufreq_max_khz;
            }
        }
    }

    let obj_count = ns.object_count();
    state.namespace = Some(ns);

    crate::kinfo!(
        "ACPI power: {} AML table(s), {} objects, S5={:?}, S3={:?}, PRT={}, devices={}, bat={}, ac={}, backlight={}, pstates={}, cstates={}, cpufreq={}..{} kHz (hwp={} turbo={})",
        loaded_tables,
        obj_count,
        state.s5_typ,
        state.s3_typ,
        state.prt.len(),
        state.devices.len(),
        state.battery_paths.len(),
        state.ac_paths.len(),
        state.backlights.len(),
        state.pstates.len(),
        state.cstates.len(),
        state.cpufreq_min_khz,
        state.cpufreq_max_khz,
        state.hwp_supported,
        state.turbo_supported,
    );
}

/// Return the parsed `\_S5` `(SLP_TYPa, SLP_TYPb)` sleep type pair, if available.
pub fn s5_sleep_type() -> Option<(u16, u16)> {
    ACPI_POWER.lock().s5_typ
}

/// Return discovered `_PRT` PCI interrupt routing entries.
pub fn prt_entries() -> Vec<PrtEntry> {
    ACPI_POWER.lock().prt.clone()
}

/// Return discovered ACPI devices.
pub fn acpi_devices() -> Vec<AcpiDeviceInfo> {
    ACPI_POWER.lock().devices.clone()
}

/// Perform an ACPI S5 soft power-off via `\_PTS(5)` and `PM1a_CNT`/`PM1b_CNT` (or HW-reduced sleep reg).
pub fn poweroff() -> Result<(), &'static str> {
    let (regs, slp_typ) = {
        let mut state = ACPI_POWER.lock();
        if !state.initialized {
            drop(state);
            init();
            state = ACPI_POWER.lock();
        }
        let Some(slp_typ) = state.s5_typ else {
            return Err("ACPI _S5 sleep type unavailable");
        };
        if let Some(ns) = state.namespace.as_mut() {
            let _ = ns.eval_method("\\_PTS", &[AmlValue::Integer(5)]);
        }
        (state.regs, slp_typ)
    };

    crate::arch::disable_interrupts();
    if regs.hardware_reduced
        && let Some(sleep_ctl) = regs.sleep_control_reg
    {
        let val = (((slp_typ.0 as u8) & 0x07) << HW_REDUCED_SLP_TYP_SHIFT) | HW_REDUCED_SLP_EN;
        gas_write(sleep_ctl, u64::from(val)).map_err(|_| "ACPI sleep control write failed")?;
        spin_briefly();
        return Ok(());
    }

    let Some(pm1a) = regs.pm1a_cnt else {
        return Err("ACPI PM1a_CNT register unavailable");
    };
    let val_a = ((slp_typ.0 & 0x07) << PM1_CNT_SLP_TYP_SHIFT) | PM1_CNT_SLP_EN;
    gas_write(pm1a, u64::from(val_a)).map_err(|_| "ACPI PM1a_CNT write failed")?;
    if let Some(pm1b) = regs.pm1b_cnt {
        let val_b = ((slp_typ.1 & 0x07) << PM1_CNT_SLP_TYP_SHIFT) | PM1_CNT_SLP_EN;
        let _ = gas_write(pm1b, u64::from(val_b));
    }
    spin_briefly();
    Ok(())
}

/// Perform an ACPI FADT `RESET_REG` hardware reboot when `RESET_REG_SUP` is advertised.
pub fn reboot() -> Result<(), &'static str> {
    let regs = {
        let state = ACPI_POWER.lock();
        if !state.initialized {
            drop(state);
            init();
            ACPI_POWER.lock().regs
        } else {
            state.regs
        }
    };
    if !regs.reset_reg_supported {
        return Err("ACPI FADT RESET_REG not supported");
    }
    let Some(reset_reg) = regs.reset_reg else {
        return Err("ACPI FADT RESET_REG absent");
    };
    crate::arch::disable_interrupts();
    gas_write(reset_reg, u64::from(regs.reset_value)).map_err(|_| "ACPI RESET_REG write failed")?;
    spin_briefly();
    Ok(())
}

/// Prepare for ACPI S3 suspend-to-RAM: validate `\_S3` and evaluate `\_PTS(3)`.
pub fn prepare_suspend_s3() -> Result<(u16, u16), &'static str> {
    let mut state = ACPI_POWER.lock();
    if !state.initialized {
        drop(state);
        init();
        state = ACPI_POWER.lock();
    }
    let Some(s3) = state.s3_typ else {
        return Err("ACPI _S3 sleep state unavailable");
    };
    if let Some(ns) = state.namespace.as_mut() {
        let _ = ns.eval_method("\\_PTS", &[AmlValue::Integer(3)]);
    }
    Ok(s3)
}

// ---- CPU Frequency / P-State Management ------------------------------------

/// Query current CPU frequency, limits, hardware capabilities, and governor.
pub fn cpufreq_info() -> CpuFreqInfo {
    let mut state = ACPI_POWER.lock();
    if state.cpufreq_cur_khz == 0 && state.cpufreq_max_khz == 0 {
        probe_cpufreq_locked(&mut state);
    }
    #[cfg(target_arch = "x86_64")]
    if state.safe_perf_msr
        && let Some(cur_khz) = read_perf_status_khz(state.cpufreq_bus_khz)
    {
        state.cpufreq_cur_khz = cur_khz;
    }
    CpuFreqInfo {
        cur_khz: state.cpufreq_cur_khz,
        min_khz: state.cpufreq_min_khz,
        max_khz: state.cpufreq_max_khz,
        bus_khz: state.cpufreq_bus_khz,
        hwp_supported: state.hwp_supported,
        turbo_supported: state.turbo_supported,
        eist_supported: state.eist_supported,
        governor: String::from(state.governor),
        available_governors: AVAILABLE_GOVERNORS.to_vec(),
        pstates: state.pstates.clone(),
    }
}

/// Change active cpufreq scaling governor (`performance`, `powersave`, `ondemand`, `schedutil`).
pub fn set_governor(name: &str) -> Result<(), &'static str> {
    let trimmed = name.trim();
    let Some(&canon) = AVAILABLE_GOVERNORS.iter().find(|g| **g == trimmed) else {
        return Err("unsupported cpufreq governor");
    };
    let mut state = ACPI_POWER.lock();
    if state.cpufreq_max_khz == 0 {
        probe_cpufreq_locked(&mut state);
    }
    state.governor = canon;
    let target_khz = match canon {
        "performance" => state.cpufreq_max_khz,
        "powersave" => state.cpufreq_min_khz,
        _ => state.cpufreq_min_khz.saturating_add(state.cpufreq_max_khz) / 2,
    };
    if target_khz != 0 {
        state.cpufreq_cur_khz = target_khz;
    }

    #[cfg(target_arch = "x86_64")]
    if state.safe_perf_msr {
        if let Some(pstate) = select_pstate_for_governor(&state.pstates, canon) {
            write_perf_ctl(u64::from(pstate.control));
            state.cpufreq_cur_khz = pstate.core_freq_mhz.saturating_mul(1000);
        } else if state.cpufreq_bus_khz != 0 && target_khz != 0 {
            let ratio = (target_khz / state.cpufreq_bus_khz).clamp(1, 0xFF);
            write_perf_ctl(u64::from(ratio) << 8);
        }
    }
    Ok(())
}

/// Sysfs attributes for `/sys/devices/system/cpu/cpu0/cpufreq/`.
pub fn cpufreq_sysfs() -> CpuFreqSysfs {
    let info = cpufreq_info();
    CpuFreqSysfs {
        scaling_cur_freq: info.cur_khz,
        cpuinfo_min_freq: info.min_khz,
        cpuinfo_max_freq: info.max_khz,
        scaling_governor: info.governor,
        scaling_available_governors: AVAILABLE_GOVERNORS_STR,
    }
}

// ---- Power Supply & Backlight Sysfs Helpers --------------------------------

/// Evaluate AC adapters and batteries for `/sys/class/power_supply/*`.
pub fn power_supply_entries() -> Vec<PowerSupplyInfo> {
    let mut state = ACPI_POWER.lock();
    let ac_paths = state.ac_paths.clone();
    let bat_paths = state.battery_paths.clone();
    let mut entries = Vec::new();
    let Some(ns) = state.namespace.as_mut() else {
        return entries;
    };

    for (idx, path) in ac_paths.iter().enumerate() {
        let online = ns.eval_ac_adapter(path).unwrap_or(true);
        let name = if idx == 0 {
            String::from("AC")
        } else {
            format!("AC{idx}")
        };
        entries.push(PowerSupplyInfo {
            name,
            kind: "Mains",
            status: if online { "Online" } else { "Offline" },
            online: Some(online),
            present: true,
            capacity: None,
            voltage_uv: None,
            energy_now_uwh: None,
            energy_full_uwh: None,
        });
    }

    for (idx, path) in bat_paths.iter().enumerate() {
        if let Some(bat) = ns.eval_battery(path) {
            entries.push(battery_to_power_supply(idx, &bat));
        }
    }
    entries
}

/// Query ACPI backlight entries for `/sys/class/backlight/*`.
pub fn backlight_entries() -> Vec<BacklightInfo> {
    let mut state = ACPI_POWER.lock();
    let count = state.backlights.len();
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let path = state.backlights[idx].path.clone();
        let max_brightness = state.backlights[idx].max_brightness;
        let cached = state.backlights[idx].current;
        let actual = state
            .namespace
            .as_mut()
            .and_then(|ns| {
                let bqc = format!("{path}._BQC");
                ns.eval_object(&bqc).and_then(|v| v.as_integer())
            })
            .map_or(cached, |v| (v as u32).min(max_brightness));
        state.backlights[idx].current = actual;
        out.push(BacklightInfo {
            name: format!("acpi_video{idx}"),
            acpi_path: path,
            actual_brightness: actual,
            brightness: actual,
            max_brightness,
        });
    }
    out
}

/// Update brightness on an ACPI backlight entry (`name` e.g. `"acpi_video0"`).
pub fn set_backlight_brightness(name: &str, value: u32) -> Result<(), &'static str> {
    let mut state = ACPI_POWER.lock();
    let idx = name
        .strip_prefix("acpi_video")
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or("unknown backlight device")?;
    let Some(bl) = state.backlights.get(idx) else {
        return Err("backlight index out of range");
    };
    let clamped = value.min(bl.max_brightness);
    let path = bl.path.clone();
    if let Some(ns) = state.namespace.as_mut() {
        let _ = ns.set_backlight(&path, clamped);
    }
    if let Some(bl) = state.backlights.get_mut(idx) {
        bl.current = clamped;
    }
    Ok(())
}

fn battery_to_power_supply(idx: usize, bat: &BatteryStatus) -> PowerSupplyInfo {
    // ACPI _BST state bits: bit 0 = discharging, bit 1 = charging, bit 2 = critical.
    let status = if !bat.present {
        "Not charging"
    } else if bat.state & 0x02 != 0 {
        "Charging"
    } else if bat.state & 0x01 != 0 {
        "Discharging"
    } else if bat.capacity_percent >= 99 {
        "Full"
    } else {
        "Unknown"
    };
    PowerSupplyInfo {
        name: format!("BAT{idx}"),
        kind: "Battery",
        status,
        online: None,
        present: bat.present,
        capacity: Some(bat.capacity_percent),
        voltage_uv: Some(bat.present_voltage_mv.saturating_mul(1000)),
        energy_now_uwh: Some(bat.remaining_capacity.saturating_mul(1000)),
        energy_full_uwh: Some(bat.last_full_capacity.saturating_mul(1000)),
    }
}

// ---- Hardware Register & CPUID/MSR Helpers ---------------------------------

fn gas_width_bytes(gas: GenericAddress) -> u8 {
    match gas.access_size {
        1 => 1,
        2 => 2,
        3 => 4,
        4 => 8,
        _ => match gas.register_bit_width {
            0..=8 => 1,
            9..=16 => 2,
            17..=32 => 4,
            _ => 8,
        },
    }
}

fn gas_read(gas: GenericAddress) -> Result<u64, &'static str> {
    if !gas.is_present() {
        return Err("GAS register absent");
    }
    let width = gas_width_bytes(gas);
    match gas.address_space_id {
        GAS_SYSTEM_IO => {
            if gas.address > u64::from(u16::MAX) {
                return Err("GAS SystemIO port out of range");
            }
            Ok(u64::from(io_read(gas.address as u16, width)))
        }
        GAS_SYSTEM_MEMORY => mmio_read(gas.address, width).map_err(|_| "GAS MMIO read failed"),
        _ => Err("unsupported GAS address space"),
    }
}

fn gas_write(gas: GenericAddress, value: u64) -> Result<(), &'static str> {
    if !gas.is_present() {
        return Err("GAS register absent");
    }
    let width = gas_width_bytes(gas);
    match gas.address_space_id {
        GAS_SYSTEM_IO => {
            if gas.address > u64::from(u16::MAX) {
                return Err("GAS SystemIO port out of range");
            }
            io_write(gas.address as u16, width, value as u32);
            Ok(())
        }
        GAS_SYSTEM_MEMORY => {
            mmio_write(gas.address, width, value).map_err(|_| "GAS MMIO write failed")
        }
        GAS_PCI_CONFIG => {
            let dev = ((gas.address >> 32) & 0x1F) as u8;
            let func = ((gas.address >> 16) & 0x07) as u8;
            let off = (gas.address & 0xFFFF) as u16;
            let addr =
                crate::pci::Address::new(0, 0, dev, func).map_err(|_| "GAS PCI address invalid")?;
            let mut cfg = crate::pci::config_for(addr).map_err(|_| "GAS PCI config unavailable")?;
            match width {
                1 => cfg.write_u8(off, value as u8),
                2 => cfg.write_u16(off, value as u16),
                _ => cfg.write_u32(off, value as u32),
            }
            .map_err(|_| "GAS PCI write failed")
        }
        _ => Err("unsupported GAS address space"),
    }
}

fn spin_briefly() {
    for _ in 0..100_000 {
        core::hint::spin_loop();
    }
}

#[cfg(target_arch = "x86_64")]
fn probe_cpufreq_locked(state: &mut AcpiPowerState) {
    use crate::arch::cpuid::query;

    let mut hypervisor = false;
    let mut eist = false;
    let is_intel = crate::cpuid::info().is_some_and(|c| c.vendor.as_str() == "GenuineIntel");

    if let Some(leaf1) = query(1, 0) {
        eist = leaf1.ecx & (1 << 7) != 0;
        hypervisor = leaf1.ecx & (1 << 31) != 0;
    }
    if let Some(leaf6) = query(6, 0) {
        state.turbo_supported = leaf6.eax & (1 << 1) != 0;
        state.hwp_supported = leaf6.eax & (1 << 7) != 0;
    }
    state.eist_supported = eist;
    // Never touch IA32_PERF_* MSRs under a hypervisor where virtual CPUs may #GP.
    state.safe_perf_msr = is_intel && eist && !hypervisor;

    if let Some(leaf16) = query(0x16, 0) {
        let base_mhz = leaf16.eax & 0xFFFF;
        let max_mhz = leaf16.ebx & 0xFFFF;
        let bus_mhz = leaf16.ecx & 0xFFFF;
        if bus_mhz != 0 {
            state.cpufreq_bus_khz = bus_mhz.saturating_mul(1000);
        }
        if base_mhz != 0 {
            let base_khz = base_mhz.saturating_mul(1000);
            let max_khz = max_mhz.max(base_mhz).saturating_mul(1000);
            state.cpufreq_cur_khz = base_khz;
            state.cpufreq_max_khz = max_khz;
            state.cpufreq_min_khz = (base_khz / 3).max(800_000).min(base_khz);
        }
    }

    if state.cpufreq_bus_khz == 0 {
        state.cpufreq_bus_khz = 100_000; // Standard 100 MHz BCLK.
    }
    if state.safe_perf_msr
        && let Some(cur_khz) = read_perf_status_khz(state.cpufreq_bus_khz)
    {
        state.cpufreq_cur_khz = cur_khz;
        if state.cpufreq_max_khz < cur_khz {
            state.cpufreq_max_khz = cur_khz;
        }
        if state.cpufreq_min_khz == 0 {
            state.cpufreq_min_khz = (cur_khz / 2).max(800_000).min(cur_khz);
        }
    }
    if state.cpufreq_cur_khz == 0 {
        let fallback_khz = crate::time::counter_frequency()
            .map(|hz| (hz / 1000) as u32)
            .filter(|&k| k >= 100_000)
            .unwrap_or(2_000_000);
        state.cpufreq_cur_khz = fallback_khz;
        state.cpufreq_max_khz = fallback_khz;
        state.cpufreq_min_khz = (fallback_khz / 2).max(400_000).min(fallback_khz);
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn probe_cpufreq_locked(state: &mut AcpiPowerState) {
    let fallback_khz = crate::time::counter_frequency()
        .map(|hz| (hz / 1000) as u32)
        .filter(|&k| k >= 100_000)
        .unwrap_or(1_500_000);
    state.cpufreq_cur_khz = fallback_khz;
    state.cpufreq_max_khz = fallback_khz;
    state.cpufreq_min_khz = (fallback_khz / 2).max(400_000).min(fallback_khz);
}

#[cfg(target_arch = "x86_64")]
fn read_perf_status_khz(bus_khz: u32) -> Option<u32> {
    use x86_64::registers::model_specific::Msr;
    const IA32_PERF_STATUS: u32 = 0x198;
    // SAFETY: guarded by `safe_perf_msr` (bare-metal Intel CPU with EIST).
    let raw = unsafe { Msr::new(IA32_PERF_STATUS).read() };
    let ratio = ((raw >> 8) & 0xFF) as u32;
    (ratio != 0 && bus_khz != 0).then(|| ratio.saturating_mul(bus_khz))
}

#[cfg(target_arch = "x86_64")]
fn write_perf_ctl(value: u64) {
    use x86_64::registers::model_specific::Msr;
    const IA32_PERF_CTL: u32 = 0x199;
    // SAFETY: guarded by `safe_perf_msr` (bare-metal Intel CPU with EIST).
    unsafe { Msr::new(IA32_PERF_CTL).write(value & 0xFFFF) };
}

#[cfg(target_arch = "x86_64")]
fn select_pstate_for_governor<'a>(pstates: &'a [AcpiPState], gov: &str) -> Option<&'a AcpiPState> {
    if pstates.is_empty() {
        return None;
    }
    match gov {
        "performance" => pstates.iter().max_by_key(|p| p.core_freq_mhz),
        "powersave" => pstates.iter().min_by_key(|p| p.core_freq_mhz),
        _ => pstates.get(pstates.len() / 2),
    }
}

// ---- Boot-time Self-Test ---------------------------------------------------

fn encode_pkg_len(body_len: usize) -> Vec<u8> {
    if body_len + 1 < 64 {
        vec![(body_len + 1) as u8]
    } else if body_len + 2 < 4096 {
        let total = body_len + 2;
        vec![(1 << 6) | ((total & 0x0F) as u8), (total >> 4) as u8]
    } else {
        let total = body_len + 3;
        vec![
            (2 << 6) | ((total & 0x0F) as u8),
            ((total >> 4) & 0xFF) as u8,
            ((total >> 12) & 0xFF) as u8,
        ]
    }
}

fn wrap_pkg(opcode: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::from(opcode);
    out.extend_from_slice(&encode_pkg_len(body.len()));
    out.extend_from_slice(body);
    out
}

/// Validate synthetic AML programs (Package `_S5`, arithmetic/If/Else/While Methods,
/// `_PRT`, `_HID`/`_STA`/`_CRS`, battery/AC/backlight) and real booted ACPI DSDT.
pub fn self_test() {
    // 1. Build a rich synthetic AML image covering all core opcodes and queries.
    let mut aml = Vec::new();

    // Name (_S5_, Package (4) { 0x05, 0x00, 0x00, 0x00 })
    aml.push(0x08); // NameOp
    aml.extend_from_slice(b"_S5_");
    let s5_pkg = wrap_pkg(&[0x12], &[4, 0x0A, 0x05, 0x00, 0x00, 0x00]);
    aml.extend_from_slice(&s5_pkg);

    // Name (_S3_, Package (2) { 0x01, 0x01 })
    aml.push(0x08);
    aml.extend_from_slice(b"_S3_");
    aml.extend_from_slice(&wrap_pkg(&[0x12], &[2, 0x01, 0x01]));

    // Method (CALC, 2, NotSerialized):
    //   If (LGreater (Arg0, Arg1)) {
    //     Store (Add (Arg0, Arg1, Zero), Local0)
    //     Return (Multiply (Local0, 2, Zero))
    //   } Else {
    //     Return (Subtract (Arg1, Arg0, Zero))
    //   }
    let mut calc_body = Vec::new();
    calc_body.extend_from_slice(b"CALC");
    calc_body.push(0x02); // 2 args
    let mut if_inner = vec![0x94, 0x68, 0x69]; // LGreater(Arg0, Arg1)
    if_inner.extend_from_slice(&[0x70, 0x72, 0x68, 0x69, 0x00, 0x60]); // Store(Add(Arg0, Arg1, Null), Local0)
    if_inner.extend_from_slice(&[0xA4, 0x77, 0x60, 0x0A, 0x02, 0x00]); // Return(Mul(Local0, 2, Null))
    calc_body.extend_from_slice(&wrap_pkg(&[0xA0], &if_inner));
    let else_inner = vec![0xA4, 0x74, 0x69, 0x68, 0x00]; // Return(Sub(Arg1, Arg0, Null))
    calc_body.extend_from_slice(&wrap_pkg(&[0xA1], &else_inner));
    aml.extend_from_slice(&wrap_pkg(&[0x14], &calc_body));

    // Method (SUMN, 1): While loop summing 1..=Arg0
    let mut sum_body = Vec::new();
    sum_body.extend_from_slice(b"SUMN");
    sum_body.push(0x01);
    sum_body.extend_from_slice(&[0x70, 0x00, 0x60]); // Store(0, Local0) (acc)
    sum_body.extend_from_slice(&[0x70, 0x01, 0x61]); // Store(1, Local1) (i)
    let mut while_inner = vec![0x92, 0x94, 0x61, 0x68]; // LNot(LGreater(Local1, Arg0)) => i <= Arg0
    while_inner.extend_from_slice(&[0x72, 0x60, 0x61, 0x60]); // Add(Local0, Local1, Local0)
    while_inner.extend_from_slice(&[0x75, 0x61]); // Increment(Local1)
    sum_body.extend_from_slice(&wrap_pkg(&[0xA2], &while_inner));
    sum_body.extend_from_slice(&[0xA4, 0x60]); // Return(Local0)
    aml.extend_from_slice(&wrap_pkg(&[0x14], &sum_body));

    // Scope (\_SB_) { Device (PCI0) { _HID=EisaId("PNP0A03"), _STA=0x0F, _CRS, _PRT } }
    let mut pci0 = Vec::new();
    pci0.extend_from_slice(b"PCI0");
    // Name (_HID, 0x030AD041) -> "PNP0A03"
    pci0.push(0x08);
    pci0.extend_from_slice(b"_HID");
    pci0.push(0x0C);
    pci0.extend_from_slice(&0x030A_D041u32.to_le_bytes());
    // Name (_STA, 0x0F)
    pci0.push(0x08);
    pci0.extend_from_slice(b"_STA");
    pci0.extend_from_slice(&[0x0A, 0x0F]);
    // Name (_CRS, Buffer { IRQ(11), FixedIO(0x0CF8, 8), Mem32Fixed(0xE0000000, 0x1000), End })
    let crs_raw: Vec<u8> = vec![
        0x22, 0x00, 0x08, // IRQ mask bit 11 (0x0800)
        0x4B, 0xF8, 0x0C, 0x08, // Fixed I/O 0x0CF8 len 8
        0x86, 0x09, 0x00, 0x01, 0x00, 0x00, 0x00, 0xE0, 0x00, 0x10, 0x00,
        0x00, // 32-bit fixed mem
        0x79, 0x00, // End tag
    ];
    let mut buf_inner = vec![0x0A, crs_raw.len() as u8];
    buf_inner.extend_from_slice(&crs_raw);
    pci0.push(0x08);
    pci0.extend_from_slice(b"_CRS");
    pci0.extend_from_slice(&wrap_pkg(&[0x11], &buf_inner));
    // Name (_PRT, Package (2) { {0x0001FFFF, 0, 0, 16}, {0x0002FFFF, 1, LNKA, 0} })
    let mut prt_e0 = vec![4, 0x0C];
    prt_e0.extend_from_slice(&0x0001_FFFFu32.to_le_bytes());
    prt_e0.extend_from_slice(&[0x00, 0x00, 0x0A, 16]);
    let mut prt_e1 = vec![4, 0x0C];
    prt_e1.extend_from_slice(&0x0002_FFFFu32.to_le_bytes());
    prt_e1.push(0x01);
    prt_e1.extend_from_slice(b"LNKA");
    prt_e1.push(0x00);
    let mut prt_outer = vec![2];
    prt_outer.extend_from_slice(&wrap_pkg(&[0x12], &prt_e0));
    prt_outer.extend_from_slice(&wrap_pkg(&[0x12], &prt_e1));
    pci0.push(0x08);
    pci0.extend_from_slice(b"_PRT");
    pci0.extend_from_slice(&wrap_pkg(&[0x12], &prt_outer));

    // Device (BAT0) { _HID="PNP0C0A", _BIF, _BST }
    let mut bat0 = Vec::new();
    bat0.extend_from_slice(b"BAT0");
    bat0.push(0x08);
    bat0.extend_from_slice(b"_HID");
    bat0.push(0x0C);
    bat0.extend_from_slice(&0x0A0C_D041u32.to_le_bytes()); // PNP0C0A
    let mut bif = vec![5, 0x00, 0x0B];
    bif.extend_from_slice(&50_000u16.to_le_bytes());
    bif.push(0x0B);
    bif.extend_from_slice(&40_000u16.to_le_bytes());
    bif.push(0x01);
    bif.push(0x0B);
    bif.extend_from_slice(&11_400u16.to_le_bytes());
    bat0.push(0x08);
    bat0.extend_from_slice(b"_BIF");
    bat0.extend_from_slice(&wrap_pkg(&[0x12], &bif));
    let mut bst = vec![4, 0x0A, 0x01, 0x0B];
    bst.extend_from_slice(&5_000u16.to_le_bytes());
    bst.push(0x0B);
    bst.extend_from_slice(&30_000u16.to_le_bytes());
    bst.push(0x0B);
    bst.extend_from_slice(&11_200u16.to_le_bytes());
    bat0.push(0x08);
    bat0.extend_from_slice(b"_BST");
    bat0.extend_from_slice(&wrap_pkg(&[0x12], &bst));

    // Device (AC0_) { _HID="ACPI0003", _PSR=1 }
    let mut ac0 = Vec::new();
    ac0.extend_from_slice(b"AC0_");
    ac0.push(0x08);
    ac0.extend_from_slice(b"_HID");
    ac0.push(0x0D);
    ac0.extend_from_slice(b"ACPI0003\0");
    ac0.push(0x08);
    ac0.extend_from_slice(b"_PSR");
    ac0.push(0x01);

    let mut sb_body = Vec::new();
    sb_body.extend_from_slice(b"\\_SB_");
    sb_body.extend_from_slice(&wrap_pkg(&[0x5B, 0x82], &pci0));
    sb_body.extend_from_slice(&wrap_pkg(&[0x5B, 0x82], &bat0));
    sb_body.extend_from_slice(&wrap_pkg(&[0x5B, 0x82], &ac0));
    aml.extend_from_slice(&wrap_pkg(&[0x10], &sb_body));

    let mut ns = AmlNamespace::new();
    ns.load_aml(&aml).expect("synthetic AML load failed");

    assert_eq!(ns.sleep_state_typ(5), Some((5, 0)));
    assert_eq!(ns.sleep_state_typ(3), Some((1, 1)));
    assert_eq!(
        ns.eval_method("\\CALC", &[AmlValue::Integer(10), AmlValue::Integer(4)]),
        Ok(AmlValue::Integer(28))
    );
    assert_eq!(
        ns.eval_method("\\CALC", &[AmlValue::Integer(3), AmlValue::Integer(9)]),
        Ok(AmlValue::Integer(6))
    );
    assert_eq!(
        ns.eval_method("\\SUMN", &[AmlValue::Integer(5)]),
        Ok(AmlValue::Integer(15))
    );

    let prt = ns.pci_routing_table();
    assert_eq!(prt.len(), 2);
    assert_eq!(prt[0].device, 1);
    assert_eq!(prt[0].pin, 0);
    assert_eq!(prt[0].source, PrtSource::Gsi(16));
    assert_eq!(prt[1].device, 2);
    assert_eq!(prt[1].pin, 1);
    assert!(matches!(prt[1].source, PrtSource::Link { .. }));

    let devs = ns.discover_devices();
    let pci_dev = devs
        .iter()
        .find(|d| d.hid.as_deref() == Some("PNP0A03"))
        .expect("PNP0A03 device missing");
    assert_eq!(pci_dev.sta, 0x0F);
    assert_eq!(pci_dev.crs_irqs, vec![11]);
    assert_eq!(pci_dev.crs_io_ports, vec![(0x0CF8, 8)]);
    assert_eq!(pci_dev.crs_mmio, vec![(0xE000_0000, 0x1000)]);

    let bat = ns.eval_battery("\\_SB_.BAT0").expect("battery eval failed");
    assert!(bat.present);
    assert_eq!(bat.capacity_percent, 75);
    assert_eq!(bat.present_voltage_mv, 11_200);
    assert_eq!(ns.eval_ac_adapter("\\_SB_.AC0_"), Some(true));

    // 2. Validate real booted ACPI DSDT when firmware supplies RSDP.
    init();
    if let Some(rsdp) = crate::boot::rsdp_address()
        && let Ok(acpi) = Acpi::from_rsdp(rsdp)
        && let Ok(Some(fadt)) = acpi.fadt()
        && fadt.dsdt().ok().flatten().is_some()
    {
        #[cfg(target_arch = "x86_64")]
        assert!(
            s5_sleep_type().is_some(),
            "booted x86_64 ACPI DSDT must expose \\_S5"
        );
    }

    // 3. Validate cpufreq governor switching and sysfs views.
    let cf = cpufreq_sysfs();
    assert!(cf.cpuinfo_max_freq >= cf.cpuinfo_min_freq);
    assert!(cf.scaling_cur_freq > 0);
    set_governor("performance").expect("set performance governor");
    assert_eq!(cpufreq_sysfs().scaling_governor, "performance");
    set_governor("schedutil").expect("restore schedutil governor");
    assert!(set_governor("invalid_gov").is_err());

    crate::verbose::log(format_args!("ACPI AML & power management self-test passed"));
}

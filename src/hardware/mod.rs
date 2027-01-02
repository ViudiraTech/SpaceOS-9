/*
 *
 *       src/hardware/mod.rs
 *       Firmware discovery and hardware reporting
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

pub mod acpi;
pub mod fdt;
pub mod i2c;
pub mod ps2;

use crate::boot;

pub fn report() {
    if let Some(address) = boot::rsdp_address() {
        match acpi::Acpi::from_rsdp(address) {
            Ok(acpi) => {
                crate::kinfo!("acpi: RSDP revision {}", acpi.revision());
                match acpi.madt() {
                    Ok(Some(madt)) => crate::kinfo!(
                        "acpi: madt: {} enabled processors, controller {:#x}",
                        madt.enabled_processor_count(),
                        madt.local_controller_address()
                    ),
                    Ok(None) => crate::kwarn!("acpi: madt missing"),
                    Err(error) => crate::kwarn!("acpi: madt rejected: {error:?}"),
                }
                match acpi.fadt() {
                    Ok(Some(fadt)) => crate::kinfo!(
                        "acpi: fadt: SCI {} hardware_reduced={} DSDT={}",
                        fadt.sci_interrupt(),
                        fadt.hardware_reduced(),
                        fadt.dsdt().ok().flatten().is_some()
                    ),
                    Ok(None) => crate::kwarn!("acpi: fadt missing"),
                    Err(error) => crate::kwarn!("acpi: fadt rejected: {error:?}"),
                }
                if let Ok(Some(mcfg)) = acpi.mcfg() {
                    crate::kinfo!("acpi: mcfg: {} PCI segments", mcfg.segments().count());
                }
                if let Ok(Some(srat)) = acpi.srat() {
                    crate::kinfo!(
                        "acpi: srat: {} memory affinities",
                        srat.memory_affinities().count()
                    );
                }
            }
            Err(error) => crate::kwarn!("acpi: rejected: {error:?}"),
        }
    }
    if let Some(address) = boot::dtb_address() {
        match fdt::Fdt::from_boot_address(address) {
            Ok(tree) => {
                let header = tree.header();
                crate::kinfo!("dtb: {} bytes, v{}", tree.len(), header.version);
                if let Ok(root) = tree.root() {
                    if let Some(model) = root.property("model").and_then(|p| p.as_str()) {
                        crate::kinfo!("dtb: model: {model}");
                    }
                    if let Some(compat) = root.property("compatible").and_then(|p| p.as_str()) {
                        crate::kinfo!("dtb: compatible: {compat}");
                    }
                }
                let rsv_count = tree.memory_reservations().count();
                if rsv_count > 0 {
                    crate::kinfo!("dtb: {rsv_count} reserved memory regions");
                }
                if let Some(chosen) = tree.chosen() {
                    if let Some(stdout) = chosen.stdout_path() {
                        crate::kinfo!("dtb: chosen stdout: {stdout}");
                    }
                    if let Some(bootargs) = chosen.bootargs()
                        && !bootargs.is_empty()
                    {
                        crate::kinfo!("dtb: chosen bootargs: {bootargs}");
                    }
                }
            }
            Err(error) => crate::kwarn!("dtb: rejected: {error:?}"),
        }
    }
}

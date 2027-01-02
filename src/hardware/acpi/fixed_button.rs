/*
 *
 *       src/hardware/acpi/fixed_button.rs
 *       ACPI fixed-feature power button input
 *
 *       Copyright (C) 2027 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{
    Acpi, GAS_SYSTEM_IO, GenericAddress, Madt, MadtEntry,
    aml::{io_read, io_write},
};
use crate::{
    arch::apic::{self, Polarity, Route, Trigger},
    boot, input,
    sched::{self, WaitQueueHead},
    sync::SpinLock,
};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const FADT_PWR_BUTTON: u32 = 1 << 4;
const SCI_EN: u32 = 1;
const PWRBTN: u32 = 1 << 8;
const BUS_HOST: u16 = 0x19;
const KEY_POWER: u16 = 116;
const MAX_UNEXPLAINED: u8 = 8;

struct Sci {
    route: Route,
    banks: [Option<u16>; 2],
    unexplained: u8,
}

static SCI: SpinLock<Option<Sci>> = SpinLock::new(None);
static EVENTS: WaitQueueHead = WaitQueueHead::new();
static PRESSES: AtomicU32 = AtomicU32::new(0);
static STOPPED: AtomicBool = AtomicBool::new(false);

fn io_block(extended: Option<GenericAddress>, legacy: u32, bytes: u8) -> Option<GenericAddress> {
    extended.filter(GenericAddress::is_present).or_else(|| {
        (legacy != 0).then_some(GenericAddress::system_io(legacy, bytes.saturating_mul(8)))
    })
}

fn port(gas: GenericAddress, bytes: u8, access: u8) -> Option<u16> {
    (bytes != 0
        && gas.is_present()
        && gas.address_space_id == GAS_SYSTEM_IO
        && gas.register_bit_offset == 0
        && (gas.access_size == 0 || gas.access_size == access)
        && gas.address <= u64::from(u16::MAX) - u64::from(bytes - 1))
    .then_some(gas.address as u16)
}

fn pm_port(gas: GenericAddress, bytes: u8) -> Option<u16> {
    (gas.register_bit_width == bytes * 8 && gas.address & 1 == 0)
        .then(|| port(gas, bytes, 2))
        .flatten()
}

fn gpe_disabled(extended: Option<GenericAddress>, legacy: u32, bytes: u8) -> bool {
    match io_block(extended, legacy, bytes) {
        None => bytes == 0,
        Some(gas) => {
            bytes.is_multiple_of(2)
                && port(gas, bytes, 1).is_some_and(|base| {
                    (bytes / 2..bytes).all(|offset| io_read(base + u16::from(offset), 1) == 0)
                })
        }
    }
}

fn sci_line(madt: &Madt, source: u16) -> Option<(u32, Polarity)> {
    if source == 0 {
        return None;
    }
    let mut sci_override = None;
    for entry in madt.entries() {
        if let MadtEntry::InterruptOverride {
            bus,
            source: irq,
            gsi,
            flags,
        } = entry.ok()?
            && u16::from(irq) == source
            && (bus != 0 || sci_override.replace((gsi, flags)).is_some())
        {
            return None;
        }
    }
    let (gsi, flags) = sci_override.unwrap_or((u32::from(source), 0));
    // SCI defaults to low/level, unlike ISA devices. Require a level route.
    if flags & !0xf != 0 || !matches!((flags >> 2) & 3, 0 | 3) {
        return None;
    }
    let polarity = match flags & 3 {
        0 | 3 => Polarity::Low,
        1 => Polarity::High,
        _ => return None,
    };
    for entry in madt.entries() {
        match entry.ok()? {
            MadtEntry::NmiSource { gsi: other, .. } if other == gsi => return None,
            MadtEntry::InterruptOverride {
                source: irq,
                gsi: other,
                ..
            } if other == gsi && u16::from(irq) != source => return None,
            _ => {}
        }
    }
    Some((gsi, polarity))
}

fn interrupt(_: u32) {
    let mut state = SCI.lock();
    let Some(sci) = state.as_mut() else { return };
    let mut pressed = false;
    let mut uncleared = false;
    for bank in sci.banks.into_iter().flatten() {
        let active = io_read(bank, 2) & io_read(bank + 2, 2) & PWRBTN;
        if active != 0 {
            // PM1_STS is W1C. Deassert our source before the APIC EOI.
            io_write(bank, 2, PWRBTN);
            if io_read(bank, 2) & PWRBTN == 0 {
                pressed = true;
            } else {
                uncleared = true;
            }
        }
    }
    if pressed {
        PRESSES.fetch_add(1, Ordering::Release);
    }
    sci.unexplained = if pressed && !uncleared {
        0
    } else {
        sci.unexplained + 1
    };
    let stop = sci.unexplained >= MAX_UNEXPLAINED;
    if stop {
        let _ = apic::set_mask(sci.route, true);
        for bank in sci.banks.into_iter().flatten() {
            let en = io_read(bank + 2, 2);
            io_write(bank + 2, 2, en & !PWRBTN);
        }
        STOPPED.store(true, Ordering::Release);
        *state = None;
    }
    drop(state);
    if pressed || stop {
        EVENTS.wake_one();
    }
}

pub fn init() {
    let Some(acpi) = boot::rsdp_address().and_then(|address| Acpi::from_rsdp(address).ok()) else {
        return;
    };
    let Ok(Some(fadt)) = acpi.fadt() else {
        return;
    };
    // The FADT flag denotes a control-method button, not a fixed button.
    if fadt.hardware_reduced()
        || fadt.flags() & FADT_PWR_BUTTON != 0
        || fadt.pm1_evt_len() != 4
        || fadt.pm1_cnt_len() != 2
    {
        return;
    }
    let Some(a) =
        io_block(fadt.x_pm1a_evt_blk(), fadt.pm1a_evt_blk(), 4).and_then(|gas| pm_port(gas, 4))
    else {
        return;
    };
    let b = match io_block(fadt.x_pm1b_evt_blk(), fadt.pm1b_evt_blk(), 4) {
        Some(gas) => match pm_port(gas, 4) {
            Some(b) if a.abs_diff(b) >= 4 => Some(b),
            _ => return,
        },
        None => None,
    };
    let Some(control) = fadt.effective_pm1a_cnt().and_then(|gas| pm_port(gas, 2)) else {
        return;
    };
    let banks = [Some(a), b];
    if banks
        .into_iter()
        .flatten()
        .any(|base| control == base || control == base + 2)
        || io_read(control, 2) & SCI_EN == 0
    {
        return;
    }
    let enable = banks.map(|bank| bank.map_or(0, |bank| io_read(bank + 2, 2)));
    // This SCI handler owns only the fixed power button. Do not alter any
    // other firmware-enabled source or unmask a line we cannot service.
    if enable.into_iter().any(|bits| bits & !PWRBTN != 0)
        || !gpe_disabled(fadt.x_gpe0_blk(), fadt.gpe0_blk(), fadt.gpe0_blk_len())
        || !gpe_disabled(fadt.x_gpe1_blk(), fadt.gpe1_blk(), fadt.gpe1_blk_len())
    {
        crate::kwarn!("acpi: fixed power button skipped: non-button SCI sources present");
        return;
    }
    let Ok(Some(madt)) = acpi.madt() else { return };
    let Some((gsi, polarity)) = sci_line(&madt, fadt.sci_interrupt()) else {
        crate::kwarn!("acpi: fixed power button skipped: unsupported SCI route");
        return;
    };
    let route = match apic::request_gsi_masked(gsi, polarity, Trigger::Level, interrupt) {
        Ok(route) => route,
        Err(error) => {
            crate::kwarn!("acpi: could not reserve SCI GSI {}: {:?}", gsi, error);
            return;
        }
    };
    let mut caps = input::Capabilities::new("Power Button", "acpi/fixed_button", BUS_HOST, 0, 0);
    caps.ev.set(input::EV_KEY as usize);
    caps.key.set(KEY_POWER as usize);
    let Ok(device) = input::register(caps) else {
        let _ = apic::release_route(route);
        crate::kwarn!("acpi: could not register fixed power button");
        return;
    };
    let worker_device = device.clone();
    if let Err(error) = sched::spawn(
        move || {
            loop {
                EVENTS.wait_until(|| {
                    PRESSES.load(Ordering::Acquire) != 0 || STOPPED.load(Ordering::Acquire)
                });
                for _ in 0..PRESSES.swap(0, Ordering::AcqRel) {
                    worker_device.report(input::EV_KEY, KEY_POWER, 1);
                    worker_device.sync();
                    // Fixed hardware reports a press only; complete the key tap.
                    worker_device.report(input::EV_KEY, KEY_POWER, 0);
                    worker_device.sync();
                }
                if STOPPED.load(Ordering::Acquire) {
                    input::unregister(&worker_device);
                    break;
                }
            }
        },
        0,
    ) {
        input::unregister(&device);
        let _ = apic::release_route(route);
        crate::kwarn!(
            "acpi: could not start fixed power button worker: {:?}",
            error
        );
        return;
    }

    *SCI.lock() = Some(Sci {
        route,
        banks,
        unexplained: 0,
    });
    for (bank, en) in banks.into_iter().zip(enable) {
        if let Some(bank) = bank {
            io_write(bank, 2, PWRBTN); // Drop status left over from boot.
            io_write(bank + 2, 2, en | PWRBTN);
        }
    }
    if banks
        .into_iter()
        .flatten()
        .all(|bank| io_read(bank + 2, 2) & PWRBTN == 0)
        || apic::set_mask(route, false).is_err()
    {
        for (bank, en) in banks.into_iter().zip(enable) {
            if let Some(bank) = bank {
                io_write(bank + 2, 2, en);
            }
        }
        *SCI.lock() = None;
        let _ = apic::release_route(route);
        STOPPED.store(true, Ordering::Release);
        EVENTS.wake_one();
        crate::kwarn!("acpi: could not enable fixed power button SCI");
        return;
    }
    crate::kinfo!("acpi: fixed power button registered (SCI GSI {})", gsi);
}

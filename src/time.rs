/*
 *
 *       src/time.rs
 *       Counter frequency discovery and kernel uptime
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::sync::atomic::{AtomicU64, Ordering};

use crate::{arch, boot};

static FREQUENCY: AtomicU64 = AtomicU64::new(0);
static ORIGIN: AtomicU64 = AtomicU64::new(0);
static REALTIME_BASE: AtomicU64 = AtomicU64::new(0);
// Linux clocksource-style scaling: units = (ticks * mult) >> shift, with the
// largest shift whose multiplier still fits in 64 bits. The 64x64->128
// multiply replaces a 128-bit software division on every clock read, which
// the scheduler performs several times per context switch.
static MICROS_MULT: AtomicU64 = AtomicU64::new(0);
static MICROS_SHIFT: AtomicU64 = AtomicU64::new(0);
static NANOS_MULT: AtomicU64 = AtomicU64::new(0);
static NANOS_SHIFT: AtomicU64 = AtomicU64::new(0);

/// `(mult, shift)` with `ticks * unit / frequency == (ticks * mult) >> shift`
/// to a relative error below 2^-63.
fn scale_factor(unit: u64, frequency: u64) -> (u64, u32) {
    let mut shift = 0;
    while shift < 127 {
        let next = shift + 1;
        if (unit as u128).leading_zeros() <= next {
            break;
        }
        if ((unit as u128) << next) / frequency as u128 > u64::MAX as u128 {
            break;
        }
        shift = next;
    }
    (
        (((unit as u128) << shift) / frequency as u128) as u64,
        shift,
    )
}

#[inline]
fn scale(ticks: u64, mult: &AtomicU64, shift: &AtomicU64) -> u64 {
    let product = ticks as u128 * mult.load(Ordering::Relaxed) as u128;
    (product >> shift.load(Ordering::Relaxed)).min(u64::MAX as u128) as u64
}

pub fn init() {
    let frequency = boot::counter_frequency()
        .or_else(|| crate::cpuid::info().and_then(|cpu| cpu.counter_hz))
        .filter(|value| *value != 0)
        .unwrap_or(0);
    if frequency != 0 {
        let (mult, shift) = scale_factor(1_000_000, frequency);
        MICROS_MULT.store(mult, Ordering::Relaxed);
        MICROS_SHIFT.store(u64::from(shift), Ordering::Relaxed);
        let (mult, shift) = scale_factor(1_000_000_000, frequency);
        NANOS_MULT.store(mult, Ordering::Relaxed);
        NANOS_SHIFT.store(u64::from(shift), Ordering::Relaxed);
    }
    ORIGIN.store(arch::counter(), Ordering::Release);
    // Publishes the scale factors above together with the frequency.
    FREQUENCY.store(frequency, Ordering::Release);
    if let Some(seconds) = read_rtc_seconds() {
        REALTIME_BASE.store(seconds * 1_000_000, Ordering::Release);
    }
}

pub fn uptime_micros() -> u64 {
    let frequency = FREQUENCY.load(Ordering::Acquire);
    if frequency == 0 {
        return 0;
    }
    let ticks = arch::counter().wrapping_sub(ORIGIN.load(Ordering::Acquire));
    scale(ticks, &MICROS_MULT, &MICROS_SHIFT)
}

/// Monotonic nanoseconds since boot, at the full counter resolution.
pub fn uptime_nanos() -> u64 {
    if FREQUENCY.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let ticks = arch::counter().wrapping_sub(ORIGIN.load(Ordering::Acquire));
    scale(ticks, &NANOS_MULT, &NANOS_SHIFT)
}

/// Wall-clock microseconds since the Unix epoch.
///
/// The base comes from the battery-backed RTC at boot and advances with the
/// monotonic counter. `set_realtime_micros` adjusts it, as `settimeofday` does.
pub fn realtime_micros() -> u64 {
    REALTIME_BASE
        .load(Ordering::Acquire)
        .saturating_add(uptime_micros())
}

pub fn set_realtime_micros(value: u64) {
    REALTIME_BASE.store(value.saturating_sub(uptime_micros()), Ordering::Release);
    crate::syscall::posix_timers::wake();
}

// Linux include/uapi/linux/timex.h (`struct __kernel_timex`, 64-bit ABI).
pub const ADJ_OFFSET: u32 = 0x0001;
pub const ADJ_FREQUENCY: u32 = 0x0002;
pub const ADJ_MAXERROR: u32 = 0x0004;
pub const ADJ_ESTERROR: u32 = 0x0008;
pub const ADJ_STATUS: u32 = 0x0010;
pub const ADJ_TIMECONST: u32 = 0x0020;
pub const ADJ_TAI: u32 = 0x0080;
pub const ADJ_SETOFFSET: u32 = 0x0100;
pub const ADJ_MICRO: u32 = 0x1000;
pub const ADJ_NANO: u32 = 0x2000;
pub const ADJ_TICK: u32 = 0x4000;
pub const ADJ_OFFSET_SINGLESHOT: u32 = 0x8001;
pub const ADJ_OFFSET_SS_READ: u32 = 0xa001;

pub const STA_INS: i32 = 0x0010;
pub const STA_DEL: i32 = 0x0020;
pub const STA_UNSYNC: i32 = 0x0040;
pub const STA_NANO: i32 = 0x2000;
pub const STA_RONLY: i32 = 0xff00;

pub const TIME_OK: i32 = 0;
pub const TIME_INS: i32 = 1;
pub const TIME_DEL: i32 = 2;
pub const TIME_ERROR: i32 = 5;

const MAX_FREQ_SCALED: i64 = 500 * 65536; // 500 ppm
const DEFAULT_TICK_US: i64 = 10_000; // USER_HZ = 100
const MIN_TICK_US: i64 = 9_000;
const MAX_TICK_US: i64 = 11_000;
const NTP_MAX_ERROR_US: i64 = 16_000_000;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct KernelTimex {
    pub modes: u32,
    pub _pad0: u32,
    pub offset: i64,
    pub freq: i64,
    pub maxerror: i64,
    pub esterror: i64,
    pub status: i32,
    pub _pad1: i32,
    pub constant: i64,
    pub precision: i64,
    pub tolerance: i64,
    pub time_sec: i64,
    pub time_usec: i64,
    pub tick: i64,
    pub ppsfreq: i64,
    pub jitter: i64,
    pub shift: i32,
    pub _pad2: i32,
    pub stabil: i64,
    pub jitcnt: i64,
    pub calcnt: i64,
    pub errcnt: i64,
    pub stbcnt: i64,
    pub tai: i32,
    pub _pad3: [i32; 11],
}

const _: () = assert!(core::mem::size_of::<KernelTimex>() == 208);

// SAFETY: `KernelTimex` is `#[repr(C)]` with only primitive integer fields
// and explicit padding words covering every byte of its 208-byte layout.
unsafe impl crate::user::uaccess::UserPod for KernelTimex {}

struct NtpState {
    offset: i64,
    freq: i64,
    maxerror: i64,
    esterror: i64,
    status: i32,
    constant: i64,
    tick: i64,
    tai: i32,
}

static NTP: crate::sync::SpinLock<NtpState> = crate::sync::SpinLock::new(NtpState {
    offset: 0,
    freq: 0,
    maxerror: NTP_MAX_ERROR_US,
    esterror: NTP_MAX_ERROR_US,
    status: STA_UNSYNC,
    constant: 2,
    tick: DEFAULT_TICK_US,
    tai: 0,
});

/// Linux `do_adjtimex` / `__do_adjtimex` (kernel/time/ntp.c).
pub fn adjtimex(tx: &mut KernelTimex, can_write: bool) -> Result<i32, crate::vfs::VfsError> {
    use crate::vfs::VfsError;
    let modes = tx.modes;
    let read_only = modes == 0 || modes == ADJ_OFFSET_SS_READ;
    if !read_only && !can_write {
        return Err(VfsError::NotPermitted);
    }
    if modes & ADJ_SETOFFSET != 0 {
        let nano = modes & ADJ_NANO != 0;
        let max_frac = if nano { 1_000_000_000 } else { 1_000_000 };
        if tx.time_usec < 0 || tx.time_usec >= max_frac {
            return Err(VfsError::InvalidArgument);
        }
    }
    if modes & ADJ_TICK != 0 && !(MIN_TICK_US..=MAX_TICK_US).contains(&tx.tick) {
        return Err(VfsError::InvalidArgument);
    }
    if modes & ADJ_TAI != 0 && tx.tai < 0 {
        return Err(VfsError::InvalidArgument);
    }
    if modes & ADJ_SETOFFSET != 0 {
        let nano = modes & ADJ_NANO != 0;
        let frac_us = if nano {
            tx.time_usec / 1000
        } else {
            tx.time_usec
        };
        let delta_us = tx
            .time_sec
            .checked_mul(1_000_000)
            .and_then(|s| s.checked_add(frac_us))
            .ok_or(VfsError::InvalidArgument)?;
        let now = realtime_micros() as i128;
        let next = (now + i128::from(delta_us)).clamp(0, u64::MAX as i128) as u64;
        set_realtime_micros(next);
    }
    let mut ntp = NTP.lock();
    let old_offset = ntp.offset;
    if !read_only {
        if modes & ADJ_MICRO != 0 {
            ntp.status &= !STA_NANO;
        }
        if modes & ADJ_NANO != 0 {
            ntp.status |= STA_NANO;
        }
        if modes & ADJ_STATUS != 0 {
            ntp.status = (ntp.status & STA_RONLY) | (tx.status & !STA_RONLY);
        }
        if modes & ADJ_FREQUENCY != 0 {
            ntp.freq = tx.freq.clamp(-MAX_FREQ_SCALED, MAX_FREQ_SCALED);
        }
        if modes & ADJ_MAXERROR != 0 {
            ntp.maxerror = tx.maxerror.clamp(0, NTP_MAX_ERROR_US);
        }
        if modes & ADJ_ESTERROR != 0 {
            ntp.esterror = tx.esterror.clamp(0, NTP_MAX_ERROR_US);
        }
        if modes & ADJ_TIMECONST != 0 {
            ntp.constant = tx.constant.clamp(0, 10);
        }
        if modes & ADJ_TAI != 0 {
            ntp.tai = tx.tai;
        }
        if modes & ADJ_TICK != 0 {
            ntp.tick = tx.tick;
        }
        if modes == ADJ_OFFSET_SINGLESHOT {
            ntp.offset = tx.offset;
        } else if modes & ADJ_OFFSET != 0 && modes & ADJ_OFFSET_SINGLESHOT != ADJ_OFFSET_SINGLESHOT
        {
            let max_off = if ntp.status & STA_NANO != 0 {
                500_000_000
            } else {
                500_000
            };
            ntp.offset = tx.offset.clamp(-max_off, max_off);
        }
    }
    let now_us = realtime_micros();
    tx.offset = if modes == ADJ_OFFSET_SINGLESHOT || modes == ADJ_OFFSET_SS_READ {
        old_offset
    } else {
        ntp.offset
    };
    tx.freq = ntp.freq;
    tx.maxerror = ntp.maxerror;
    tx.esterror = ntp.esterror;
    tx.status = ntp.status;
    tx.constant = ntp.constant;
    tx.precision = 1;
    tx.tolerance = MAX_FREQ_SCALED;
    tx.time_sec = (now_us / 1_000_000) as i64;
    tx.time_usec = if ntp.status & STA_NANO != 0 {
        ((now_us % 1_000_000) * 1000) as i64
    } else {
        (now_us % 1_000_000) as i64
    };
    tx.tick = ntp.tick;
    tx.tai = ntp.tai;
    let state = if ntp.status & STA_UNSYNC != 0 {
        TIME_ERROR
    } else if ntp.status & STA_INS != 0 {
        TIME_INS
    } else if ntp.status & STA_DEL != 0 {
        TIME_DEL
    } else {
        TIME_OK
    };
    Ok(state)
}

#[cfg(target_arch = "x86_64")]
fn read_rtc_seconds() -> Option<u64> {
    use x86_64::instructions::port::Port;
    let read = |register: u8| -> u8 {
        let mut index = Port::<u8>::new(0x70);
        let mut data = Port::<u8>::new(0x71);
        // SAFETY: CMOS index/data ports have no memory-safety side effects and
        // this kernel is their sole user.
        unsafe {
            index.write(register);
            data.read()
        }
    };
    let snapshot = || {
        for _ in 0..1_000_000 {
            if read(0x0A) & 0x80 == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        [
            read(0x00),
            read(0x02),
            read(0x04),
            read(0x07),
            read(0x08),
            read(0x09),
            read(0x32),
        ]
    };
    let mut values = snapshot();
    for _ in 0..8 {
        let again = snapshot();
        if again == values {
            break;
        }
        values = again;
    }
    let status = read(0x0B);
    let decode = |value: u8| {
        if status & 0x04 != 0 {
            u64::from(value)
        } else {
            u64::from(value & 0x0F) + u64::from(value >> 4) * 10
        }
    };
    let second = decode(values[0]);
    let minute = decode(values[1]);
    let pm = values[2] & 0x80 != 0;
    let mut hour = decode(values[2] & 0x7F);
    if status & 0x02 == 0 {
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    let day = decode(values[3]);
    let month = decode(values[4]);
    let mut year = decode(values[5]);
    let century = decode(values[6]);
    year += if (19..=21).contains(&century) {
        century * 100
    } else {
        2000
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    // Days-from-civil algorithm for the proleptic Gregorian calendar.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let shifted = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * shifted + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

#[cfg(not(target_arch = "x86_64"))]
fn read_rtc_seconds() -> Option<u64> {
    None
}

pub fn counter_frequency() -> Option<u64> {
    let value = FREQUENCY.load(Ordering::Acquire);
    (value != 0).then_some(value)
}

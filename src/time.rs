/*
 *
 *       src/time.rs
 *       Counter frequency discovery and kernel uptime
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use crate::{arch, boot};

static FREQUENCY: AtomicU64 = AtomicU64::new(0);
static ORIGIN: AtomicU64 = AtomicU64::new(0);
static REALTIME_BASE: AtomicU64 = AtomicU64::new(0);
static NTP_ACTIVE: AtomicBool = AtomicBool::new(false);
static TAI_OFFSET: AtomicI32 = AtomicI32::new(0);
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
        REALTIME_BASE.store(seconds.saturating_mul(1_000_000_000), Ordering::Release);
        let mut ntp = NTP.lock();
        ntp.anchor_mono_ns = 0;
        ntp.anchor_real_ns = i128::from(seconds) * 1_000_000_000;
    }
    sync_vdso();
}

pub fn sync_vdso() {
    let active = FREQUENCY.load(Ordering::Acquire) != 0;
    let has_rdtscp = crate::cpuid::has(crate::cpuid::Feature::Rdtscp);
    let ntp_active = NTP_ACTIVE.load(Ordering::Acquire);
    let tai = TAI_OFFSET.load(Ordering::Acquire);
    let origin = ORIGIN.load(Ordering::Acquire);
    let mult = NANOS_MULT.load(Ordering::Relaxed);
    let shift = NANOS_SHIFT.load(Ordering::Relaxed);
    let real_base = REALTIME_BASE.load(Ordering::Acquire);
    let mono = uptime_nanos();
    let real = realtime_nanos();
    crate::user::vdso::update_clocksource(
        active, has_rdtscp, ntp_active, tai, origin, mult, shift, real_base, mono, real,
    );
}

pub fn tick_update_vdso() {
    if FREQUENCY.load(Ordering::Relaxed) == 0 {
        return;
    }
    crate::user::vdso::update_coarse(uptime_nanos(), realtime_nanos());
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

/// Wall-clock nanoseconds since the Unix epoch, including continuous NTP
/// frequency drift, tick deviation, and active phase slewing.
pub fn realtime_nanos() -> u64 {
    if !NTP_ACTIVE.load(Ordering::Acquire) {
        let base = REALTIME_BASE.load(Ordering::Acquire);
        let mono = uptime_nanos();
        if !NTP_ACTIVE.load(Ordering::Acquire) && base == REALTIME_BASE.load(Ordering::Acquire) {
            return base.saturating_add(mono);
        }
    }
    let (real_ns, _) = NTP.lock().evaluate(uptime_nanos());
    real_ns.clamp(0, i128::from(u64::MAX)) as u64
}

/// Sample both clocks at the same counter value so rounding to seconds
/// cannot move btime backwards just after a whole-second RTC initialization.
pub fn boot_time_secs() -> u64 {
    if !NTP_ACTIVE.load(Ordering::Acquire) {
        return REALTIME_BASE.load(Ordering::Acquire) / 1_000_000_000;
    }
    let ntp = NTP.lock();
    let mono = uptime_nanos();
    let (real, _) = ntp.evaluate(mono);
    ((real - i128::from(mono)).max(0) / 1_000_000_000) as u64
}

/// Wall-clock microseconds since the Unix epoch.
///
/// The base comes from the battery-backed RTC at boot and advances with the
/// monotonic counter (adjusted continuously when NTP slewing/frequency is active).
pub fn realtime_micros() -> u64 {
    realtime_nanos() / 1000
}

pub fn tai_offset_secs() -> i32 {
    TAI_OFFSET.load(Ordering::Acquire)
}

pub fn tai_nanos() -> u64 {
    let ntp = NTP.lock();
    let (real, _) = ntp.evaluate(uptime_nanos());
    let tai = i128::from(ntp.tai) * 1_000_000_000;
    (real + tai).clamp(0, i128::from(u64::MAX)) as u64
}

pub fn set_realtime_nanos(value: u64) -> Result<(), crate::vfs::VfsError> {
    {
        let mut ntp = NTP.lock();
        let mono = uptime_nanos();
        if value < mono || value > i64::MAX as u64 {
            return Err(crate::vfs::VfsError::InvalidArgument);
        }
        ntp.anchor_mono_ns = mono;
        ntp.anchor_real_ns = i128::from(value);
        ntp.clear_phase();
        ntp.publish();
    }
    sync_vdso();
    crate::syscall::posix_timers::wake();
    Ok(())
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

pub const STA_PLL: i32 = 0x0001;
pub const STA_FLL: i32 = 0x0008;
pub const STA_INS: i32 = 0x0010;
pub const STA_DEL: i32 = 0x0020;
pub const STA_UNSYNC: i32 = 0x0040;
pub const STA_FREQHOLD: i32 = 0x0080;
pub const STA_NANO: i32 = 0x2000;
pub const STA_RONLY: i32 = 0xff00;

pub const TIME_OK: i32 = 0;
pub const TIME_INS: i32 = 1;
pub const TIME_DEL: i32 = 2;
pub const TIME_ERROR: i32 = 5;

const MAX_FREQ_SCALED: i64 = 500 * 65536; // 500 ppm
const MAX_SLEW_PPB: i128 = 500_000; // 500 ppm = 500 us/s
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
    phase_ns: i128,
    last_update_sec: u64,
    freq: i64,
    maxerror: i64,
    esterror: i64,
    status: i32,
    constant: i64,
    tick: i64,
    tai: i32,
    anchor_mono_ns: u64,
    anchor_real_ns: i128,
    slew_rem_ns: i128,
}

impl NtpState {
    const fn default_state() -> Self {
        Self {
            phase_ns: 0,
            last_update_sec: 0,
            freq: 0,
            maxerror: NTP_MAX_ERROR_US,
            esterror: NTP_MAX_ERROR_US,
            status: STA_UNSYNC,
            constant: 2,
            tick: DEFAULT_TICK_US,
            tai: 0,
            anchor_mono_ns: 0,
            anchor_real_ns: 0,
            slew_rem_ns: 0,
        }
    }

    fn needs_eval(&self) -> bool {
        self.freq != 0
            || self.tick != DEFAULT_TICK_US
            || self.slew_rem_ns != 0
            || self.phase_ns != 0
    }

    fn clear_phase(&mut self) {
        self.slew_rem_ns = 0;
        self.phase_ns = 0;
        self.status |= STA_UNSYNC;
        self.maxerror = NTP_MAX_ERROR_US;
        self.esterror = NTP_MAX_ERROR_US;
    }

    fn publish(&self) {
        // The base must be visible before a reader may bypass the lock.
        if !self.needs_eval() {
            REALTIME_BASE.store(
                (self.anchor_real_ns - i128::from(self.anchor_mono_ns)).max(0) as u64,
                Ordering::Release,
            );
        }
        TAI_OFFSET.store(self.tai, Ordering::Release);
        NTP_ACTIVE.store(self.needs_eval(), Ordering::Release);
    }

    // Integrate the per-second PLL phase fraction in fixed point. Exponentiate
    // by squaring so reading after a long idle interval is bounded.
    fn remaining_phase(&self, mono: u64) -> i128 {
        if self.phase_ns == 0 {
            return 0;
        }
        const ONE: i128 = 1 << 40;
        let dt = mono.saturating_sub(self.anchor_mono_ns);
        let shift = 2 + self.constant;
        let mut factor = ONE - (ONE >> shift);
        let mut seconds = dt / 1_000_000_000;
        let mut fraction = ONE - ((ONE >> shift) * i128::from(dt % 1_000_000_000) / 1_000_000_000);
        while seconds != 0 {
            if seconds & 1 != 0 {
                fraction = fraction * factor / ONE;
            }
            factor = factor * factor / ONE;
            seconds >>= 1;
        }
        self.phase_ns * fraction / ONE
    }

    /// Evaluate live `(realtime_ns, remaining_slew_ns)` at `mono_ns` using
    /// continuous frequency ppm, tick deviation, and 500 ppm phase slewing.
    fn evaluate(&self, mono_ns: u64) -> (i128, i128) {
        let dt_ns = mono_ns.saturating_sub(self.anchor_mono_ns) as i128;
        let ppm_scaled =
            i128::from(self.freq) + i128::from(self.tick - DEFAULT_TICK_US) * 100 * 65_536;
        let freq_delta_ns = dt_ns * ppm_scaled / (1_000_000 * 65_536);
        let (applied_slew_ns, rem_ns) = if self.slew_rem_ns == 0 {
            (0, 0)
        } else {
            let max_step = (dt_ns * MAX_SLEW_PPB) / 1_000_000_000;
            if self.slew_rem_ns > 0 {
                let step = self.slew_rem_ns.min(max_step);
                (step, self.slew_rem_ns - step)
            } else {
                let step = (-self.slew_rem_ns).min(max_step);
                (-step, self.slew_rem_ns + step)
            }
        };
        (
            self.anchor_real_ns + dt_ns + freq_delta_ns + applied_slew_ns + self.phase_ns
                - self.remaining_phase(mono_ns),
            rem_ns,
        )
    }

    fn rebase(&mut self, mono_ns: u64) -> (i128, i128) {
        let (real_ns, rem_ns) = self.evaluate(mono_ns);
        self.phase_ns = self.remaining_phase(mono_ns);
        self.anchor_mono_ns = mono_ns;
        self.anchor_real_ns = real_ns;
        self.slew_rem_ns = rem_ns;
        (real_ns, rem_ns)
    }

    fn apply_adjtimex(
        &mut self,
        tx: &mut KernelTimex,
        can_write: bool,
        mono_ns: u64,
    ) -> Result<(i32, bool), crate::vfs::VfsError> {
        use crate::vfs::VfsError;
        let modes = tx.modes;
        if modes & 0x8000 != 0 && !matches!(modes, ADJ_OFFSET_SS_READ | ADJ_OFFSET_SINGLESHOT) {
            return Err(VfsError::InvalidArgument);
        }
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
        if modes & ADJ_FREQUENCY != 0 && tx.freq.checked_mul(65_536_000).is_none() {
            return Err(VfsError::InvalidArgument);
        }

        let (mut real_ns, live_rem_ns) = self.evaluate(mono_ns);
        let old_offset_us = (live_rem_ns / 1000) as i64;
        let mut stepped = false;

        if !read_only {
            if modes & ADJ_SETOFFSET != 0 {
                let nano = modes & ADJ_NANO != 0;
                let frac_ns = if nano {
                    i128::from(tx.time_usec)
                } else {
                    i128::from(tx.time_usec) * 1000
                };
                real_ns += i128::from(tx.time_sec) * 1_000_000_000 + frac_ns;
                if real_ns < i128::from(mono_ns) || real_ns > i128::from(i64::MAX) {
                    return Err(VfsError::InvalidArgument);
                }
                stepped = true;
            }
            self.rebase(mono_ns);
            if stepped {
                self.anchor_real_ns = real_ns;
                self.clear_phase();
            }
            if modes & ADJ_NANO != 0 {
                self.status |= STA_NANO;
            }
            if modes & ADJ_MICRO != 0 {
                self.status &= !STA_NANO;
            }
            if modes & ADJ_STATUS != 0 {
                if self.status & STA_PLL == 0 && tx.status & STA_PLL != 0 {
                    self.last_update_sec = mono_ns / 1_000_000_000;
                }
                self.status = (self.status & STA_RONLY) | (tx.status & !STA_RONLY);
            }
            if modes & ADJ_FREQUENCY != 0 {
                self.freq = tx.freq.clamp(-MAX_FREQ_SCALED, MAX_FREQ_SCALED);
            }
            if modes & ADJ_MAXERROR != 0 {
                self.maxerror = tx.maxerror.clamp(0, NTP_MAX_ERROR_US);
            }
            if modes & ADJ_ESTERROR != 0 {
                self.esterror = tx.esterror.clamp(0, NTP_MAX_ERROR_US);
            }
            if modes & ADJ_TIMECONST != 0 {
                self.constant = (tx.constant.clamp(0, 10)
                    + if self.status & STA_NANO == 0 { 4 } else { 0 })
                .min(10);
            }
            if modes & ADJ_TAI != 0 && (0..=100_000).contains(&tx.constant) {
                self.tai = tx.constant as i32;
            }
            if modes & ADJ_TICK != 0 {
                self.tick = tx.tick;
            }
            if modes == ADJ_OFFSET_SINGLESHOT {
                self.slew_rem_ns = i128::from(tx.offset) * 1000;
            } else if modes & ADJ_OFFSET != 0 && self.status & STA_PLL != 0 {
                let max_off = if self.status & STA_NANO != 0 {
                    500_000_000
                } else {
                    500_000
                };
                let clamped = tx.offset.clamp(-max_off, max_off);
                let off_ns = if self.status & STA_NANO != 0 {
                    i128::from(clamped)
                } else {
                    i128::from(clamped) * 1000
                };
                self.phase_ns = off_ns;
                let seconds = mono_ns / 1_000_000_000;
                let elapsed = seconds.saturating_sub(self.last_update_sec);
                self.last_update_sec = seconds;
                self.status &= !0x4000; // STA_MODE
                if self.status & STA_FREQHOLD == 0 {
                    let mut df = 0;
                    if elapsed >= 256 && (self.status & STA_FLL != 0 || elapsed > 2048) {
                        self.status |= 0x4000;
                        df = off_ns * 65_536 / (4000 * i128::from(elapsed));
                    }
                    let interval = elapsed.min(1 << (3 + self.constant));
                    df += off_ns * i128::from(interval) * 65_536
                        / (1000i128 << (2 * (4 + self.constant)));
                    let next_freq = i128::from(self.freq) + df;
                    self.freq = next_freq
                        .clamp(i128::from(-MAX_FREQ_SCALED), i128::from(MAX_FREQ_SCALED))
                        as i64;
                }
            }
        }

        let live_now_ns = real_ns.clamp(0, i128::from(u64::MAX)) as u64;
        let phase = self.remaining_phase(mono_ns);
        tx.offset = if modes == ADJ_OFFSET_SINGLESHOT || modes == ADJ_OFFSET_SS_READ {
            old_offset_us
        } else if self.status & STA_NANO != 0 {
            phase as i64
        } else {
            (phase / 1000) as i64
        };
        tx.freq = self.freq;
        tx.maxerror = self.maxerror;
        tx.esterror = self.esterror;
        tx.status = self.status;
        tx.constant = self.constant;
        tx.precision = 1;
        tx.tolerance = MAX_FREQ_SCALED;
        tx.time_sec = (live_now_ns / 1_000_000_000) as i64;
        tx.time_usec = if self.status & STA_NANO != 0 {
            (live_now_ns % 1_000_000_000) as i64
        } else {
            ((live_now_ns % 1_000_000_000) / 1000) as i64
        };
        tx.tick = self.tick;
        tx.tai = self.tai;
        let state = if self.status & STA_UNSYNC != 0 {
            TIME_ERROR
        } else if self.status & STA_INS != 0 {
            TIME_INS
        } else if self.status & STA_DEL != 0 {
            TIME_DEL
        } else {
            TIME_OK
        };
        Ok((state, stepped))
    }
}

static NTP: crate::sync::SpinLock<NtpState> = crate::sync::SpinLock::new(NtpState::default_state());

/// Linux `do_adjtimex` / `__do_adjtimex` (kernel/time/ntp.c).
pub fn adjtimex(tx: &mut KernelTimex, can_write: bool) -> Result<i32, crate::vfs::VfsError> {
    let (state, stepped) = {
        let mut ntp = NTP.lock();
        let mono = uptime_nanos();
        let changed = tx.modes != 0 && tx.modes != ADJ_OFFSET_SS_READ;
        let result = ntp.apply_adjtimex(tx, can_write, mono)?;
        if changed {
            ntp.publish();
        }
        (result.0, changed)
    };
    if stepped {
        sync_vdso();
        crate::syscall::posix_timers::wake();
    }
    Ok(state)
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    let mut s = NtpState::default_state();
    s.anchor_mono_ns = 1_000_000_000;
    s.anchor_real_ns = 10_000_000_000;
    let mut tx = KernelTimex {
        modes: ADJ_FREQUENCY,
        freq: MAX_FREQ_SCALED, // +500 ppm
        ..Default::default()
    };
    assert_eq!(
        s.apply_adjtimex(&mut tx, true, 1_000_000_000).unwrap().0,
        TIME_ERROR
    );
    let (t1, _) = s.evaluate(2_000_000_000);
    assert!(
        (t1 - 11_000_500_000).abs() <= 1,
        "expected +500us drift, got {t1}"
    );

    // Tick +1 us (+100 ppm).
    let mut tx_tick = KernelTimex {
        modes: ADJ_FREQUENCY | ADJ_TICK,
        freq: 0,
        tick: DEFAULT_TICK_US + 1,
        ..Default::default()
    };
    s.apply_adjtimex(&mut tx_tick, true, 2_000_000_000).unwrap();
    let (t2, _) = s.evaluate(3_000_000_000);
    assert_eq!(t2 - t1, 1_000_100_000);

    // Singleshot slew of +1000 us advances +500 us after 1 s and leaves 500 us.
    let mut tx_ss = KernelTimex {
        modes: ADJ_OFFSET_SINGLESHOT,
        offset: 1000,
        ..Default::default()
    };
    s.apply_adjtimex(&mut tx_ss, true, 3_000_000_000).unwrap();
    let mut tx_rd = KernelTimex {
        modes: ADJ_OFFSET_SS_READ,
        ..Default::default()
    };
    s.apply_adjtimex(&mut tx_rd, false, 4_000_000_000).unwrap();
    assert_eq!(tx_rd.offset, 500);

    // STA_FREQHOLD prevents PLL from changing freq; STA_INS reports TIME_INS.
    let mut tx_hold = KernelTimex {
        modes: ADJ_STATUS | ADJ_OFFSET | ADJ_TAI,
        status: STA_PLL | STA_FREQHOLD | STA_INS,
        offset: 100_000,
        constant: 37,
        ..Default::default()
    };
    let (state, _) = s.apply_adjtimex(&mut tx_hold, true, 4_000_000_000).unwrap();
    assert_eq!(state, TIME_INS);
    assert_eq!(tx_hold.freq, 0);
    assert_eq!(tx_hold.tai, 37);
    assert_eq!(tx_hold.offset, 100_000);
    let mut step = KernelTimex {
        modes: ADJ_NANO | ADJ_SETOFFSET,
        time_sec: -1,
        time_usec: 750_000_001,
        ..Default::default()
    };
    let before = s.evaluate(4_000_000_000).0;
    s.apply_adjtimex(&mut step, true, 4_000_000_000).unwrap();
    assert_eq!(s.evaluate(4_000_000_000).0, before - 249_999_999);
    crate::kinfo!("time: self-test passed (NTP freq/tick/slew/freqhold/TAI)");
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

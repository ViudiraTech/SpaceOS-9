/*
 *
 *       src/arch/x86_64/scheduler.rs
 *       CPU-local scheduler identity and calibrated LAPIC scheduling ticks
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use crate::{irq, time};
use core::{
    arch::asm,
    sync::atomic::{AtomicU32, Ordering},
};
pub(crate) const TIMER: u32 = 0xf0;
const IPI: u32 = 0xf1;
#[repr(C, align(64))]
pub struct CpuLocal {
    pub index: usize,         // +0
    pub kernel_rsp: u64,      // +8
    pub user_rsp: u64,        // +16
    pub current_task: u64,    // +24: raw *const SpinLock<Task>
    pub pf_disable: u32,      // +32: Linux pagefault_disable() nesting
    pub in_kernel: u8,        // +36: 0 = user, 1 = kernel/syscall/irq
    pub smap_enabled: u8,     // +37: cached CR4.SMAP status
    pub fsgsbase_enabled: u8, // +38: cached CR4.FSGSBASE status
    pub _pad: u8,             // +39
    pub fpu_owner: u64,       // +40: tid owning live FPU state on this CPU
    pub _reserved: [u64; 2],  // +48..64
}
struct SyncUnsafeCell<T>(core::cell::UnsafeCell<T>);
unsafe impl<T> Sync for SyncUnsafeCell<T> {}

static LOCALS: SyncUnsafeCell<[CpuLocal; 256]> =
    SyncUnsafeCell(core::cell::UnsafeCell::new(make_locals()));
const fn make_locals() -> [CpuLocal; 256] {
    let mut locals = [const {
        CpuLocal {
            index: 0,
            kernel_rsp: 0,
            user_rsp: 0,
            current_task: 0,
            pf_disable: 0,
            in_kernel: 1,
            smap_enabled: 0,
            fsgsbase_enabled: 0,
            _pad: 0,
            fpu_owner: 0,
            _reserved: [0; 2],
        }
    }; 256];
    let mut i = 0;
    while i < 256 {
        locals[i].index = i;
        i += 1;
    }
    locals
}
static TICKS: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
static SMAP_ACTIVE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static FSGSBASE_ACTIVE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn install_cpu_index(index: usize) {
    let address = unsafe { (&raw mut (*LOCALS.0.get())[index]) as u64 };
    // SAFETY: permanent CPU-local object; configure IA32_GS_BASE and IA32_KERNEL_GS_BASE.
    unsafe {
        asm!("wrmsr", in("ecx") 0xc0000101u32, in("eax") address as u32, in("edx") (address >> 32) as u32, options(nostack));
        asm!("wrmsr", in("ecx") 0xc0000102u32, in("eax") address as u32, in("edx") (address >> 32) as u32, options(nostack));
        if crate::cpuid::has(crate::cpuid::Feature::Rdtscp) {
            // IA32_TSC_AUX holds the logical CPU index for lock-free vDSO getcpu.
            asm!("wrmsr", in("ecx") 0xc0000103u32, in("eax") index as u32, in("edx") 0u32, options(nostack));
        }
        (*LOCALS.0.get())[index].smap_enabled = u8::from(SMAP_ACTIVE.load(Ordering::Acquire));
        (*LOCALS.0.get())[index].fsgsbase_enabled =
            u8::from(FSGSBASE_ACTIVE.load(Ordering::Acquire));
    }
    super::syscall::init_syscall_msrs();
}

#[inline]
pub fn set_smap_enabled(enabled: bool) {
    SMAP_ACTIVE.store(enabled, Ordering::Release);
    if let Some(cpu) = current_cpu_index_opt() {
        unsafe { (*LOCALS.0.get())[cpu].smap_enabled = u8::from(enabled) };
    }
}

#[inline]
pub fn smap_enabled() -> bool {
    SMAP_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
pub fn set_fsgsbase_enabled(enabled: bool) {
    FSGSBASE_ACTIVE.store(enabled, Ordering::Release);
    if let Some(cpu) = current_cpu_index_opt() {
        unsafe { (*LOCALS.0.get())[cpu].fsgsbase_enabled = u8::from(enabled) };
    }
}

#[inline]
pub fn fsgsbase_enabled() -> bool {
    FSGSBASE_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
pub fn clac_if_smap() {
    if smap_enabled() {
        // SAFETY: only executed when CR4.SMAP is active on this CPU.
        unsafe { asm!("clac", options(nomem, nostack, preserves_flags)) };
    }
}

#[inline]
fn current_cpu_index_opt() -> Option<usize> {
    let gs_base: u64;
    let (low, high): (u32, u32);
    unsafe {
        asm!("rdmsr", in("ecx") 0xc0000101u32, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
    }
    gs_base = (u64::from(high) << 32) | u64::from(low);
    if gs_base == 0 {
        None
    } else {
        let index: usize;
        unsafe {
            asm!(
                "mov {}, gs:[{off}]",
                out(reg) index,
                off = const core::mem::offset_of!(CpuLocal, index),
                options(nomem, nostack, preserves_flags)
            )
        };
        (index < 256).then_some(index)
    }
}

#[inline]
pub fn set_current_task(cpu: usize, raw: u64) {
    // SAFETY: per-CPU slot written only by owning CPU under its runqueue lock.
    unsafe {
        (*LOCALS.0.get())[cpu].current_task = raw;
    }
}

#[inline]
pub fn current_task_raw() -> u64 {
    let raw: u64;
    // SAFETY: GS points to this CPU's permanent CpuLocal.
    unsafe {
        asm!(
            "mov {}, gs:[{off}]",
            out(reg) raw,
            off = const core::mem::offset_of!(CpuLocal, current_task),
            options(nomem, nostack, preserves_flags)
        );
    }
    raw
}

#[inline]
pub fn pagefault_disable() {
    unsafe {
        asm!(
            "add dword ptr gs:[{off}], 1",
            off = const core::mem::offset_of!(CpuLocal, pf_disable),
            options(nostack, preserves_flags)
        );
    }
}

#[inline]
pub fn pagefault_enable() {
    unsafe {
        asm!(
            "sub dword ptr gs:[{off}], 1",
            off = const core::mem::offset_of!(CpuLocal, pf_disable),
            options(nostack, preserves_flags)
        );
    }
}

#[inline]
pub fn pagefault_disabled() -> bool {
    let count: u32;
    unsafe {
        asm!(
            "mov {:e}, gs:[{off}]",
            out(reg) count,
            off = const core::mem::offset_of!(CpuLocal, pf_disable),
            options(nomem, nostack, preserves_flags)
        );
    }
    count != 0
}

#[inline]
pub fn set_in_kernel(val: u8) -> u8 {
    let prev: u8;
    unsafe {
        asm!(
            "mov {prev}, byte ptr gs:[{off}]",
            "mov byte ptr gs:[{off}], {val}",
            prev = out(reg_byte) prev,
            val = in(reg_byte) val,
            off = const core::mem::offset_of!(CpuLocal, in_kernel),
            options(nostack, preserves_flags)
        );
    }
    prev
}

#[inline]
pub fn in_kernel(cpu: usize) -> bool {
    // SAFETY: advisory read for timer accounting.
    unsafe { (*LOCALS.0.get())[cpu].in_kernel != 0 }
}

#[inline]
pub fn set_fpu_owner(cpu: usize, tid: u64) {
    unsafe { (*LOCALS.0.get())[cpu].fpu_owner = tid };
}

#[inline]
pub fn fpu_owner(cpu: usize) -> u64 {
    unsafe { (*LOCALS.0.get())[cpu].fpu_owner }
}

pub fn set_kernel_stack(cpu: usize, stack_top: u64) {
    unsafe {
        (*LOCALS.0.get())[cpu].kernel_rsp = stack_top;
    }
    super::interrupts::set_kernel_stack(cpu, stack_top);
}
#[inline]
pub fn current_cpu_index() -> Option<usize> {
    let index: usize;
    // SAFETY: BSP installs GS before scheduler initialization; APs before online.
    unsafe {
        asm!(
            "mov {}, gs:[{off}]",
            out(reg) index,
            off = const core::mem::offset_of!(CpuLocal, index),
            options(nomem, nostack, preserves_flags)
        );
    }
    Some(index)
}
pub(crate) const fn timer_vector() -> u8 {
    TIMER as u8
}
pub fn register_scheduler_irqs() -> Result<(), irq::IrqError> {
    irq::register(TIMER, crate::sched::timer_interrupt)?;
    irq::register(IPI, crate::sched::reschedule_interrupt)?;
    irq::register(
        super::tlb::TLB_IPI_VECTOR as u32,
        super::tlb::handle_tlb_ipi,
    )
}
pub fn init_scheduler_cpu(cpu: usize) -> Result<(), irq::IrqError> {
    super::apic::init_cpu()?;
    if !crate::cpuid::has(crate::cpuid::Feature::TscDeadline) {
        time::counter_frequency().ok_or(irq::IrqError::Unsupported)?;
        super::apic::timer::arm_apic_ticks(u32::MAX)?;
        let start = time::uptime_micros();
        let before = super::apic::timer::current_ticks();
        while time::uptime_micros().saturating_sub(start) < 5000 {
            core::hint::spin_loop();
        }
        let elapsed = time::uptime_micros().saturating_sub(start).max(1);
        let ticks = u64::from(before - super::apic::timer::current_ticks()) * 1000 / elapsed;
        super::apic::timer::cancel();
        if ticks == 0 {
            return Err(irq::IrqError::Unsupported);
        }
        TICKS[cpu].store(ticks.min(u64::from(u32::MAX)) as u32, Ordering::Release);
    }
    Ok(())
}
pub fn cancel_scheduler_timer() {
    super::apic::timer::cancel();
}

pub fn arm_scheduler_tick() -> Result<(), irq::IrqError> {
    if crate::cpuid::has(crate::cpuid::Feature::TscDeadline) {
        super::apic::timer::arm_after_micros(1000)
    } else {
        super::apic::timer::arm_apic_ticks(TICKS[crate::smp::current_cpu()].load(Ordering::Acquire))
    }
}
pub fn arm_timer_at_micros(deadline_us: u64) -> Result<(), irq::IrqError> {
    if crate::cpuid::has(crate::cpuid::Feature::TscDeadline) {
        super::apic::timer::arm_at_micros(deadline_us)
    } else {
        // TICKS is calibrated per millisecond. Program the one-shot LAPIC
        // for the requested delta, including sub-millisecond wakeups.
        let per_ms = TICKS[crate::smp::current_cpu()].load(Ordering::Acquire);
        let delta_us = deadline_us.saturating_sub(time::uptime_micros()).max(1);
        let ticks = u64::from(per_ms).saturating_mul(delta_us).div_ceil(1_000);
        super::apic::timer::arm_apic_ticks(ticks.min(u64::from(u32::MAX)) as u32)
    }
}
pub fn send_reschedule(cpu: usize) -> Result<(), irq::IrqError> {
    super::apic::send_ipi(crate::boot::cpu_hardware_id(cpu).ok_or(irq::IrqError::Invalid)? as u32)
}
/// Atomically unmask and halt so an IPI cannot be lost between checking work and sleep.
pub fn idle_wait() {
    unsafe {
        asm!("sti", "hlt", options(nostack));
    }
}

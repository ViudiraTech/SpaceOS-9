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
#[repr(C)]
pub struct CpuLocal {
    pub index: usize,
    pub kernel_rsp: u64,
    pub user_rsp: u64,
    pub syscall_frame: u64,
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
            syscall_frame: 0,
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

pub fn install_cpu_index(index: usize) {
    let address = unsafe { (&raw mut (*LOCALS.0.get())[index]) as u64 };
    // SAFETY: permanent CPU-local object; configure IA32_GS_BASE and IA32_KERNEL_GS_BASE.
    unsafe {
        asm!("wrmsr", in("ecx") 0xc0000101u32, in("eax") address as u32, in("edx") (address >> 32) as u32, options(nostack));
        asm!("wrmsr", in("ecx") 0xc0000102u32, in("eax") address as u32, in("edx") (address >> 32) as u32, options(nostack));
    }
    super::syscall::init_syscall_msrs();
}

pub fn set_kernel_stack(cpu: usize, stack_top: u64) {
    unsafe {
        (*LOCALS.0.get())[cpu].kernel_rsp = stack_top;
    }
    super::interrupts::set_kernel_stack(cpu, stack_top);
}
pub fn current_cpu_index() -> Option<usize> {
    let index: usize;
    // SAFETY: BSP installs GS before scheduler initialization; APs before online.
    unsafe {
        asm!("mov {}, gs:[0]",out(reg) index,options(nomem,nostack,preserves_flags));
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
        super::paging::TLB_IPI_VECTOR as u32,
        super::paging::handle_tlb_ipi,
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
pub fn arm_scheduler_tick() -> Result<(), irq::IrqError> {
    if crate::cpuid::has(crate::cpuid::Feature::TscDeadline) {
        super::apic::timer::arm_after_micros(1000)
    } else {
        super::apic::timer::arm_apic_ticks(TICKS[crate::smp::current_cpu()].load(Ordering::Acquire))
    }
}
pub fn send_reschedule(cpu: usize) -> Result<(), irq::IrqError> {
    super::apic::send_ipi(crate::boot::cpu_hardware_id(cpu).ok_or(irq::IrqError::Invalid)? as u32)
}
/// Atomically unmask and halt so an IPI cannot be lost between checking work and sleep.
pub fn idle_wait() {
    unsafe {
        asm!("sti", "hlt", options(nomem, nostack));
    }
}

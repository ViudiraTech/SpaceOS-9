/*
 *
 *       src/arch/riscv64/scheduler.rs
 *       Hart-local trap state, SBI timer and reschedule IPI backend
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */
use crate::irq;
pub fn install_cpu_index(_cpu: usize) {} // sscratch installed with exception state.
pub fn set_current_task(_cpu: usize, _raw: u64) {}
pub fn current_task_raw() -> u64 {
    0
}
pub fn pagefault_disable() {}
pub fn pagefault_enable() {}
pub fn pagefault_disabled() -> bool {
    false
}
pub fn set_in_kernel(_val: u8) -> u8 {
    1
}
pub fn in_kernel(_cpu: usize) -> bool {
    false
}
pub fn set_fpu_owner(_cpu: usize, _tid: u64) {}
pub fn fpu_owner(_cpu: usize) -> u64 {
    0
}
pub fn register_scheduler_irqs() -> Result<(), irq::IrqError> {
    irq::register(super::clint::TIMER_IRQ, crate::sched::timer_interrupt)?;
    irq::register(super::clint::IPI_IRQ, crate::sched::reschedule_interrupt)
}
pub fn init_scheduler_cpu(cpu: usize) -> Result<(), irq::IrqError> {
    let hart = crate::boot::cpu_hardware_id(cpu).ok_or(irq::IrqError::Invalid)? as usize;
    if super::plic::ready() {
        super::plic::init_cpu(hart)?;
    }
    super::clint::init_cpu(hart)
}
pub fn cancel_scheduler_timer() {
    super::clint::cancel();
}

pub fn arm_scheduler_tick() -> Result<(), irq::IrqError> {
    super::clint::arm_after_micros(1000)
}
pub fn arm_timer_at_micros(deadline_us: u64) -> Result<(), irq::IrqError> {
    let now = crate::time::uptime_micros();
    let delta = deadline_us.saturating_sub(now).clamp(50, 4_000);
    super::clint::arm_after_micros(delta)
}
pub fn send_reschedule(cpu: usize) -> Result<(), irq::IrqError> {
    super::clint::send_ipi(
        crate::boot::cpu_hardware_id(cpu).ok_or(irq::IrqError::Invalid)? as usize,
    )
}
pub fn idle_wait() {
    // WFI resumes on a pending interrupt even while it is masked, so waiting
    // before unmasking cannot lose one that arrives after the work check.
    unsafe {
        core::arch::asm!("wfi", "csrsi sstatus, 2", options(nostack));
    }
}

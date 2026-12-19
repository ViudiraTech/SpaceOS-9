/*
 *
 *       src/arch/aarch64/exceptions/vector.rs
 *       AArch64 exception entry and interrupt dispatch
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::arch::{asm, global_asm};

use crate::{arch, printk};

global_asm!(include_str!("vector.S"));

/// Full user/IRQ integer register frame pushed by `vector.S` (272 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TrapFrame {
    pub x: [u64; 31],
    pub elr: u64,
    pub spsr: u64,
    pub sp: u64,
}

#[unsafe(no_mangle)]
extern "C" fn spacekernel_aarch64_irq(frame: *mut TrapFrame) {
    // SAFETY: vector.S passes its live 272-byte trap frame on this stack.
    let frame = unsafe { &mut *frame };
    let user = (frame.spsr & 0xf) == 0;
    crate::fpu::disable_current();
    crate::arch::gic::handle_irq();
    crate::sched::irq_exit();
    if user {
        crate::signal::deliver_on_interrupt(frame);
        // SAFETY: returning to EL0; the task's FPU state is already restored on switch.
        unsafe {
            let _ = crate::fpu::enable_user();
        }
    }
}

/// Handle synchronous EL0 exceptions other than SVC (Linux `arch/arm64/mm/fault.c`
/// and `arch/arm64/kernel/traps.c`). Returns cleanly when a page fault is resolved
/// or a user signal handler frame is installed; fatal unhanded faults exit.
#[unsafe(no_mangle)]
extern "C" fn spacekernel_aarch64_el0_exception(frame: *mut TrapFrame) {
    // SAFETY: vector.S passes its live 272-byte trap frame on this stack.
    let frame = unsafe { &mut *frame };
    let (esr, far): (u64, u64);
    // SAFETY: read exception syndrome and fault address while IRQs are still masked.
    unsafe {
        asm!(
            "mrs {esr}, esr_el1",
            "mrs {far}, far_el1",
            esr = out(reg) esr,
            far = out(reg) far,
            options(nomem, nostack)
        );
    }
    crate::fpu::disable_current();
    let ec = (esr >> 26) & 0x3f;
    let dfsc = esr & 0x3f;

    // EL0 Instruction Abort (0x20) or Data Abort (0x24).
    if ec == 0x20 || ec == 0x24 {
        let is_alignment = dfsc == 0x21;
        let is_ext_abort = matches!(dfsc, 0x10 | 0x11 | 0x14..=0x17);
        if is_alignment || is_ext_abort {
            arch::enable_interrupts();
            let sig = crate::signal::SIGBUS;
            arch::disable_interrupts();
            crate::signal::deliver_sync_fault(frame, sig, far);
            // SAFETY: returning to EL0 signal handler with IRQs masked.
            unsafe {
                let _ = crate::fpu::enable_user();
            }
            return;
        }
        let write = ec == 0x24 && ((esr >> 6) & 1) != 0;
        let exec = ec == 0x20;
        arch::enable_interrupts();
        let handled = crate::sched::current()
            .and_then(|task| task.address_space())
            .is_some_and(|space| {
                crate::user::uaccess::resolve_fault(&space, far, write, exec).unwrap_or(false)
            });
        arch::disable_interrupts();
        if handled {
            // SAFETY: page resolved; returning to EL0 with IRQs masked.
            unsafe {
                let _ = crate::fpu::enable_user();
            }
            return;
        }
        crate::signal::deliver_sync_fault(frame, crate::signal::SIGSEGV, far);
        // SAFETY: returning to EL0 signal handler with IRQs masked.
        unsafe {
            let _ = crate::fpu::enable_user();
        }
        return;
    }

    let (sig, addr) = match ec {
        0x22 | 0x26 => (crate::signal::SIGBUS, far), // PC / SP alignment fault
        0x2c => (crate::signal::SIGFPE, frame.elr),  // Trapped FP exception
        0x32 | 0x3c => (crate::signal::SIGTRAP, frame.elr), // Software step / BRK
        _ => (crate::signal::SIGILL, frame.elr),     // Unknown / illegal instruction
    };
    crate::signal::deliver_sync_fault(frame, sig, addr);
    // SAFETY: returning to EL0 signal handler with IRQs masked.
    unsafe {
        let _ = crate::fpu::enable_user();
    }
}

unsafe extern "C" {
    static __spacekernel_aarch64_vectors: u8;
}

pub(super) fn address() -> usize {
    core::ptr::addr_of!(__spacekernel_aarch64_vectors) as usize
}

#[unsafe(no_mangle)]
extern "C" fn spacekernel_aarch64_exception(vector: u64, original_sp: u64) -> ! {
    let (esr, elr, far, spsr): (u64, u64, u64, u64);
    // SAFETY: these registers describe the exception currently handled at EL1.
    unsafe {
        asm!("mrs {esr}, esr_el1", "mrs {elr}, elr_el1", "mrs {far}, far_el1",
            "mrs {spsr}, spsr_el1", esr = out(reg) esr, elr = out(reg) elr,
            far = out(reg) far, spsr = out(reg) spsr, options(nomem, nostack));
    }
    arch::disable_interrupts();
    if spsr & 15 == 0 {
        crate::fpu::disable_current();
        crate::syscall::set_last_user_exit_code(139);
        crate::sched::exit(139);
    }
    printk::emergency(format_args!(
        "aarch64 exception vector={vector} ESR={esr:#x} ELR={elr:#x} FAR={far:#x} SPSR={spsr:#x} SP={original_sp:#x}"
    ));
    loop {
        arch::halt();
    }
}

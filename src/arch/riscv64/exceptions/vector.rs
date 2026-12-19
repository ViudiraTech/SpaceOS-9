/*
 *
 *       src/arch/riscv64/exceptions/vector.rs
 *       RISC-V exception entry and interrupt dispatch
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::arch::{asm, global_asm};

use crate::{arch, printk};

global_asm!(include_str!("vector.S"));

/// Full trap register frame pushed by `vector.S` (272 bytes, 16-byte aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TrapFrame {
    pub ra: u64,
    pub t0: u64,
    pub t1: u64,
    pub t2: u64,
    pub a0: u64,
    pub a1: u64,
    pub a2: u64,
    pub a3: u64,
    pub a4: u64,
    pub a5: u64,
    pub a6: u64,
    pub a7: u64,
    pub t3: u64,
    pub t4: u64,
    pub t5: u64,
    pub t6: u64,
    pub s0: u64,
    pub s1: u64,
    pub s2: u64,
    pub s3: u64,
    pub s4: u64,
    pub s5: u64,
    pub s6: u64,
    pub s7: u64,
    pub s8: u64,
    pub s9: u64,
    pub s10: u64,
    pub s11: u64,
    pub gp: u64,
    pub tp: u64,
    pub sepc: u64,
    pub sstatus: u64,
    pub sp: u64,
    pub _pad: u64,
}

unsafe extern "C" {
    static __spacekernel_riscv64_trap: u8;
}

pub(super) fn address() -> usize {
    core::ptr::addr_of!(__spacekernel_riscv64_trap) as usize
}

#[unsafe(no_mangle)]
extern "C" fn spacekernel_riscv64_irq(cause: u64, frame: *mut TrapFrame) {
    // SAFETY: vector.S passes its live 272-byte trap frame on this stack.
    let frame = unsafe { &mut *frame };
    let user = (frame.sstatus & (1 << 8)) == 0;
    crate::fpu::disable_current();
    let irq_code = cause & !(1u64 << 63);
    match irq_code {
        // Supervisor external interrupt (PLIC)
        9 => {
            crate::arch::plic::handle_irq();
        }
        // Supervisor timer interrupt (CLINT / SBI / Sstc)
        5 => {
            crate::arch::clint::handle_timer_irq();
        }
        // Supervisor software interrupt (IPI)
        1 => {
            crate::arch::clint::handle_software_irq();
        }
        _ => {}
    }
    crate::sched::irq_exit();
    if user {
        crate::signal::deliver_on_interrupt(frame);
        // SAFETY: returning to U-mode; the task's FPU state is restored on switch.
        unsafe {
            let _ = crate::fpu::enable_user();
        }
    }
}

/// Handle synchronous U-mode traps other than `ecall` (Linux
/// `arch/riscv/mm/fault.c` and `arch/riscv/kernel/traps.c`).
#[unsafe(no_mangle)]
extern "C" fn spacekernel_riscv64_user_exception(frame: *mut TrapFrame) {
    // SAFETY: vector.S passes its live 272-byte trap frame on this stack.
    let frame = unsafe { &mut *frame };
    let (cause, tval): (u64, u64);
    // SAFETY: read scause/stval while interrupts are still masked.
    unsafe {
        asm!(
            "csrr {cause}, scause",
            "csrr {tval}, stval",
            cause = out(reg) cause,
            tval = out(reg) tval,
            options(nomem, nostack)
        );
    }
    crate::fpu::disable_current();

    // Instruction (12), Load (13), or Store/AMO (15) page fault.
    if matches!(cause, 12 | 13 | 15) {
        let write = cause == 15;
        let exec = cause == 12;
        arch::enable_interrupts();
        let handled = crate::sched::current()
            .and_then(|task| task.address_space())
            .is_some_and(|space| {
                crate::user::uaccess::resolve_fault(&space, tval, write, exec).unwrap_or(false)
            });
        arch::disable_interrupts();
        if handled {
            // SAFETY: fault resolved; returning to U-mode with IRQs masked.
            unsafe {
                let _ = crate::fpu::enable_user();
            }
            return;
        }
        crate::signal::deliver_sync_fault(frame, crate::signal::SIGSEGV, tval);
        // SAFETY: returning to U-mode signal handler with IRQs masked.
        unsafe {
            let _ = crate::fpu::enable_user();
        }
        return;
    }

    let (sig, addr) = match cause {
        0 | 4 | 6 => (crate::signal::SIGBUS, tval), // Address misaligned
        1 | 5 | 7 => (crate::signal::SIGSEGV, tval), // Access fault
        2 => (crate::signal::SIGILL, frame.sepc),   // Illegal instruction
        3 => (crate::signal::SIGTRAP, frame.sepc),  // Breakpoint (ebreak)
        _ => (crate::signal::SIGSEGV, tval),
    };
    crate::signal::deliver_sync_fault(frame, sig, addr);
    // SAFETY: returning to U-mode signal handler with IRQs masked.
    unsafe {
        let _ = crate::fpu::enable_user();
    }
}

#[unsafe(no_mangle)]
extern "C" fn spacekernel_riscv64_exception(original_sp: u64, original_t0: u64) -> ! {
    let (cause, epc, tval, status): (u64, u64, u64, u64);
    // SAFETY: supervisor CSRs describe the currently entered trap.
    unsafe {
        asm!("csrr {cause}, scause", "csrr {epc}, sepc", "csrr {tval}, stval",
            "csrr {status}, sstatus", cause = out(reg) cause, epc = out(reg) epc,
            tval = out(reg) tval, status = out(reg) status, options(nomem, nostack));
    }
    arch::disable_interrupts();
    if status & (1 << 8) == 0 {
        crate::fpu::disable_current();
        crate::syscall::set_last_user_exit_code(139);
        crate::sched::exit(139);
    }
    printk::emergency(format_args!(
        "riscv64 trap cause={cause:#x} EPC={epc:#x} TVAL={tval:#x} STATUS={status:#x} SP={original_sp:#x} T0={original_t0:#x}"
    ));
    loop {
        arch::halt();
    }
}

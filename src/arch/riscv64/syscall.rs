/*
 *
 *       src/arch/riscv64/syscall.rs
 *       RISC-V 64 user context capture and clone child return handoff
 *
 *       2026/12/13 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Captures the parent's live U-mode register state at a Linux `clone`/`clone3`
//! syscall boundary and enters user mode in the child with `a0 = 0`.

use super::TrapFrame;
use core::arch::asm;

/// Complete U-mode register state needed for a cloned task to resume after
/// `ecall` with return value `a0 = 0`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UserContext {
    pub frame: TrapFrame,
}

impl UserContext {
    pub fn set_stack(&mut self, stack: u64) {
        self.frame.sp = stack;
    }

    pub fn set_tls(&mut self, tls: u64) {
        self.frame.tp = tls;
    }
}

/// Capture the current user context while a syscall is executing.
pub fn capture_user_context() -> Option<UserContext> {
    let task = crate::sched::current()?;
    let frame_ptr = task.syscall_frame() as *const TrapFrame;
    if frame_ptr.is_null() {
        return None;
    }
    // SAFETY: the task's live syscall TrapFrame stays valid on its kernel stack
    // for the entire duration of `spacekernel_syscall_c`.
    let frame = unsafe { *frame_ptr };
    Some(UserContext { frame })
}

/// Enter U-mode with the captured context and return value `a0 = 0`.
///
/// # Safety
/// The current address space must belong to this task, and the context must
/// describe valid user register state owned by the child.
pub unsafe fn enter_user_context(context: &UserContext) -> ! {
    crate::arch::disable_interrupts();
    let ctx = context.frame;
    // SAFETY: IRQs are masked and this CPU owns the child task immediately before sret.
    unsafe {
        let _ = crate::fpu::enable_user();
        let mut sstatus: u64;
        asm!("csrr {}, sstatus", out(reg) sstatus, options(nomem, nostack));
        sstatus &= !(1 << 8); // SPP = 0 (U-mode)
        sstatus &= !(1 << 1); // SIE = 0 (masked until sret)
        sstatus |= 1 << 5; // SPIE = 1 (enable interrupts in U-mode)
        sstatus |= 1 << 18; // SUM = 1
        asm!(
            "csrw sstatus, {status}",
            "csrw sepc, {epc}",
            "ld ra, 0(a0)",
            "ld t0, 8(a0)",
            "ld t1, 16(a0)",
            "ld t2, 24(a0)",
            "ld a1, 40(a0)",
            "ld a2, 48(a0)",
            "ld a3, 56(a0)",
            "ld a4, 64(a0)",
            "ld a5, 72(a0)",
            "ld a6, 80(a0)",
            "ld a7, 88(a0)",
            "ld t3, 96(a0)",
            "ld t4, 104(a0)",
            "ld t5, 112(a0)",
            "ld t6, 120(a0)",
            "ld s0, 128(a0)",
            "ld s1, 136(a0)",
            "ld s2, 144(a0)",
            "ld s3, 152(a0)",
            "ld s4, 160(a0)",
            "ld s5, 168(a0)",
            "ld s6, 176(a0)",
            "ld s7, 184(a0)",
            "ld s8, 192(a0)",
            "ld s9, 200(a0)",
            "ld s10, 208(a0)",
            "ld s11, 216(a0)",
            "ld gp, 224(a0)",
            "ld tp, 232(a0)",
            "ld sp, 256(a0)",
            "mv a0, zero",
            "sret",
            in("a0") &ctx as *const TrapFrame,
            status = in(reg) sstatus,
            epc = in(reg) ctx.sepc,
            options(noreturn)
        );
    }
}

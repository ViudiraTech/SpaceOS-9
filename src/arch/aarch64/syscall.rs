/*
 *
 *       src/arch/aarch64/syscall.rs
 *       AArch64 user context capture and clone child return handoff
 *
 *       2026/12/13 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Captures the parent's live EL0 register state at a Linux `clone`/`clone3`
//! syscall boundary and enters user mode in the child with `x0 = 0`.

use super::{TrapFrame, exceptions};
use core::arch::asm;

/// Complete EL0 register state needed for a cloned task to resume after `svc #0`
/// with return value 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UserContext {
    pub x: [u64; 31],
    pub sp: u64,
    pub elr: u64,
    pub spsr: u64,
    pub tpidr_el0: u64,
}

impl UserContext {
    pub fn set_stack(&mut self, stack: u64) {
        self.sp = stack;
    }

    pub fn set_tls(&mut self, tls: u64) {
        self.tpidr_el0 = tls;
    }
}

/// Capture the current user context while a syscall is executing.
pub fn capture_user_context() -> Option<UserContext> {
    let task = crate::sched::current()?;
    let frame_ptr = task.syscall_frame() as *const TrapFrame;
    if frame_ptr.is_null() {
        return None;
    }
    let tpidr_el0: u64;
    // SAFETY: reading the current thread's EL0 TLS register is side-effect free.
    unsafe {
        asm!("mrs {}, tpidr_el0", out(reg) tpidr_el0, options(nomem, nostack));
    }
    // SAFETY: the task's live syscall TrapFrame stays valid on its kernel stack
    // for the entire duration of `spacekernel_syscall_c`.
    let frame = unsafe { &*frame_ptr };
    Some(UserContext {
        x: frame.x,
        sp: frame.sp,
        elr: frame.elr,
        // Preserve user NZCV condition flags; keep EL0t and interrupts unmasked.
        spsr: frame.spsr & 0xf000_0000,
        tpidr_el0,
    })
}

/// Enter EL0 with the captured context and return value `x0 = 0`.
///
/// # Safety
/// The current address space must belong to this task, and the context must
/// describe valid user register state owned by the child.
pub unsafe fn enter_user_context(context: &UserContext) -> ! {
    crate::arch::disable_interrupts();
    let ksp = exceptions::current_kernel_stack();
    let ctx = *context;
    // SAFETY: this task owns the current CPU with IRQs masked immediately before ERET.
    unsafe {
        let _ = crate::fpu::enable_user();
        asm!(
            "msr tpidr_el0, {tls}",
            "msr sp_el0, {usp}",
            "msr elr_el1, {elr}",
            "msr spsr_el1, {spsr}",
            "isb",
            "cbz {ksp}, 1f",
            "mov sp, {ksp}",
            "1:",
            "ldp x1, x2, [x0, #8]",
            "ldp x3, x4, [x0, #24]",
            "ldp x5, x6, [x0, #40]",
            "ldp x7, x8, [x0, #56]",
            "ldp x9, x10, [x0, #72]",
            "ldp x11, x12, [x0, #88]",
            "ldp x13, x14, [x0, #104]",
            "ldp x15, x16, [x0, #120]",
            "ldp x17, x18, [x0, #136]",
            "ldp x19, x20, [x0, #152]",
            "ldp x21, x22, [x0, #168]",
            "ldp x23, x24, [x0, #184]",
            "ldp x25, x26, [x0, #200]",
            "ldp x27, x28, [x0, #216]",
            "ldp x29, x30, [x0, #232]",
            "mov x0, xzr",
            "eret",
            in("x0") &ctx as *const UserContext,
            tls = in(reg) ctx.tpidr_el0,
            usp = in(reg) ctx.sp,
            elr = in(reg) ctx.elr,
            spsr = in(reg) ctx.spsr,
            ksp = in(reg) ksp,
            options(noreturn)
        );
    }
}

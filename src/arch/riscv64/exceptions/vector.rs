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

use crate::arch;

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
        return_to_user(frame);
    }
}

/// Return to U-mode: run pending work, then hand the CPU back.
fn return_to_user(frame: &mut TrapFrame) {
    arch::disable_interrupts();
    crate::signal::exit_to_user(frame);
    // SAFETY: this CPU owns the task, whose FPU state was restored on switch,
    // and interrupts are masked until SRET.
    unsafe {
        let _ = crate::fpu::enable_user();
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
    // Resolving a fault and writing a signal frame may both sleep.
    arch::enable_interrupts();

    let (sig, code, addr) = match cause {
        // Instruction (12), Load (13), or Store/AMO (15) page fault.
        12 | 13 | 15 => {
            let result = crate::sched::current()
                .and_then(|task| task.address_space())
                .map_or(Ok(false), |space| {
                    crate::user::uaccess::resolve_user_fault(&space, tval, cause == 15, cause == 12)
                });
            if result == Ok(true) {
                return_to_user(frame);
                return;
            }
            let (signal, code) = crate::user::uaccess::page_fault_signal(result, tval);
            (signal, code, tval)
        }
        0 | 4 | 6 => (crate::signal::SIGBUS, 1, tval), // Address misaligned
        1 | 5 | 7 => (crate::signal::SIGSEGV, 2, tval), // Access fault
        2 => (crate::signal::SIGILL, 1, frame.sepc),   // Illegal instruction
        3 => (crate::signal::SIGTRAP, 1, frame.sepc),  // Breakpoint (ebreak)
        _ => (crate::signal::SIGSEGV, 1, tval),
    };
    let fault = crate::signal::Fault {
        number: sig,
        si_code: code,
        address: addr,
    };
    crate::signal::deliver_sync_fault(frame, fault, "U-mode exception");
    return_to_user(frame);
}

#[unsafe(no_mangle)]
extern "C" fn spacekernel_riscv64_exception(frame: *const TrapFrame) -> ! {
    // SAFETY: vector.S passes the frame it saved on the interrupted stack.
    let frame = unsafe { &*frame };
    let (cause, tval): (u64, u64);
    // SAFETY: supervisor CSRs describe the currently entered trap.
    unsafe {
        asm!("csrr {cause}, scause", "csrr {tval}, stval", cause = out(reg) cause,
            tval = out(reg) tval, options(nomem, nostack));
    }
    arch::disable_interrupts();
    if frame.sstatus & (1 << 8) == 0 {
        crate::fpu::disable_current();
        crate::syscall::set_last_user_exit_code(139);
        crate::sched::exit(139);
    }
    crate::panic::exception(
        format_args!("{} at {tval:#x}, cause {cause:#x}", cause_name(cause)),
        frame.registers(),
    )
}

fn cause_name(cause: u64) -> &'static str {
    match cause {
        0 | 4 | 6 => "misaligned access",
        1 | 5 | 7 => "access fault",
        2 => "illegal instruction",
        3 => "breakpoint",
        12 => "instruction page fault",
        13 => "load page fault",
        15 => "store page fault",
        _ => "unexpected trap",
    }
}

/// Where the caller's frame pointer is, relative to a frame pointer, which
/// points above the frame on RISC-V. The return address follows it.
pub const FRAME_LINK: i64 = -16;

/// There is no NMI: a hart that keeps interrupts off cannot be stopped.
pub fn send_stop_nmi(_cpu: usize) {}

impl TrapFrame {
    /// For the panic report.
    pub fn registers(&self) -> crate::panic::Registers {
        let mut out = crate::panic::Registers::new(self.sepc, self.s0);
        let (cause, tval): (u64, u64);
        // SAFETY: reading the cause of the last trap changes nothing.
        unsafe {
            asm!("csrr {}, scause", "csrr {}, stval", out(reg) cause, out(reg) tval,
                options(nomem, nostack));
        }
        for (name, value) in [
            ("PC", self.sepc),
            ("RA", self.ra),
            ("SP", self.sp),
            ("GP", self.gp),
            ("TP", self.tp),
            ("T0", self.t0),
            ("T1", self.t1),
            ("T2", self.t2),
            ("S0", self.s0),
            ("S1", self.s1),
            ("A0", self.a0),
            ("A1", self.a1),
            ("A2", self.a2),
            ("A3", self.a3),
            ("A4", self.a4),
            ("A5", self.a5),
            ("A6", self.a6),
            ("A7", self.a7),
            ("S2", self.s2),
            ("S3", self.s3),
            ("S4", self.s4),
            ("S5", self.s5),
            ("S6", self.s6),
            ("S7", self.s7),
            ("S8", self.s8),
            ("S9", self.s9),
            ("S10", self.s10),
            ("S11", self.s11),
            ("T3", self.t3),
            ("T4", self.t4),
            ("T5", self.t5),
            ("T6", self.t6),
            ("STA", self.sstatus),
            ("CAU", cause),
            ("VAL", tval),
        ] {
            out.push(name, value);
        }
        out
    }
}

/// The registers here, for a panic that no exception raised.
#[inline(always)]
pub fn current_registers() -> crate::panic::Registers {
    let mut frame = [0u64; 34];
    // SAFETY: stores every register at its place in the frame.
    unsafe {
        asm!(
            "sd ra, 0(a0)", "sd t0, 8(a0)", "sd t1, 16(a0)", "sd t2, 24(a0)", "sd a0, 32(a0)",
            "sd a1, 40(a0)", "sd a2, 48(a0)", "sd a3, 56(a0)", "sd a4, 64(a0)",
            "sd a5, 72(a0)", "sd a6, 80(a0)", "sd a7, 88(a0)", "sd t3, 96(a0)",
            "sd t4, 104(a0)", "sd t5, 112(a0)", "sd t6, 120(a0)", "sd s0, 128(a0)",
            "sd s1, 136(a0)", "sd s2, 144(a0)", "sd s3, 152(a0)", "sd s4, 160(a0)",
            "sd s5, 168(a0)", "sd s6, 176(a0)", "sd s7, 184(a0)", "sd s8, 192(a0)",
            "sd s9, 200(a0)", "sd s10, 208(a0)", "sd s11, 216(a0)", "sd gp, 224(a0)",
            "sd tp, 232(a0)", "auipc a1, 0", "sd a1, 240(a0)", "csrr a1, sstatus",
            "sd a1, 248(a0)", "sd sp, 256(a0)",
            in("a0") &raw mut frame, out("a1") _,
        );
    }
    // SAFETY: the frame is 34 registers, as in vector.S.
    unsafe { core::mem::transmute::<[u64; 34], TrapFrame>(frame) }.registers()
}

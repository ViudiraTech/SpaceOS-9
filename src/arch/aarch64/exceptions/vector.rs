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

use crate::arch;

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
        return_to_user(frame);
    }
}

/// Return to EL0: run pending work, then hand the CPU back.
fn return_to_user(frame: &mut TrapFrame) {
    arch::disable_interrupts();
    crate::signal::exit_to_user(frame);
    // SAFETY: this CPU owns the task, whose FPU state was restored on switch,
    // and interrupts are masked until ERET.
    unsafe {
        let _ = crate::fpu::enable_user();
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
    // Resolving a fault and writing a signal frame may both sleep.
    arch::enable_interrupts();
    let ec = (esr >> 26) & 0x3f;
    let dfsc = esr & 0x3f;

    // EL0 Instruction Abort (0x20) or Data Abort (0x24).
    let (sig, code, addr) = if ec == 0x20 || ec == 0x24 {
        if dfsc == 0x21 {
            (crate::signal::SIGBUS, 1, far) // BUS_ADRALN
        } else if matches!(dfsc, 0x10 | 0x11 | 0x14..=0x17) {
            (crate::signal::SIGBUS, 3, far) // BUS_OBJERR
        } else {
            let write = ec == 0x24 && ((esr >> 6) & 1) != 0;
            let exec = ec == 0x20;
            let result = crate::sched::current()
                .and_then(|task| task.address_space())
                .map_or(Ok(false), |space| {
                    crate::user::uaccess::resolve_user_fault(&space, far, write, exec)
                });
            if result == Ok(true) {
                return_to_user(frame);
                return;
            }
            let (signal, code) = crate::user::uaccess::page_fault_signal(result, far);
            (signal, code, far)
        }
    } else {
        match ec {
            0x22 => (crate::signal::SIGBUS, 1, far),      // PC alignment
            0x26 => (crate::signal::SIGBUS, 1, frame.sp), // SP alignment
            0x2c => (crate::signal::SIGFPE, 1, frame.elr), // Trapped FP exception
            0x32 => (crate::signal::SIGTRAP, 2, frame.elr), // Software step
            0x3c => (crate::signal::SIGTRAP, 1, frame.elr), // BRK
            _ => (crate::signal::SIGILL, 1, frame.elr),   // Undefined instruction
        }
    };
    let fault = crate::signal::Fault {
        number: sig,
        si_code: code,
        address: addr,
    };
    crate::signal::deliver_sync_fault(frame, fault, "EL0 exception");
    return_to_user(frame);
}

unsafe extern "C" {
    static __spacekernel_aarch64_vectors: u8;
}

pub(super) fn address() -> usize {
    core::ptr::addr_of!(__spacekernel_aarch64_vectors) as usize
}

#[unsafe(no_mangle)]
extern "C" fn spacekernel_aarch64_exception(vector: u64, frame: *const TrapFrame) -> ! {
    // SAFETY: vector.S passes the frame it saved on the emergency stack.
    let frame = unsafe { &*frame };
    let (esr, far): (u64, u64);
    // SAFETY: these registers describe the exception currently handled at EL1.
    unsafe {
        asm!("mrs {esr}, esr_el1", "mrs {far}, far_el1", esr = out(reg) esr,
            far = out(reg) far, options(nomem, nostack));
    }
    arch::disable_interrupts();
    if frame.spsr & 15 == 0 {
        crate::fpu::disable_current();
        crate::syscall::set_last_user_exit_code(139);
        crate::sched::exit(139);
    }
    crate::panic::exception(
        format_args!("{} at {far:#x}, vector {vector}, ESR {esr:#x}", class(esr)),
        frame.registers(),
    )
}

/// `esr_get_class_string` for what the kernel can cause.
fn class(esr: u64) -> &'static str {
    match esr >> 26 & 0x3f {
        0x07 => "FP access",
        0x0e => "illegal execution state",
        0x21 => "instruction abort",
        0x22 => "PC alignment fault",
        0x25 => "data abort",
        0x26 => "SP alignment fault",
        0x2f => "SError",
        0x3c => "BRK instruction",
        _ => "unexpected exception",
    }
}

const NAMES: [&str; 31] = [
    "X0", "X1", "X2", "X3", "X4", "X5", "X6", "X7", "X8", "X9", "X10", "X11", "X12", "X13", "X14",
    "X15", "X16", "X17", "X18", "X19", "X20", "X21", "X22", "X23", "X24", "X25", "X26", "X27",
    "X28", "FP", "LR",
];

/// Where the caller's frame pointer is, relative to a frame pointer. The
/// return address follows it.
pub const FRAME_LINK: i64 = 0;

/// There is no NMI: a CPU that keeps interrupts off cannot be stopped.
pub fn send_stop_nmi(_cpu: usize) {}

impl TrapFrame {
    /// For the panic report.
    pub fn registers(&self) -> crate::panic::Registers {
        let mut out = crate::panic::Registers::new(self.elr, self.x[29]);
        out.push("PC", self.elr);
        out.push("SP", self.sp);
        for (name, value) in NAMES.iter().zip(self.x) {
            out.push(name, value);
        }
        let (esr, far): (u64, u64);
        // SAFETY: reading the syndrome of the last exception changes nothing.
        unsafe {
            asm!("mrs {}, esr_el1", "mrs {}, far_el1", out(reg) esr, out(reg) far,
                options(nomem, nostack));
        }
        out.push("PST", self.spsr);
        out.push("ESR", esr);
        out.push("FAR", far);
        out
    }
}

/// The registers here, for a panic that no exception raised.
#[inline(always)]
pub fn current_registers() -> crate::panic::Registers {
    let mut frame = TrapFrame {
        x: [0; 31],
        elr: 0,
        spsr: 0,
        sp: 0,
    };
    // SAFETY: stores every register at its place in the frame.
    unsafe {
        asm!(
            "stp x0, x1, [x0]", "stp x2, x3, [x0, #16]", "stp x4, x5, [x0, #32]",
            "stp x6, x7, [x0, #48]", "stp x8, x9, [x0, #64]", "stp x10, x11, [x0, #80]",
            "stp x12, x13, [x0, #96]", "stp x14, x15, [x0, #112]",
            "stp x16, x17, [x0, #128]", "stp x18, x19, [x0, #144]",
            "stp x20, x21, [x0, #160]", "stp x22, x23, [x0, #176]",
            "stp x24, x25, [x0, #192]", "stp x26, x27, [x0, #208]",
            "stp x28, x29, [x0, #224]", "str x30, [x0, #240]",
            "adr x1, .", "str x1, [x0, #248]", "mov x1, sp", "str x1, [x0, #264]",
            in("x0") &raw mut frame, out("x1") _,
        );
    }
    frame.registers()
}

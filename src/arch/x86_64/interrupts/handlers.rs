/*
 *
 *       src/arch/x86_64/interrupts/handlers.rs
 *       Interrupt and exception entry, fault recovery and fault reporting
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Entries follow Linux `idtentry`: a naked stub saves the complete register
//! file as a `TrapFrame` and calls an ordinary SysV handler, so every return to
//! user mode can deliver signals. Reporting a kernel fault is lock independent
//! and does not allocate.
use crate::{
    arch::{self, TrapFrame},
    printk, signal,
};
use x86_64::{
    registers::control::Cr2,
    structures::idt::{InterruptStackFrame, PageFaultErrorCode},
};

/// Body of an entry stub. `$argument` pushes the handler's second argument
/// unless the CPU already pushed an error code; that slot then becomes the
/// frame's RAX slot.
///
/// Hardware aligns RSP before pushing, but the handlers may be entered from
/// any kernel stack depth, so realign for the SysV call. RBP keeps the frame.
macro_rules! trap_entry {
    ($argument:literal, $handler:path $(, $extra:ident = $value:expr)?) => {
        core::arch::naked_asm!(
            "cld",
            $argument,
            "push rdi", "push rsi", "push rdx", "push r10", "push r8", "push r9",
            "push rcx", "push r11", "push rbx", "push rbp",
            "push r12", "push r13", "push r14", "push r15",
            "mov rsi, [rsp + 112]",
            "mov [rsp + 112], rax",
            "mov rbp, rsp",
            "test byte ptr [rsp + 128], 3",
            "jz 2f",
            "swapgs",
            "2:",
            // Neither path may run ahead with the wrong GS base (CVE-2019-1125).
            "lfence",
            "and rsp, -16",
            "mov rdi, rbp",
            "call {handler}",
            "mov rsp, rbp",
            "test byte ptr [rsp + 128], 3",
            "jz 3f",
            "swapgs",
            "3:",
            "pop r15", "pop r14", "pop r13", "pop r12",
            "pop rbp", "pop rbx", "pop r11", "pop rcx",
            "pop r9", "pop r8", "pop r10", "pop rdx", "pop rsi", "pop rdi", "pop rax",
            "iretq",
            handler = sym $handler,
            $($extra = const $value,)?
        )
    };
}

/// An exception that pushes no error code; the handler receives zero.
macro_rules! exception {
    ($name:ident, $handler:path) => {
        #[unsafe(naked)]
        pub(super) extern "x86-interrupt" fn $name(_: InterruptStackFrame) {
            trap_entry!("push 0", $handler)
        }
    };
}

/// An exception for which the CPU pushes an error code.
macro_rules! exception_with_code {
    ($name:ident, $code:ty, $handler:path $(, $ret:ty)?) => {
        #[unsafe(naked)]
        pub(super) extern "x86-interrupt" fn $name(_: InterruptStackFrame, _: $code) $(-> $ret)? {
            trap_entry!("", $handler)
        }
    };
}

/// Return to user mode: run pending work, then hand the CPU back.
fn return_to_user(frame: &mut TrapFrame) {
    arch::disable_interrupts();
    signal::exit_to_user(frame);
    // SAFETY: this CPU owns the task and interrupts are masked until IRETQ.
    unsafe {
        let _ = crate::fpu::enable_user();
    }
    arch::set_in_kernel(0);
}

/// Linux `do_error_trap`: a user fault becomes a signal the process may
/// handle; a kernel fault without a fixup is fatal.
fn error_trap(frame: &mut TrapFrame, code: u64, vector: u64, name: &str, number: u32) {
    arch::clac_if_smap();
    if !frame.from_user() {
        if super::super::extable::fixup_fault(frame) {
            return;
        }
        fatal(name, frame, code);
    }
    arch::set_in_kernel(1);
    arch::enable_interrupts();
    // Linux sends these without a specific cause as SI_KERNEL (`force_sig`).
    let (si_code, address) = match vector {
        0 => (1, frame.rip), // FPE_INTDIV
        1 => (2, frame.rip), // TRAP_TRACE
        6 => (2, frame.rip), // ILL_ILLOPN
        17 => (1, 0),        // BUS_ADRALN
        _ => (signal::SI_KERNEL, 0),
    };
    let fault = signal::Fault {
        number,
        si_code,
        address,
        trap: [0, vector, code],
    };
    signal::deliver_sync_fault(frame, fault, name);
    return_to_user(frame);
}

fn fatal(name: &str, frame: &TrapFrame, code: u64) -> ! {
    crate::panic::exception(format_args!("{name} code={code:#x}"), frame.registers())
}

macro_rules! error_handler {
    ($name:ident, $vector:literal, $label:literal, $signal:ident) => {
        mod $name {
            use super::*;
            pub(super) extern "C" fn handle(frame: &mut TrapFrame, code: u64) {
                error_trap(frame, code, $vector, $label, signal::$signal);
            }
        }
    };
}

macro_rules! error {
    ($name:ident, $vector:literal, $label:literal, $signal:ident) => {
        error_handler!($name, $vector, $label, $signal);
        exception!($name, $name::handle);
    };
    ($name:ident, $vector:literal, $label:literal, $signal:ident, code) => {
        error_handler!($name, $vector, $label, $signal);
        exception_with_code!($name, u64, $name::handle);
    };
}

error!(divide_error, 0, "#DE divide error", SIGFPE);
error!(debug_trap, 1, "#DB debug trap", SIGTRAP);
error!(breakpoint, 3, "#BP breakpoint", SIGTRAP);
error!(overflow, 4, "#OF overflow", SIGSEGV);
error!(bound_range, 5, "#BR bound range", SIGSEGV);
error!(invalid_opcode, 6, "#UD invalid opcode", SIGILL);
error!(device_not_available, 7, "#NM device unavailable", SIGILL);
error!(invalid_tss, 10, "#TS invalid TSS", SIGSEGV, code);
error!(segment_not_present, 11, "#NP segment absent", SIGBUS, code);
error!(stack_segment_fault, 12, "#SS stack segment", SIGBUS, code);
error!(
    general_protection,
    13, "#GP general protection", SIGSEGV, code
);
error!(x87_floating_point, 16, "#MF floating point", SIGFPE);
error!(alignment_check, 17, "#AC alignment", SIGBUS, code);
error!(simd_floating_point, 19, "#XM SIMD floating point", SIGFPE);
error!(virtualization, 20, "#VE virtualization", SIGSEGV);
error!(cp_protection, 21, "#CP control protection", SIGSEGV, code);

#[unsafe(naked)]
pub(super) extern "x86-interrupt" fn external<const VECTOR: u8>(_: InterruptStackFrame) {
    trap_entry!("push {vector}", do_external, vector = VECTOR as u32)
}

extern "C" fn do_external(frame: &mut TrapFrame, vector: u64) {
    arch::clac_if_smap();
    let user = frame.from_user();
    // The handler charges the interrupted context, so a tick sees which mode
    // the CPU was in; scheduling after it is kernel time.
    let previous = arch::set_in_kernel(u8::from(!user));
    crate::fpu::disable_current();
    arch::apic::dispatch(vector as u8);
    arch::set_in_kernel(1);
    crate::sched::irq_exit();
    if user {
        return_to_user(frame);
    } else {
        arch::set_in_kernel(previous);
    }
}

exception_with_code!(page_fault, PageFaultErrorCode, do_page_fault);

extern "C" fn do_page_fault(frame: &mut TrapFrame, code: u64) {
    arch::clac_if_smap();
    let address = Cr2::read_raw();
    let access = PageFaultErrorCode::from_bits_retain(code);
    if !frame.from_user() {
        // Direct user accesses recover through the exception table.
        if super::super::extable::fixup_page_fault(frame, address, access) {
            return;
        }
        crate::panic::exception(
            format_args!("#PF page fault at {address:#x} code={code:#x} ({access:?})"),
            frame.registers(),
        );
    }
    arch::set_in_kernel(1);
    // File-backed pages may sleep on filesystem locks.
    arch::enable_interrupts();
    let result = crate::sched::current()
        .and_then(|task| task.address_space())
        .map_or(Ok(false), |space| {
            crate::user::uaccess::resolve_user_fault(
                &space,
                address,
                access.contains(PageFaultErrorCode::CAUSED_BY_WRITE),
                access.contains(PageFaultErrorCode::INSTRUCTION_FETCH),
            )
        });
    if result != Ok(true) {
        let (number, si_code) = crate::user::uaccess::page_fault_signal(result, address);
        let fault = signal::Fault {
            number,
            si_code,
            address,
            trap: [address, 14, code],
        };
        signal::deliver_sync_fault(frame, fault, "#PF page fault");
    }
    return_to_user(frame);
}

pub(super) extern "x86-interrupt" fn nmi(frame: InterruptStackFrame) {
    if let Some(id) = arch::apic::local_id() {
        crate::panic::stop_from_nmi(id.into());
    }
    printk::emergency(format_args!("nmi: frame={frame:#?}"));
}

exception_with_code!(double_fault, u64, do_double_fault, !);
extern "C" fn do_double_fault(frame: &mut TrapFrame, code: u64) -> ! {
    // A kernel stack overflow faults on its guard page, and pushing the #PF
    // frame onto the same stack faults again: report CR2 so the overflowing
    // stack can be identified (CR2 just below a stack's base).
    let cr2 = Cr2::read_raw();
    crate::panic::exception(
        format_args!(
            "#DF double fault code={code:#x}, cr2={cr2:#x} (just below a kernel stack: it overflowed)"
        ),
        frame.registers(),
    )
}

pub(super) extern "x86-interrupt" fn machine_check(frame: InterruptStackFrame) -> ! {
    let mut registers = arch::current_registers();
    registers.pc = frame.instruction_pointer.as_u64();
    crate::panic::exception(
        format_args!(
            "#MC machine check at {:#x}, rsp={:#x}",
            frame.instruction_pointer.as_u64(),
            frame.stack_pointer.as_u64()
        ),
        registers,
    )
}

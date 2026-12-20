/*
 *
 *       src/arch/x86_64/interrupts/handlers.rs
 *       Fault reporting is lock independent and does not allocate
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Fault reporting is lock independent and does not allocate.
use crate::{arch, printk};
use x86_64::{
    registers::control::Cr2,
    structures::idt::{InterruptStackFrame, PageFaultErrorCode},
};

fn user_entry(frame: &InterruptStackFrame) -> bool {
    let user = frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3;
    if user {
        unsafe {
            core::arch::asm!("swapgs", "lfence", options(nostack));
        }
    }
    user
}
fn user_return(user: bool) {
    if user {
        unsafe {
            core::arch::asm!("swapgs", options(nostack));
        }
    }
}
fn fatal_user(name: &str, frame: &InterruptStackFrame, code: Option<u64>, signal: u32) -> ! {
    // Interrupt entry from user mode leaves the kernel GS base parked.
    unsafe {
        core::arch::asm!("swapgs", "lfence", options(nostack));
    }
    crate::fpu::disable_current();
    arch::enable_interrupts();
    crate::kwarn!(
        "user fault: {} code={:?} ip={:?}",
        name,
        code,
        frame.instruction_pointer
    );
    crate::syscall::set_last_user_exit_code(128 + signal as i32);
    crate::signal::force_fatal(signal, true)
}

fn fatal(name: &str, frame: &InterruptStackFrame, code: Option<u64>) -> ! {
    if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
        fatal_user(name, frame, code, crate::signal::SIGSEGV);
    }
    arch::disable_interrupts();
    printk::emergency(format_args!("{name} code={code:?} frame={frame:#?}"));
    loop {
        arch::halt();
    }
}

macro_rules! fatal_no_code {
    ($name:ident, $label:literal, $signal:expr) => {
        pub(super) extern "x86-interrupt" fn $name(frame: InterruptStackFrame) {
            if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
                fatal_user($label, &frame, None, $signal);
            }
            fatal($label, &frame, None)
        }
    };
}

// Hardware aligns RSP to 16 bytes, then pushes five IRET words and an
// error code. LLVM's x86-interrupt prologue for this six-word frame can
// leave RSP 8 mod 16 at a call. Like Linux idtentry_body, pass the frame
// and code separately to a normal SysV handler. Preserve all caller-saved
// GPRs plus one padding word; the callee preserves the other registers.
macro_rules! error_entry {
    ($name:ident, $code:ty, $handler:path $(, $ret:ty)?) => {
        #[unsafe(naked)]
        pub(super) extern "x86-interrupt" fn $name(_: InterruptStackFrame, _: $code) $(-> $ret)? {
            core::arch::naked_asm!(
                "cld",
                "push rax", "push rcx", "push rdx", "push rsi", "push rdi",
                "push r8", "push r9", "push r10", "push r11",
                "sub rsp, 8",
                "lea rdi, [rsp + 88]", "mov rsi, [rsp + 80]",
                "call {handler}",
                "add rsp, 8",
                "pop r11", "pop r10", "pop r9", "pop r8",
                "pop rdi", "pop rsi", "pop rdx", "pop rcx", "pop rax",
                "add rsp, 8", "iretq",
                handler = sym $handler,
            );
        }
    };
}

macro_rules! fatal_with_code {
    ($name:ident, $label:literal, $signal:expr) => {
        mod $name {
            use super::*;
            pub(super) extern "C" fn handle(frame: &InterruptStackFrame, code: u64) -> ! {
                if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
                    fatal_user($label, frame, Some(code), $signal);
                }
                fatal($label, frame, Some(code))
            }
        }
        error_entry!($name, u64, $name::handle);
    };
}

fatal_no_code!(divide_error, "#DE divide error", crate::signal::SIGFPE);
fatal_no_code!(bound_range, "#BR bound range", crate::signal::SIGSEGV);
fatal_no_code!(invalid_opcode, "#UD invalid opcode", crate::signal::SIGILL);
fatal_no_code!(
    device_not_available,
    "#NM device unavailable",
    crate::signal::SIGILL
);
fatal_no_code!(
    x87_floating_point,
    "#MF floating point",
    crate::signal::SIGFPE
);
fatal_no_code!(
    simd_floating_point,
    "#XM SIMD floating point",
    crate::signal::SIGFPE
);
fatal_no_code!(virtualization, "#HV virtualization", crate::signal::SIGSEGV);
fatal_no_code!(
    unhandled_interrupt,
    "unhandled interrupt",
    crate::signal::SIGSEGV
);

pub(super) extern "x86-interrupt" fn external<const VECTOR: u8>(frame: InterruptStackFrame) {
    let user = user_entry(&frame);
    crate::fpu::disable_current();
    crate::arch::apic::dispatch(VECTOR);
    crate::sched::irq_exit();
    if user {
        unsafe {
            let _ = crate::fpu::enable_user();
        }
    }
    user_return(user);
}
fatal_with_code!(invalid_tss, "#TS invalid TSS", crate::signal::SIGSEGV);
fatal_with_code!(
    segment_not_present,
    "#NP segment absent",
    crate::signal::SIGSEGV
);
fatal_with_code!(
    stack_segment_fault,
    "#SS stack segment",
    crate::signal::SIGSEGV
);
fatal_with_code!(
    general_protection,
    "#GP general protection",
    crate::signal::SIGSEGV
);
fatal_with_code!(alignment_check, "#AC alignment", crate::signal::SIGBUS);
fatal_with_code!(
    cp_protection,
    "#CP control protection",
    crate::signal::SIGSEGV
);

pub(super) extern "x86-interrupt" fn debug_trap(frame: InterruptStackFrame) {
    if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
        fatal_user("#DB debug trap", &frame, None, crate::signal::SIGTRAP);
    }
    printk::emergency(format_args!("#DB debug trap frame={frame:#?}"));
}

pub(super) extern "x86-interrupt" fn breakpoint(frame: InterruptStackFrame) {
    if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
        fatal_user("#BP breakpoint", &frame, None, crate::signal::SIGTRAP);
    }
    printk::emergency(format_args!("#BP breakpoint frame={frame:#?}"));
}

pub(super) extern "x86-interrupt" fn overflow(frame: InterruptStackFrame) {
    if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
        fatal_user("#OF overflow", &frame, None, crate::signal::SIGSEGV);
    }
    printk::emergency(format_args!("#OF overflow frame={frame:#?}"));
}

pub(super) extern "x86-interrupt" fn nmi(frame: InterruptStackFrame) {
    printk::emergency(format_args!("NMI frame={frame:#?}"));
}

error_entry!(double_fault, u64, do_double_fault, !);
extern "C" fn do_double_fault(frame: &InterruptStackFrame, code: u64) -> ! {
    // A kernel stack overflow faults on its guard page, and pushing the #PF
    // frame onto the same stack faults again: report CR2 so the overflowing
    // stack can be identified (CR2 just below a stack's base).
    let cr2 = Cr2::read().map(|address| address.as_u64()).unwrap_or(0);
    arch::disable_interrupts();
    printk::emergency(format_args!(
        "#DF double fault (cr2={cr2:#x}, rsp={:#x}; cr2 just below a kernel stack means it overflowed) code={code:#x} frame={frame:#?}",
        frame.stack_pointer.as_u64()
    ));
    loop {
        arch::halt();
    }
}

pub(super) extern "x86-interrupt" fn machine_check(frame: InterruptStackFrame) -> ! {
    fatal("#MC machine check", &frame, None)
}

error_entry!(page_fault, PageFaultErrorCode, do_page_fault);
extern "C" fn do_page_fault(frame: &InterruptStackFrame, code: PageFaultErrorCode) {
    if frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3 {
        // Interrupt entry from user mode does not perform SWAPGS.
        unsafe { core::arch::asm!("swapgs", "lfence", options(nostack)) };
        let address = Cr2::read().map(|address| address.as_u64()).unwrap_or(0);
        // File-backed pages may sleep on filesystem locks, so this path follows
        // the same FPU ownership and interrupt rules as a syscall.
        crate::fpu::disable_current();
        arch::enable_interrupts();
        let handled = crate::sched::current()
            .and_then(|task| task.address_space())
            .is_some_and(|space| {
                crate::user::uaccess::resolve_fault(
                    &space,
                    address,
                    code.contains(PageFaultErrorCode::CAUSED_BY_WRITE),
                    code.contains(PageFaultErrorCode::INSTRUCTION_FETCH),
                )
                .unwrap_or(false)
            });
        arch::disable_interrupts();
        if handled {
            // SAFETY: this task is current and returns to user mode below.
            unsafe {
                let _ = crate::fpu::enable_user();
                core::arch::asm!("swapgs", options(nostack));
            }
            return;
        }
        crate::fpu::disable_current();
        crate::kwarn!(
            "user fault: #PF address={:#x} code={:?} ip={:?}",
            address,
            code,
            frame.instruction_pointer
        );
        crate::user::uaccess::report_fatal_fault(
            address,
            frame.instruction_pointer.as_u64(),
            frame.stack_pointer.as_u64(),
        );
        crate::syscall::set_last_user_exit_code(128 + crate::signal::SIGSEGV as i32);
        crate::signal::force_fatal(crate::signal::SIGSEGV, true);
    }
    arch::disable_interrupts();
    printk::emergency(format_args!(
        "#PF address={:?} code={code:?} frame={frame:#?}",
        Cr2::read()
    ));
    loop {
        arch::halt();
    }
}

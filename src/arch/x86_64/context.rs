/*
 *
 *       src/arch/x86_64/context.rs
 *       x86-64 callee-saved context and aligned first task entry
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Context {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbx: u64,
    rbp: u64,
    rsp: u64,
    fs_base: u64,
    user_gs_base: u64,
}
const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(Context, r15) == 0);
    assert!(offset_of!(Context, r14) == 8);
    assert!(offset_of!(Context, r13) == 16);
    assert!(offset_of!(Context, r12) == 24);
    assert!(offset_of!(Context, rbx) == 32);
    assert!(offset_of!(Context, rbp) == 40);
    assert!(offset_of!(Context, rsp) == 48);
    assert!(offset_of!(Context, fs_base) == 56);
    assert!(offset_of!(Context, user_gs_base) == 64);
};
impl Context {
    pub const fn new() -> Self {
        Self {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            rbx: 0,
            rbp: 0,
            rsp: 0,
            fs_base: 0,
            user_gs_base: 0,
        }
    }
}
/// # Safety
/// Stack must be writable, exclusively owned, and at least 16 bytes long.
pub unsafe fn context_init(ctx: &mut Context, stack_top: usize, entry: usize) {
    let sp = (stack_top & !15) - 16;
    // SAFETY: the caller owns the stack; RET enters with RSP % 16 == 8.
    unsafe {
        (sp as *mut usize).write(entry);
    }
    ctx.rsp = sp as u64;
}
/// # Safety
/// IRQs are masked. Contexts and stacks remain live. The source runqueue
/// stays locked until finish_switch runs on the destination stack.
#[unsafe(naked)]
pub unsafe extern "C" fn switch(_previous: *mut Context, _next: *const Context) {
    core::arch::naked_asm!(
        "mov [rdi], r15",
        "mov [rdi + 8], r14",
        "mov [rdi + 16], r13",
        "mov [rdi + 24], r12",
        "mov [rdi + 32], rbx",
        "mov [rdi + 40], rbp",
        "mov [rdi + 48], rsp",
        // Save/restore FS and parked user GS base using FSGSBASE when available,
        // skipping redundant writes when the outgoing and incoming bases match.
        "cmp byte ptr gs:[{fsgsbase_off}], 0",
        "je .Lsw_msr",
        "rdfsbase rax",
        "mov [rdi + 56], rax",
        "mov rcx, [rsi + 56]",
        "cmp rax, rcx",
        "je .Lsw_fsgs_gs",
        "wrfsbase rcx",
        ".Lsw_fsgs_gs:",
        "swapgs",
        "rdgsbase rax",
        "mov rcx, [rsi + 64]",
        "cmp rax, rcx",
        "je .Lsw_fsgs_gs_done",
        "wrgsbase rcx",
        ".Lsw_fsgs_gs_done:",
        "swapgs",
        "mov [rdi + 64], rax",
        "jmp .Lsw_restore_regs",
        ".Lsw_msr:",
        "mov ecx, 0xc0000100",
        "rdmsr",
        "shl rdx, 32",
        "or rax, rdx",
        "mov [rdi + 56], rax",
        "mov r8, [rsi + 56]",
        "cmp rax, r8",
        "je .Lsw_msr_gs",
        "mov rax, r8",
        "mov rdx, r8",
        "shr rdx, 32",
        "wrmsr",
        ".Lsw_msr_gs:",
        "mov ecx, 0xc0000102",
        "rdmsr",
        "shl rdx, 32",
        "or rax, rdx",
        "mov [rdi + 64], rax",
        "mov r8, [rsi + 64]",
        "cmp rax, r8",
        "je .Lsw_restore_regs",
        "mov rax, r8",
        "mov rdx, r8",
        "shr rdx, 32",
        "wrmsr",
        ".Lsw_restore_regs:",
        "mov r15, [rsi]",
        "mov r14, [rsi + 8]",
        "mov r13, [rsi + 16]",
        "mov r12, [rsi + 24]",
        "mov rbx, [rsi + 32]",
        "mov rbp, [rsi + 40]",
        "mov rsp, [rsi + 48]",
        "ret",
        fsgsbase_off = const core::mem::offset_of!(super::scheduler::CpuLocal, fsgsbase_enabled),
    );
}

#[inline]
pub fn read_fs_base() -> u64 {
    if super::scheduler::fsgsbase_enabled() {
        let val: u64;
        unsafe {
            core::arch::asm!("rdfsbase {}", out(reg) val, options(nomem, nostack, preserves_flags))
        };
        val
    } else {
        let (low, high): (u32, u32);
        unsafe {
            core::arch::asm!("rdmsr", in("ecx") 0xc000_0100u32, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
        }
        (u64::from(high) << 32) | u64::from(low)
    }
}

#[inline]
pub fn write_fs_base(val: u64) {
    if super::scheduler::fsgsbase_enabled() {
        unsafe {
            core::arch::asm!("wrfsbase {}", in(reg) val, options(nomem, nostack, preserves_flags))
        };
    } else {
        unsafe {
            core::arch::asm!(
                "wrmsr",
                in("ecx") 0xc000_0100u32,
                in("eax") val as u32,
                in("edx") (val >> 32) as u32,
                options(nostack, preserves_flags)
            );
        }
    }
}

#[inline]
pub fn read_user_gs_base() -> u64 {
    if super::scheduler::fsgsbase_enabled() {
        let flags = super::cpu::irq_save();
        let val: u64;
        unsafe {
            core::arch::asm!("swapgs", "rdgsbase {}", "swapgs", out(reg) val, options(nomem, nostack, preserves_flags));
        }
        super::cpu::irq_restore(flags);
        val
    } else {
        let (low, high): (u32, u32);
        unsafe {
            core::arch::asm!("rdmsr", in("ecx") 0xc000_0102u32, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
        }
        (u64::from(high) << 32) | u64::from(low)
    }
}

#[inline]
pub fn write_user_gs_base(val: u64) {
    if super::scheduler::fsgsbase_enabled() {
        let flags = super::cpu::irq_save();
        unsafe {
            core::arch::asm!("swapgs", "wrgsbase {}", "swapgs", in(reg) val, options(nomem, nostack, preserves_flags));
        }
        super::cpu::irq_restore(flags);
    } else {
        unsafe {
            core::arch::asm!(
                "wrmsr",
                in("ecx") 0xc000_0102u32,
                in("eax") val as u32,
                in("edx") (val >> 32) as u32,
                options(nostack, preserves_flags)
            );
        }
    }
}

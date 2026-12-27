/*
 *
 *       src/arch/x86_64/signal.rs
 *       Full user register frame shared by all kernel entries
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The trap frame that preserves every user general register. Signal delivery
//! rewrites it so a handler can be entered without a separate kernel-to-user
//! transition, and `rt_sigreturn` can restore it.

/// General registers as pushed by the entry stubs.  The order matches the
/// push sequence in `spacekernel_x86_64_syscall_entry` and `trap_entry!`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GprFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r11: u64,
    pub rcx: u64,
    pub r9: u64,
    pub r8: u64,
    pub r10: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rax: u64,
}

/// Linux `struct pt_regs`: the state every kernel entry from the syscall,
/// interrupt and exception stubs leaves at the top of the kernel stack. IRET
/// state is independent of the general registers so signal return can restore
/// interrupted RCX and R11. In 64-bit mode the CPU always pushes RSP and SS.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TrapFrame {
    pub gpr: GprFrame,
    pub rip: u64,
    pub cs: u64,
    pub flags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl TrapFrame {
    #[inline]
    pub fn from_user(&self) -> bool {
        self.cs & 3 == 3
    }

    /// Whether `sysretq` reproduces this frame (Linux `do_syscall_64`). It
    /// loads RIP from RCX and RFLAGS from R11, faults in ring 0 on a
    /// non-canonical RIP, and cannot restore RF or TF.
    #[inline]
    pub fn sysret_ok(&self) -> bool {
        const RF_TF: u64 = 1 << 16 | 1 << 8;
        self.gpr.rcx == self.rip && self.gpr.r11 == self.flags && self.flags & RF_TF == 0
    }
}

/// Where the caller's frame pointer is, relative to a frame pointer. The
/// return address follows it.
pub const FRAME_LINK: i64 = 0;

/// Interrupt a CPU even if it runs with interrupts off, to stop it.
pub fn send_stop_nmi(cpu: usize) {
    if let Some(id) = crate::boot::cpu_hardware_id(cpu) {
        let _ = super::apic::send_nmi(id as u32);
    }
}

impl TrapFrame {
    /// For the panic report.
    pub fn registers(&self) -> crate::panic::Registers {
        let gpr = &self.gpr;
        let mut out = crate::panic::Registers::new(self.rip, gpr.rbp);
        for (name, value) in [
            ("RIP", self.rip),
            ("RSP", self.rsp),
            ("RAX", gpr.rax),
            ("RBX", gpr.rbx),
            ("RCX", gpr.rcx),
            ("RDX", gpr.rdx),
            ("RSI", gpr.rsi),
            ("RDI", gpr.rdi),
            ("RBP", gpr.rbp),
            ("R8", gpr.r8),
            ("R9", gpr.r9),
            ("R10", gpr.r10),
            ("R11", gpr.r11),
            ("R12", gpr.r12),
            ("R13", gpr.r13),
            ("R14", gpr.r14),
            ("R15", gpr.r15),
            ("FLG", self.flags),
        ] {
            out.push(name, value);
        }
        let (cr2, cr3): (u64, u64);
        // SAFETY: reading control registers in ring 0 has no side effects.
        unsafe {
            core::arch::asm!("mov {}, cr2", "mov {}, cr3", out(reg) cr2, out(reg) cr3,
                options(nomem, nostack, preserves_flags));
        }
        out.push("CR2", cr2);
        out.push("CR3", cr3);
        out
    }
}

/// The registers here, for a panic that no exception raised.
#[inline(always)]
pub fn current_registers() -> crate::panic::Registers {
    let mut frame = TrapFrame::default();
    // SAFETY: stores every register at its place in the frame.
    unsafe {
        core::arch::asm!(
            "mov [rax], r15", "mov [rax + 8], r14", "mov [rax + 16], r13",
            "mov [rax + 24], r12", "mov [rax + 32], rbp", "mov [rax + 40], rbx",
            "mov [rax + 48], r11", "mov [rax + 56], rcx", "mov [rax + 64], r9",
            "mov [rax + 72], r8", "mov [rax + 80], r10", "mov [rax + 88], rdx",
            "mov [rax + 96], rsi", "mov [rax + 104], rdi", "mov [rax + 112], rax",
            "mov [rax + 144], rsp",
            "pushfq", "pop rcx", "mov [rax + 136], rcx",
            "lea rcx, [rip]", "mov [rax + 120], rcx",
            in("rax") &raw mut frame, out("rcx") _,
        );
    }
    frame.registers()
}

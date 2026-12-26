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

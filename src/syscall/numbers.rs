/*
 *
 *       src/syscall/numbers.rs
 *       Architecture-specific Linux system call numbers
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux 64-bit ABI system call numbers for `x86_64` and generic (`aarch64` / `riscv64`).

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
mod asm_generic;
#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub use asm_generic::*;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;

// Linux uses a shared numbering range starting at pidfd_send_signal.
pub const SYS_PIDFD_SEND_SIGNAL: u64 = 424;
pub const SYS_IO_URING_SETUP: u64 = 425;
pub const SYS_IO_URING_ENTER: u64 = 426;
pub const SYS_IO_URING_REGISTER: u64 = 427;
pub const SYS_OPEN_TREE: u64 = 428;
pub const SYS_MOVE_MOUNT: u64 = 429;
pub const SYS_FSOPEN: u64 = 430;
pub const SYS_FSCONFIG: u64 = 431;
pub const SYS_FSMOUNT: u64 = 432;
pub const SYS_FSPICK: u64 = 433;
pub const SYS_PIDFD_OPEN: u64 = 434;
pub const SYS_CLONE3: u64 = 435;
pub const SYS_CLOSE_RANGE: u64 = 436;
pub const SYS_OPENAT2: u64 = 437;
pub const SYS_PIDFD_GETFD: u64 = 438;
pub const SYS_FACCESSAT2: u64 = 439;
pub const SYS_EPOLL_PWAIT2: u64 = 441;
pub const SYS_MOUNT_SETATTR: u64 = 442;
pub const SYS_QUOTACTL_FD: u64 = 443;
pub const SYS_LANDLOCK_CREATE_RULESET: u64 = 444;
pub const SYS_LANDLOCK_ADD_RULE: u64 = 445;
pub const SYS_LANDLOCK_RESTRICT_SELF: u64 = 446;
pub const SYS_FUTEX_WAITV: u64 = 449;
pub const SYS_FCHMODAT2: u64 = 452;
pub const SYS_MSEAL: u64 = 462;
pub const SYS_SETXATTRAT: u64 = 463;
pub const SYS_GETXATTRAT: u64 = 464;
pub const SYS_LISTXATTRAT: u64 = 465;
pub const SYS_REMOVEXATTRAT: u64 = 466;
pub const SYS_OPEN_TREE_ATTR: u64 = 467;

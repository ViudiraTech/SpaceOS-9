/*
 *
 *       src/arch/aarch64/exceptions/mod.rs
 *       EL1 vector installation and CPU-local exception state
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! EL1 vector installation and CPU-local exception state.

mod per_cpu;
mod vector;

pub use per_cpu::{current_kernel_stack, init_bsp, load_cpu, set_kernel_stack};
pub use vector::{FRAME_LINK, TrapFrame, current_registers, send_stop_nmi};

pub(crate) use per_cpu::current_cpu_index;

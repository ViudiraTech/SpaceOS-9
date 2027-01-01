/*
 *
 *       src/arch/x86_64/mod.rs
 *       x86-64 architecture backend interfaces
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

pub(crate) const ELF_MACHINE: u16 = 62;

pub mod apic;
mod context;
mod scheduler;
pub(crate) use scheduler::*;
mod cpu;
pub mod cpuid;
pub mod extable;
pub mod fpu;
mod interrupts;
mod paging;
mod serial;
mod signal;
pub mod syscall;
mod tlb;
pub mod uaccess;

pub use context::{Context, context_init, switch};
#[allow(unused_imports)]
pub use context::{read_fs_base, read_user_gs_base, write_fs_base, write_user_gs_base};
pub use cpu::{
    counter, disable_interrupts, enable_interrupts, halt, irq_restore, irq_save, irqs_enabled,
    system_reset,
};
pub use interrupts::{init_bsp as init_exceptions, load_cpu as load_exceptions};
pub use paging::setup_memory_protection;
#[allow(unused_imports)]
pub use paging::{
    flush_page, flush_spurious_fault, flush_table, globalize_kernel_half, page_root,
    paging_geometry, pte_is_table, pte_kernel, pte_leaf, pte_phys, pte_present, pte_table,
    publish_new_mapping, publish_user_page, set_page_root, sync_instruction_cache,
};
pub use scheduler::set_kernel_stack;
pub use serial::{serial_enable_irq, serial_init, serial_try_read, serial_write};
#[allow(unused_imports)]
pub use signal::{FRAME_LINK, GprFrame, TrapFrame, current_registers, send_stop_nmi};
pub use syscall::enter_user_mode;
pub use tlb::{MmContext, enter_lazy, leave, serve_tlb_requests, tlb_shootdown, user_root_loaded};

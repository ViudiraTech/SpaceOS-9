/*
 *
 *       src/arch/aarch64/paging.rs
 *       AArch64 page-table descriptors, root activation and TLB maintenance
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::arch::asm;

use super::super::paging::KernelProt;

const ADDRESS_MASK: u64 = 0x0000_ffff_ffff_f000;

pub fn paging_geometry() -> super::super::paging::Geometry {
    super::super::paging::Geometry {
        levels: 4,
        virtual_bits: 48,
        physical_bits: crate::cpuid::info()
            .expect("CPU discovery required")
            .physical_bits
            .unwrap_or(32)
            .min(48) as u32,
    }
}

pub fn page_root() -> u64 {
    let root: u64;
    // SAFETY: Limine enters with TTBR1_EL1 configured and readable.
    unsafe { asm!("mrs {}, ttbr1_el1", out(reg) root, options(nomem, nostack)) }
    root & ADDRESS_MASK
}

pub fn set_page_root(root: u64) {
    // SAFETY: caller supplies a valid root copied from the active table.
    unsafe {
        asm!("dsb ishst", "msr ttbr1_el1, {}", "isb", "tlbi vmalle1is", "dsb ish", "isb", in(reg) root, options(nostack))
    }
}

pub fn pte_present(entry: u64) -> bool {
    entry & 1 != 0
}
pub fn pte_is_table(entry: u64, _level: usize) -> bool {
    entry & 3 == 3
}
pub fn pte_phys(entry: u64) -> u64 {
    entry & ADDRESS_MASK
}
pub fn pte_table(physical: u64) -> u64 {
    physical | 0b11
}
pub fn pte_leaf(physical: u64, device: bool) -> u64 {
    // Limine rev 6 fixes Attr0 to Normal WB; Attr2 is configured as Device.
    physical
        | 0b11
        | (1 << 10)
        | (0b11 << 8)
        | (1 << 53)
        | (1 << 54)
        | if device { 2 << 2 } else { 0 }
}

/// Kernel-only Normal WB leaf. UXN stays set, PXN is clear only for executable
/// sections, and AP[2] selects read-only without permitting EL0 access.
pub fn pte_kernel(physical: u64, prot: KernelProt) -> u64 {
    physical
        | 0b11
        | (1 << 10)
        | (0b11 << 8)
        | (1 << 54)
        | if prot.writable() { 0 } else { 1 << 7 }
        | if prot.executable() { 0 } else { 1 << 53 }
}

/// Make freshly written module text visible to instruction fetch: clean data
/// cache to the point of unification, then invalidate the matching I-cache.
pub fn sync_instruction_cache(address: u64, length: usize) {
    if length == 0 {
        return;
    }
    let ctr: u64;
    // SAFETY: CTR_EL0 is readable at EL1 and describes the cache geometry.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
    let dline = 4u64 << ((ctr >> 16) & 0xf);
    let iline = 4u64 << (ctr & 0xf);
    let end = address.saturating_add(length as u64);
    let mut cursor = address & !(dline - 1);
    while cursor < end {
        // SAFETY: the range is mapped Normal memory owned by the module image.
        unsafe { asm!("dc cvau, {}", in(reg) cursor, options(nostack)) };
        cursor += dline;
    }
    // SAFETY: required barrier between data cleaning and instruction invalidation.
    unsafe { asm!("dsb ish", options(nostack)) };
    let mut cursor = address & !(iline - 1);
    while cursor < end {
        // SAFETY: the range is mapped Normal memory owned by the module image.
        unsafe { asm!("ic ivau, {}", in(reg) cursor, options(nostack)) };
        cursor += iline;
    }
    // SAFETY: complete invalidation before the module entry is called.
    unsafe { asm!("dsb ish", "isb", options(nostack)) };
}

pub fn setup_device_memory() {
    let mut mair: u64;
    // SAFETY: Limine rev 6 leaves Attr2 unused, and the caller runs before
    // any kernel device mapping uses that index.
    unsafe {
        asm!("mrs {}, mair_el1", out(reg) mair, options(nomem, nostack));
        mair &= !((0xff << 16) | (0xff << 24));
        mair |= 0x44 << 24;
        asm!("msr mair_el1, {}", "isb", in(reg) mair, options(nostack));
    }
}

pub fn flush_page(virtual_address: u64) {
    let page = virtual_address >> 12;
    // SAFETY: required barriers surround invalidation of the new mapping.
    unsafe {
        asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb", in(reg) page, options(nostack))
    }
}

/// Complete publication of a new descendant table at every cached walk level.
pub fn flush_table(_virtual_address: u64) {
    // SAFETY: EL1 context invalidation, ordered after the parent descriptor.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            options(nostack)
        )
    }
}

/// Identity of a user address space towards the TLBs. No ASIDs are used, so
/// that is just the root for TTBR0_EL1.
pub struct MmContext {
    root: u64,
}

impl MmContext {
    pub fn new(root: u64) -> Self {
        Self { root }
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    /// Make this the current CPU's address space.
    pub fn activate(&self) {
        // SAFETY: the root maps only user addresses; TCR_EL1 gets the same
        // geometry and attributes for TTBR0 as the boot loader set for TTBR1.
        unsafe {
            let mut tcr: u64;
            asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
            let t1sz = (tcr >> 16) & 0x3f;
            tcr &= !(0x3f | (1 << 7) | (0b11 << 8) | (0b11 << 10) | (0b11 << 12) | (0b11 << 14));
            tcr |= t1sz | (0b01 << 8) | (0b01 << 10) | (0b11 << 12);
            asm!(
                "dsb ishst",
                "msr tcr_el1, {tcr}",
                "msr ttbr0_el1, {root}",
                "isb",
                "tlbi vmalle1is",
                "dsb ish",
                "isb",
                tcr = in(reg) tcr,
                root = in(reg) self.root,
                options(nostack)
            );
        }
    }

    /// Make every CPU see page-table changes that removed something from the
    /// given range, or from anywhere if `pages` is zero.
    pub fn flush(&self, address: u64, pages: usize) {
        tlb_shootdown(address, pages);
    }

    /// Make every CPU let go of the page tables, which are about to be freed.
    /// `enter_lazy` never keeps them, so only cached walks are left.
    pub fn retire(&self) {
        let loaded: u64;
        // SAFETY: TTBR0_EL1 is readable at EL1.
        unsafe { asm!("mrs {}, ttbr0_el1", out(reg) loaded, options(nomem, nostack)) };
        if loaded & ADDRESS_MASK == self.root {
            leave();
        }
        tlb_shootdown(0, 0);
    }
}

/// Stop using the user half, for a kernel thread.
pub fn enter_lazy() {
    leave();
}

/// Stop using the user half, because the current task gives it up.
pub fn leave() {
    // SAFETY: a zero root translates nothing.
    unsafe {
        asm!(
            "dsb ishst",
            "msr ttbr0_el1, {zero}",
            "isb",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            zero = in(reg) 0u64,
            options(nostack)
        );
    }
}

/// Make a user leaf just written where nothing was mapped usable; see
/// `publish_new_mapping`.
pub fn publish_user_page(virtual_address: u64) {
    publish_new_mapping(virtual_address, 1);
}

/// Before retrying an access that the page tables allow by now.
pub fn flush_spurious_fault(virtual_address: u64) {
    flush_page(virtual_address);
}

/// Make descriptors just written where nothing was mapped usable on every
/// PE. Descriptors that generate a Translation fault are never cached in a
/// TLB, so completing the stores for the inner-shareable table walkers is
/// enough.
pub fn publish_new_mapping(_virtual_address: u64, _pages: usize) {
    // SAFETY: barriers only.
    unsafe { asm!("dsb ish", "isb", options(nostack)) }
}

pub fn tlb_shootdown(virtual_address: u64, pages: usize) {
    if pages == 0 || pages > 32 {
        flush_table(virtual_address);
    } else {
        for i in 0..pages {
            flush_page(virtual_address + (i as u64) * 4096);
        }
    }
}

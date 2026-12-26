/*
 *
 *       src/arch/x86_64/paging.rs
 *       x86-64 page-table descriptors, root activation and TLB maintenance
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use core::{
    arch::asm,
    sync::atomic::{AtomicBool, Ordering, fence},
};

use super::super::paging::KernelProt;

const ADDRESS_MASK: u64 = 0x000f_ffff_ffff_f000;
/// Leaf bit: the translation is the same in every address space, so it stays
/// in the TLB across CR3 loads and is shared between PCIDs.
const GLOBAL: u64 = 1 << 8;
pub(super) const CR4_PGE: u64 = 1 << 7;
const CR4_PCIDE: u64 = 1 << 17;

/// Whether CR4.PCIDE is set, on this and hence every CPU.
static PCID: AtomicBool = AtomicBool::new(false);

#[inline]
pub(super) fn pcid_enabled() -> bool {
    PCID.load(Ordering::Relaxed)
}

pub fn paging_geometry() -> super::super::paging::Geometry {
    super::super::paging::Geometry {
        levels: 4,
        virtual_bits: 48,
        physical_bits: crate::cpuid::info()
            .expect("CPU discovery required")
            .physical_bits
            .unwrap_or(36)
            .min(52) as u32,
    }
}

pub fn page_root() -> u64 {
    let cr3: u64;
    // SAFETY: kernel privilege allows reading CR3.
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)) }
    cr3 & ADDRESS_MASK
}

/// Load a root during boot, before any address space exists.
pub fn set_page_root(root: u64) {
    // SAFETY: caller supplies an initialized and mapped PML4 frame.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) }
}

pub fn pte_present(entry: u64) -> bool {
    entry & 1 != 0
}
pub fn pte_is_table(entry: u64, level: usize) -> bool {
    pte_present(entry) && (level == 3 || entry & (1 << 7) == 0)
}
pub fn pte_phys(entry: u64) -> u64 {
    entry & ADDRESS_MASK
}
pub fn pte_table(physical: u64) -> u64 {
    physical | 0x003
}
pub fn pte_leaf(physical: u64, device: bool) -> u64 {
    let nx = crate::cpuid::has(crate::cpuid::Feature::Nx);
    physical | GLOBAL | 0x003 | if nx { 1 << 63 } else { 0 } | if device { 0x018 } else { 0 }
}

/// Kernel-only leaf with explicit W^X permissions. Shadow-stack and SMEP/SMAP
/// are not enabled here, so the user bit stays clear for every kernel page.
pub fn pte_kernel(physical: u64, prot: KernelProt) -> u64 {
    let base = physical | GLOBAL | 0x001 | if prot.writable() { 0x002 } else { 0 };
    let nx = crate::cpuid::has(crate::cpuid::Feature::Nx);
    base | if nx && !prot.executable() { 1 << 63 } else { 0 }
}

/// Published instruction bytes are coherent with instruction fetch on x86-64;
/// the compiler fence orders the stores before the indirect call.
pub fn sync_instruction_cache(_address: u64, _length: usize) {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Mark every leaf the boot loader left in the kernel half of `root` global,
/// like those `pte_leaf` and `pte_kernel` make: invalidating a kernel address
/// reaches other PCIDs only through global translations.
pub fn globalize_kernel_half(root: u64) {
    fn walk(table: u64, level: usize, entries: core::ops::Range<usize>) {
        let table = crate::mm::pmm::phys_to_virt(table) as *mut u64;
        for index in entries {
            // SAFETY: a live table of 512 entries; only the boot CPU runs.
            unsafe {
                let entry = table.add(index);
                let value = entry.read_volatile();
                if !pte_present(value) {
                    continue;
                }
                if level > 0 && pte_is_table(value, level) {
                    walk(pte_phys(value), level - 1, 0..512);
                } else {
                    entry.write_volatile(value | GLOBAL);
                }
            }
        }
    }
    walk(root, paging_geometry().levels - 1, 256..512);
}

pub fn setup_memory_protection() {
    if crate::cpuid::has(crate::cpuid::Feature::Nx) {
        let (low, high): (u32, u32);
        // SAFETY: EFER exists in long mode; NXE is set only after CPUID validation.
        unsafe {
            asm!("rdmsr", in("ecx") 0xc000_0080u32, out("eax") low, out("edx") high, options(nomem,nostack));
            asm!("wrmsr", in("ecx") 0xc000_0080u32, in("eax") low | (1 << 11), in("edx") high, options(nostack));
        }
    }
    let has_smep = crate::cpuid::has(crate::cpuid::Feature::Smep);
    let has_smap = crate::cpuid::has(crate::cpuid::Feature::Smap);
    let has_fsgsbase = crate::cpuid::has(crate::cpuid::Feature::Fsgsbase);
    if has_smep || has_smap || has_fsgsbase {
        let mut cr4: u64;
        // SAFETY: CR4 bits 16 (FSGSBASE), 20 (SMEP) and 21 (SMAP) are gated on CPUID.
        unsafe {
            asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
            if has_fsgsbase {
                cr4 |= 1 << 16;
            }
            if has_smep {
                cr4 |= 1 << 20;
            }
            if has_smap {
                cr4 |= 1 << 21;
            }
            asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
        }
        if has_smap {
            super::scheduler::set_smap_enabled(true);
        }
        if has_fsgsbase {
            super::scheduler::set_fsgsbase_enabled(true);
        }
    }
    let has_pge = crate::cpuid::has(crate::cpuid::Feature::Pge);
    // PCIDs save little without global kernel translations.
    let has_pcid = has_pge && crate::cpuid::has(crate::cpuid::Feature::Pcid);
    // SAFETY: both bits are gated on CPUID. CR4.PCIDE requires PCID 0 in CR3,
    // which the boot loader's root has once its low bits are clear.
    unsafe {
        asm!("mov cr3, {}", in(reg) page_root(), options(nostack, preserves_flags));
        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        if has_pge {
            cr4 |= CR4_PGE;
        }
        if has_pcid {
            cr4 |= CR4_PCIDE;
        }
        asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
    }
    if has_pcid {
        PCID.store(true, Ordering::Relaxed);
    }
}

pub fn flush_page(virtual_address: u64) {
    // SAFETY: the caller has completed its page-table write.
    unsafe { asm!("invlpg [{}]", in(reg) virtual_address, options(nostack, preserves_flags)) }
}

/// Make a user leaf just written where nothing was mapped usable. As for
/// `publish_new_mapping`, there is nothing to invalidate.
#[inline]
pub fn publish_user_page(_virtual_address: u64) {
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// Before retrying an access that the page tables allow by now. The page fault
/// itself has dropped the stale translation (Intel SDM 4.10.4.1).
#[inline]
pub fn flush_spurious_fault(_virtual_address: u64) {}

/// INVLPG also invalidates this PCID's paging-structure caches, so it covers
/// publication of a descendant table as well as the selected leaf translation.
pub fn flush_table(virtual_address: u64) {
    flush_page(virtual_address);
}

/// Make leaves just installed where nothing was mapped usable on every CPU.
/// x86 never caches a translation whose P flag is 0 (Intel SDM 4.10.2.3), and
/// paging-structure caches only hold present entries, so no CPU can hold a
/// stale entry for the range: ordering the PTE stores is enough.
pub fn publish_new_mapping(_virtual_address: u64, _pages: usize) {
    fence(Ordering::SeqCst);
}

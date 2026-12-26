/*
 *
 *       src/user/pte.rs
 *       User leaf page-table entries of the supported architectures
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! User leaf page-table entries.
//!
//! The page tables are the only record of which pages are resident, so an entry
//! holds all there is to know about its page. A zero entry maps nothing. One
//! whose permissions allow no access keeps its frame but is not present to the
//! hardware (Linux `_PAGE_PROTNONE`). `OWNED` says that the entry holds a
//! reference to the frame, to be released with it.

use super::address_space::{PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::arch;

/// Software bit: the entry holds a PMM reference.
#[cfg(target_arch = "x86_64")]
const OWNED: u64 = 1 << 9;
#[cfg(target_arch = "aarch64")]
const OWNED: u64 = 1 << 55;
#[cfg(target_arch = "riscv64")]
const OWNED: u64 = 1 << 8;

const PROT_ANY: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;

/// Entry for `physical` with the given access. Never zero.
pub(super) fn new(physical: u64, prot: u32, owned: bool, uncached: bool) -> u64 {
    let entry = hardware(physical, prot & PROT_ANY, uncached);
    if owned { entry | OWNED } else { entry }
}

#[cfg(target_arch = "x86_64")]
fn hardware(physical: u64, prot: u32, uncached: bool) -> u64 {
    // User, and Accessed so that the first use needs no update by the CPU.
    let mut entry = 0x24;
    if uncached {
        entry |= 0x18;
    }
    if prot == 0 {
        // Invert the address, so that a CPU which speculates past the cleared
        // present bit looks up memory that does not exist (L1TF).
        return entry | arch::pte_phys(!physical);
    }
    entry |= physical | 0x01;
    if prot & PROT_WRITE != 0 {
        entry |= 0x42; // Writable and, like Accessed, Dirty.
    }
    if prot & PROT_EXEC == 0 && crate::cpuid::has(crate::cpuid::Feature::Nx) {
        entry |= 1 << 63;
    }
    entry
}

#[cfg(target_arch = "aarch64")]
fn hardware(physical: u64, prot: u32, uncached: bool) -> u64 {
    // AF, inner shareable, AP[1] for EL0, PXN.
    let mut entry = physical | (1 << 10) | (0b11 << 8) | (1 << 6) | (1 << 53);
    if uncached {
        entry |= 3 << 2;
    }
    if prot != 0 {
        entry |= 0b11;
    }
    if prot & PROT_WRITE == 0 {
        entry |= 1 << 7; // AP[2]: read-only.
    }
    if prot & PROT_EXEC == 0 {
        entry |= 1 << 54; // UXN.
    }
    entry
}

#[cfg(target_arch = "riscv64")]
fn hardware(physical: u64, prot: u32, _uncached: bool) -> u64 {
    // U, A, D; platform PMAs decide about caching.
    let mut entry = ((physical >> 12) << 10) | 0xd0;
    if prot != 0 {
        entry |= 1;
    }
    if prot & (PROT_READ | PROT_WRITE) != 0 {
        entry |= 1 << 1; // Writable without readable is reserved.
    }
    if prot & PROT_WRITE != 0 {
        entry |= 1 << 2;
    }
    if prot & PROT_EXEC != 0 {
        entry |= 1 << 3;
    }
    entry
}

/// The same page with other permissions.
pub(super) fn with_prot(entry: u64, prot: u32) -> u64 {
    new(physical(entry), prot, owned(entry), uncached(entry))
}

pub(super) fn physical(entry: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if !arch::pte_present(entry) {
        return arch::pte_phys(!entry);
    }
    arch::pte_phys(entry)
}

pub(super) fn owned(entry: u64) -> bool {
    entry & OWNED != 0
}

/// Whether user mode can write through this entry.
pub(super) fn writable(entry: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    let writable = entry & 2 != 0;
    #[cfg(target_arch = "aarch64")]
    let writable = entry & (1 << 7) == 0;
    #[cfg(target_arch = "riscv64")]
    let writable = entry & (1 << 2) != 0;
    writable && arch::pte_present(entry)
}

/// Whether user mode can execute the page, whose instructions then have to be
/// made visible to instruction fetch. x86 does that by itself.
#[cfg(not(target_arch = "x86_64"))]
pub(super) fn executable(entry: u64) -> bool {
    #[cfg(target_arch = "aarch64")]
    let executable = entry & (1 << 54) == 0;
    #[cfg(target_arch = "riscv64")]
    let executable = entry & (1 << 3) != 0;
    executable && arch::pte_present(entry)
}

fn uncached(entry: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    return entry & 0x18 == 0x18;
    #[cfg(target_arch = "aarch64")]
    return entry & (7 << 2) == 3 << 2;
    #[cfg(target_arch = "riscv64")]
    {
        let _ = entry;
        false
    }
}

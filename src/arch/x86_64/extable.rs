/*
 *       src/arch/x86_64/extable.rs
 *       PC-relative exception table (__ex_table) with O(log n) binary search
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! Linux-style kernel exception table (`__ex_table`).
//!
//! Each 12-byte entry stores PC-relative offsets so the table needs no
//! load-time relocations in a PIE kernel. `init()` materializes and sorts the
//! entries once at boot for lock-free O(log n) lookup inside `#PF` handling.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use x86_64::structures::idt::PageFaultErrorCode;

use super::TrapFrame;

pub const EX_TYPE_UACCESS: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct RawEntry {
    insn_rel: i32,
    fixup_rel: i32,
    ex_type: u32,
}

const _: () = assert!(core::mem::size_of::<RawEntry>() == 12);

#[derive(Clone, Copy)]
struct SortedEntry {
    insn: u64,
    fixup: u64,
    ex_type: u32,
}

unsafe extern "C" {
    static __start___ex_table: RawEntry;
    static __stop___ex_table: RawEntry;
}

static SORTED_PTR: AtomicPtr<SortedEntry> = AtomicPtr::new(core::ptr::null_mut());
static SORTED_LEN: AtomicUsize = AtomicUsize::new(0);
static INIT_LOCK: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

fn raw_entries() -> &'static [RawEntry] {
    let start = &raw const __start___ex_table;
    let stop = &raw const __stop___ex_table;
    if start >= stop {
        return &[];
    }
    let bytes = (stop as usize) - (start as usize);
    let count = bytes / core::mem::size_of::<RawEntry>();
    // SAFETY: linker emits tightly packed 12-byte RawEntry records between the symbols.
    unsafe { core::slice::from_raw_parts(start, count) }
}

fn decode(entry: &RawEntry) -> SortedEntry {
    let base = (entry as *const RawEntry) as u64;
    SortedEntry {
        insn: base.wrapping_add(entry.insn_rel as i64 as u64),
        fixup: base
            .wrapping_add(4)
            .wrapping_add(entry.fixup_rel as i64 as u64),
        ex_type: entry.ex_type,
    }
}

/// Build the boot-time sorted exception table index for O(log n) lookup.
pub fn init() {
    if !SORTED_PTR.load(Ordering::Acquire).is_null() {
        return;
    }
    let _guard = INIT_LOCK.lock();
    if !SORTED_PTR.load(Ordering::Relaxed).is_null() {
        return;
    }
    let raw = raw_entries();
    let mut table = Vec::with_capacity(raw.len());
    for entry in raw {
        table.push(decode(entry));
    }
    table.sort_unstable_by_key(|e| e.insn);
    for pair in table.windows(2) {
        assert_ne!(
            pair[0].insn, pair[1].insn,
            "duplicate __ex_table entry at {:#x}",
            pair[0].insn
        );
    }
    let len = table.len();
    if len == 0 {
        return;
    }
    let leaked = table.leak();
    SORTED_LEN.store(len, Ordering::Relaxed);
    SORTED_PTR.store(leaked.as_mut_ptr(), Ordering::Release);
}

/// Return `(fixup_rip, ex_type)` for a faulting kernel instruction address.
pub fn search_extable(rip: u64) -> Option<(u64, u32)> {
    let ptr = SORTED_PTR.load(Ordering::Acquire);
    if !ptr.is_null() {
        let len = SORTED_LEN.load(Ordering::Relaxed);
        // SAFETY: leaked immutable slice published with Release after sorting.
        let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
        let idx = slice.binary_search_by_key(&rip, |e| e.insn).ok()?;
        let entry = slice[idx];
        return Some((entry.fixup, entry.ex_type));
    }
    for entry in raw_entries() {
        let decoded = decode(entry);
        if decoded.insn == rip {
            return Some((decoded.fixup, decoded.ex_type));
        }
    }
    None
}

/// Recover from a kernel-mode fault other than #PF on a registered
/// instruction, such as #GP for a non-canonical user address.
pub fn fixup_fault(frame: &mut TrapFrame) -> bool {
    match search_extable(frame.rip) {
        Some((fixup, EX_TYPE_UACCESS)) => {
            frame.rip = fixup;
            true
        }
        _ => false,
    }
}

/// Handle a kernel-mode page fault registered in `__ex_table`. Returns `true`
/// when the fault was resolved, so returning retries the instruction with its
/// original RFLAGS (including AC), or was redirected to its fixup stub.
pub fn fixup_page_fault(frame: &mut TrapFrame, address: u64, access: PageFaultErrorCode) -> bool {
    let rip = frame.rip;
    let Some((_, EX_TYPE_UACCESS)) = search_extable(rip) else {
        return false;
    };
    let may_sleep = frame.flags & (1 << 9) != 0;
    if address < crate::user::UserAddressSpace::user_limit()
        && !super::scheduler::pagefault_disabled()
    {
        if may_sleep {
            super::cpu::enable_interrupts();
            let handled = crate::sched::current()
                .and_then(|task| task.address_space())
                .is_some_and(|space| {
                    crate::user::uaccess::resolve_fault(
                        &space,
                        address,
                        access.contains(PageFaultErrorCode::CAUSED_BY_WRITE),
                        false,
                    )
                    .unwrap_or(false)
                });
            super::cpu::disable_interrupts();
            if handled {
                return true;
            }
        } else {
            // The access fails, as in Linux's faulthandler_disabled(), but
            // outside a pagefault_disable section that is a kernel bug.
            crate::kwarn!(
                "bug: user page fault with interrupts masked, rip={rip:#x} address={address:#x}"
            );
        }
    }
    fixup_fault(frame)
}

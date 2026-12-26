/*
 *
 *       src/arch/x86_64/tlb.rs
 *       PCID assignment, lazy address-space switching and TLB shootdown
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! PCID assignment, lazy address-space switching and TLB shootdown, modeled
//! after Linux `arch/x86/mm/tlb.c`.
//!
//! Every address space has a generation that grows with each flush it needs.
//! A CPU keeps the translations of its last few address spaces, each under a
//! PCID of its own, and remembers up to which generation it has flushed them.
//! A flush therefore only interrupts CPUs that run the space right now; the
//! others notice the newer generation when they switch back to it.
//!
//! A kernel thread borrows the page tables of whatever ran before it. While it
//! does, its CPU is lazy: it touches no user address, so it is not interrupted
//! either, except before the borrowed tables are freed.

use super::paging::{self, page_root};
use crate::{
    arch, boot,
    cpuid::{self, Feature},
    smp::{self, MAX_CPUS},
    sync::SpinLock,
};
use core::{
    arch::asm,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering, fence},
};

pub const TLB_IPI_VECTOR: u8 = 0xf2;

/// Address spaces whose translations a CPU keeps (Linux `TLB_NR_DYN_ASIDS`).
const SLOTS: usize = 6;
/// Above this many pages, dropping everything is cheaper than INVLPG for each
/// (Linux `tlb_single_page_flush_ceiling`).
const FLUSH_CEILING: usize = 33;
/// CR3 bit 63: keep the translations tagged with the new PCID.
const CR3_NOFLUSH: u64 = 1 << 63;

/// Identity of a user address space towards the TLBs.
pub struct MmContext {
    /// Never reused, unlike the root frame, so a CPU cannot mistake a new
    /// address space for an old one it still has translations of.
    id: u64,
    root: u64,
    generation: AtomicU64,
}

struct Slot {
    /// Context whose translations carry this slot's PCID; zero for none.
    id: AtomicU64,
    /// Generation they have been flushed to.
    generation: AtomicU64,
}

/// TLB state of one CPU. Only that CPU writes it, with interrupts masked;
/// others read `loaded` and `lazy` to choose whom to interrupt.
#[repr(align(64))]
struct CpuTlb {
    /// Context in CR3, zero for the kernel's own page tables.
    loaded: AtomicU64,
    lazy: AtomicBool,
    slot: AtomicUsize,
    next_slot: AtomicUsize,
    slots: [Slot; SLOTS],
}

static CPUS: [CpuTlb; MAX_CPUS] = [const {
    CpuTlb {
        loaded: AtomicU64::new(0),
        lazy: AtomicBool::new(false),
        slot: AtomicUsize::new(0),
        next_slot: AtomicUsize::new(0),
        slots: [const {
            Slot {
                id: AtomicU64::new(0),
                generation: AtomicU64::new(0),
            }
        }; SLOTS],
    }
}; MAX_CPUS];

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Runs `operation` on this CPU's state with interrupts masked.
fn with_cpu<T>(operation: impl FnOnce(&'static CpuTlb) -> T) -> T {
    let flags = arch::irq_save();
    let result = operation(&CPUS[smp::current_cpu()]);
    arch::irq_restore(flags);
    result
}

fn write_cr3(value: u64) {
    // SAFETY: callers pass a live root with every kernel mapping in it, and
    // PCID bits only where CR4.PCIDE is set.
    unsafe { asm!("mov cr3, {}", in(reg) value, options(nostack, preserves_flags)) }
}

/// Drop this PCID's translations, but not global ones.
fn flush_current() {
    let cr3: u64;
    // SAFETY: rewriting CR3 with bit 63 clear only invalidates.
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)) };
    write_cr3(cr3);
}

/// Drop every translation of every PCID, global ones included.
fn flush_everything() {
    if cpuid::has(Feature::Invpcid) {
        let descriptor = [0u64; 2];
        // SAFETY: type 2 ignores the descriptor's contents.
        unsafe {
            asm!("invpcid {}, [{}]", in(reg) 2u64, in(reg) descriptor.as_ptr(),
                options(nostack, preserves_flags))
        };
        return;
    }
    let flags = arch::irq_save();
    // SAFETY: changing CR4.PGE invalidates the whole TLB; it is restored.
    unsafe {
        let cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        if cr4 & paging::CR4_PGE != 0 {
            asm!("mov cr4, {}", in(reg) cr4 & !paging::CR4_PGE, options(nostack, preserves_flags));
            asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
        } else {
            flush_current();
        }
    }
    arch::irq_restore(flags);
}

impl CpuTlb {
    /// Load `context`, reusing its translations where they are current.
    fn activate(&self, context: &MmContext) {
        let same = self.loaded.load(Ordering::Relaxed) == context.id;
        if same && !self.lazy.load(Ordering::Relaxed) {
            return;
        }
        // Become a target of flushes, then read the generation: a flush that
        // does not see this CPU has raised the generation read here.
        self.loaded.store(context.id, Ordering::SeqCst);
        self.lazy.store(false, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let generation = context.generation.load(Ordering::SeqCst);
        let slot = if same {
            self.slot.load(Ordering::Relaxed)
        } else if !paging::pcid_enabled() {
            0
        } else {
            self.slots
                .iter()
                .position(|slot| slot.id.load(Ordering::Relaxed) == context.id)
                .unwrap_or_else(|| {
                    let next = self.next_slot.load(Ordering::Relaxed);
                    self.next_slot.store((next + 1) % SLOTS, Ordering::Relaxed);
                    next
                })
        };
        let state = &self.slots[slot];
        let current = state.id.load(Ordering::Relaxed) == context.id
            && state.generation.load(Ordering::Relaxed) == generation;
        if same && current {
            return;
        }
        state.id.store(context.id, Ordering::Relaxed);
        state.generation.store(generation, Ordering::Relaxed);
        self.slot.store(slot, Ordering::Relaxed);
        if paging::pcid_enabled() {
            // PCID 0 belongs to the kernel's own page tables.
            let noflush = if current { CR3_NOFLUSH } else { 0 };
            write_cr3(context.root | (slot as u64 + 1) | noflush);
        } else {
            write_cr3(context.root);
        }
    }

    /// Return to the kernel's own page tables.
    fn leave(&self) {
        if self.loaded.load(Ordering::Relaxed) == 0 {
            return;
        }
        let root = crate::mm::vmm::root().expect("kernel page root required");
        // They hold no user mapping, so there is never anything to flush.
        let noflush = if paging::pcid_enabled() {
            CR3_NOFLUSH
        } else {
            0
        };
        write_cr3(root | noflush);
        self.loaded.store(0, Ordering::SeqCst);
        self.lazy.store(false, Ordering::SeqCst);
    }

    /// Catch up with `generation` of the loaded context, for which only the
    /// given pages changed since the one before.
    fn flush(&self, context: &MmContext, generation: u64, address: u64, pages: usize) {
        let state = &self.slots[self.slot.load(Ordering::Relaxed)];
        let done = state.generation.load(Ordering::Relaxed);
        if done >= generation {
            return;
        }
        if pages != 0 && pages <= FLUSH_CEILING && done + 1 == generation {
            for page in 0..pages as u64 {
                paging::flush_page(address + page * 4096);
            }
            state.generation.store(generation, Ordering::Relaxed);
        } else {
            // Read before flushing, to claim no more than the flush covers.
            let latest = context.generation.load(Ordering::SeqCst);
            flush_current();
            state.generation.store(latest, Ordering::Relaxed);
        }
    }
}

impl MmContext {
    pub fn new(root: u64) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            root,
            generation: AtomicU64::new(1),
        }
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    /// Make this the current CPU's address space.
    pub fn activate(&self) {
        with_cpu(|cpu| cpu.activate(self));
    }

    /// Make every CPU see page-table changes that removed something from the
    /// given range, or from anywhere if `pages` is zero.
    pub fn flush(&self, address: u64, pages: usize) {
        // The increment orders the page-table writes before the reads of
        // `loaded` and `lazy`; see `activate` for the other side.
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        fence(Ordering::SeqCst);
        with_cpu(|cpu| {
            if cpu.loaded.load(Ordering::Relaxed) == self.id && !cpu.lazy.load(Ordering::Relaxed) {
                cpu.flush(self, generation, address, pages);
            }
        });
        run_remote(
            |cpu| cpu.loaded.load(Ordering::SeqCst) == self.id && !cpu.lazy.load(Ordering::SeqCst),
            Request {
                context: self,
                generation,
                address,
                pages,
            },
        );
    }

    /// Make every CPU let go of the page tables, which are about to be freed.
    /// No task may use the address space any more.
    pub fn retire(&self) {
        with_cpu(|cpu| {
            if cpu.loaded.load(Ordering::Relaxed) == self.id {
                cpu.leave();
            }
        });
        run_remote(
            |cpu| cpu.loaded.load(Ordering::SeqCst) == self.id,
            Request {
                context: self,
                generation: RETIRE,
                address: 0,
                pages: 0,
            },
        );
    }
}

/// Continue on the loaded page tables without using their user half, for a
/// kernel thread.
pub fn enter_lazy() {
    with_cpu(|cpu| {
        if cpu.loaded.load(Ordering::Relaxed) != 0 {
            cpu.lazy.store(true, Ordering::SeqCst);
        }
    });
}

/// Switch to the kernel's own page tables, because the current task gives up
/// its address space.
pub fn leave() {
    with_cpu(CpuTlb::leave);
}

/// Work for other CPUs. A null context means kernel mappings.
struct Request {
    context: *const MmContext,
    generation: u64,
    address: u64,
    pages: usize,
}
/// `Request::generation` asking to leave the context.
const RETIRE: u64 = u64::MAX;

/// The one request in progress. Published by the bits in `PENDING`, which the
/// targets clear when done; `SENDER` serializes requests.
static SENDER: SpinLock<()> = SpinLock::new(());
static CONTEXT: AtomicPtr<MmContext> = AtomicPtr::new(ptr::null_mut());
static GENERATION: AtomicU64 = AtomicU64::new(0);
static ADDRESS: AtomicU64 = AtomicU64::new(0);
static PAGES: AtomicUsize = AtomicUsize::new(0);
static PENDING: [AtomicU64; MAX_CPUS / 64] = [const { AtomicU64::new(0) }; MAX_CPUS / 64];

/// Do what is asked of this CPU, if anything. Interrupts are masked.
fn serve() {
    let index = smp::current_cpu();
    let (word, bit) = (&PENDING[index / 64], 1u64 << (index % 64));
    if word.load(Ordering::Acquire) & bit == 0 {
        return;
    }
    let context = CONTEXT.load(Ordering::Relaxed);
    let address = ADDRESS.load(Ordering::Relaxed);
    let pages = PAGES.load(Ordering::Relaxed);
    if context.is_null() {
        flush_kernel_local(address, pages);
    } else {
        // SAFETY: the sender keeps the context alive until the bit is clear.
        let context = unsafe { &*context };
        let cpu = &CPUS[index];
        // This CPU may have switched away since the sender looked.
        if cpu.loaded.load(Ordering::Relaxed) == context.id {
            match GENERATION.load(Ordering::Relaxed) {
                RETIRE => cpu.leave(),
                // The generation tells `activate` what is left to do.
                _ if cpu.lazy.load(Ordering::Relaxed) => {}
                generation => cpu.flush(context, generation, address, pages),
            }
        }
    }
    word.fetch_and(!bit, Ordering::Release);
}

/// Do what other CPUs ask of this one. For loops that may wait, with
/// interrupts masked, for a CPU that is itself waiting for this one.
#[inline]
pub fn serve_tlb_requests() {
    if PENDING[0].load(Ordering::Relaxed) == 0
        && PENDING[1..]
            .iter()
            .all(|word| word.load(Ordering::Relaxed) == 0)
    {
        return;
    }
    let flags = arch::irq_save();
    serve();
    arch::irq_restore(flags);
}

pub fn handle_tlb_ipi(_vector: u32) {
    serve();
}

/// Have every other online CPU that `wanted` selects carry out `request`, and
/// wait for them.
fn run_remote(wanted: impl Fn(&CpuTlb) -> bool, request: Request) {
    let targets = |current: usize| {
        let wanted = &wanted;
        (0..boot::cpu_count())
            .filter(move |&cpu| cpu != current && smp::online(cpu) && wanted(&CPUS[cpu]))
    };
    if targets(smp::current_cpu()).next().is_none() {
        return;
    }
    // Callers may have interrupts masked. Whoever holds the lock then waits
    // for this CPU, so serve it while waiting.
    let _guard = loop {
        if let Some(guard) = SENDER.try_lock() {
            break guard;
        }
        serve_tlb_requests();
        core::hint::spin_loop();
    };
    CONTEXT.store(request.context.cast_mut(), Ordering::Relaxed);
    GENERATION.store(request.generation, Ordering::Relaxed);
    ADDRESS.store(request.address, Ordering::Relaxed);
    PAGES.store(request.pages, Ordering::Relaxed);
    for cpu in targets(smp::current_cpu()) {
        let (word, bit) = (&PENDING[cpu / 64], 1u64 << (cpu % 64));
        word.fetch_or(bit, Ordering::AcqRel);
        let id = boot::cpu_hardware_id(cpu).expect("online CPU without APIC ID") as u32;
        // Fails only while the APIC is still busy with an earlier interrupt.
        while super::apic::send_fixed_ipi(id, TLB_IPI_VECTOR).is_err() {
            core::hint::spin_loop();
        }
    }
    let start = crate::time::uptime_micros();
    let mut warned = false;
    while PENDING.iter().any(|word| word.load(Ordering::Acquire) != 0) {
        core::hint::spin_loop();
        // The request must not be abandoned: the caller is about to free what
        // a silent CPU may still be using.
        if !warned && crate::time::uptime_micros().saturating_sub(start) > 1_000_000 {
            warned = true;
            crate::kwarn!(
                "tlb: shootdown {:#x}+{} pages: waiting for CPUs {:x?}",
                request.address,
                request.pages,
                PENDING.each_ref().map(|word| word.load(Ordering::Relaxed)),
            );
        }
    }
}

fn flush_kernel_local(address: u64, pages: usize) {
    if pages == 0 || pages > FLUSH_CEILING {
        flush_everything();
    } else {
        // INVLPG drops global translations whatever PCID they came from.
        for page in 0..pages as u64 {
            paging::flush_page(address + page * 4096);
        }
    }
}

/// Invalidate a range of kernel addresses, or all if `pages` is zero, on every
/// CPU.
pub fn tlb_shootdown(address: u64, pages: usize) {
    fence(Ordering::SeqCst);
    with_cpu(|_| flush_kernel_local(address, pages));
    run_remote(
        |_| true,
        Request {
            context: ptr::null(),
            generation: 0,
            address,
            pages,
        },
    );
}

/// Whether user addresses resolve through `root` on this CPU.
#[inline]
pub fn user_root_loaded(root: u64) -> bool {
    root != 0 && page_root() == root
}

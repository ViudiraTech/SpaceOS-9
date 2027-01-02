/*
 *
 *       src/irq/mod.rs
 *       Architecture independent synchronous interrupt dispatch
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Architecture independent synchronous interrupt dispatch.
//!
//! Controller drivers own routing and acknowledgement. A handler is called with
//! interrupts masked on the current CPU and must not sleep.

use crate::sync::SpinLock;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

pub type Handler = fn(u32);
pub const MAX_IRQS: usize = 1024;
const MAX_SHARED: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqError {
    Invalid,
    InUse,
    NotRegistered,
    Unsupported,
    NoController,
    NoVector,
    Timeout,
    Mapping,
}

/// Lock-free handler table read on every interrupt (Linux `irq_desc` +
/// `irqaction` chain): slot 0 holds either an exclusive handler or the first
/// shared handler, and slots 1..MAX_SHARED hold additional shared handlers
/// (e.g., level-triggered PCI INTx lines). Registration and unregistration are
/// serialized by `REG_LOCK`.
static HANDLERS: [[AtomicPtr<()>; MAX_SHARED]; MAX_IRQS] =
    [const { [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_SHARED] }; MAX_IRQS];
static TOKENS: [[AtomicUsize; MAX_SHARED]; MAX_IRQS] =
    [const { [const { AtomicUsize::new(0) }; MAX_SHARED] }; MAX_IRQS];
static EXCLUSIVE: [AtomicBool; MAX_IRQS] = [const { AtomicBool::new(false) }; MAX_IRQS];
static REG_LOCK: SpinLock<()> = SpinLock::new(());
static COUNTS: [AtomicU64; MAX_IRQS] = [const { AtomicU64::new(0) }; MAX_IRQS];
// Linux softirq vector order. Only count deferred work actually executed.
pub(crate) const TIMER_SOFTIRQ: usize = 1;
pub(crate) const NET_RX_SOFTIRQ: usize = 3;
static SOFTIRQ: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
pub(crate) fn account_softirq(vector: usize) {
    SOFTIRQ[vector].fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn softirq_counts() -> [u64; 10] {
    SOFTIRQ.each_ref().map(|c| c.load(Ordering::Relaxed))
}

static UNHANDLED: AtomicU64 = AtomicU64::new(0);

pub fn register(irq: u32, handler: Handler) -> Result<(), IrqError> {
    let idx = irq as usize;
    if idx >= MAX_IRQS {
        return Err(IrqError::Invalid);
    }
    let _guard = REG_LOCK.lock();
    if HANDLERS[idx]
        .iter()
        .any(|slot| !slot.load(Ordering::Relaxed).is_null())
    {
        return Err(IrqError::InUse);
    }
    EXCLUSIVE[idx].store(true, Ordering::Relaxed);
    TOKENS[idx][0].store(0, Ordering::Relaxed);
    HANDLERS[idx][0].store(handler as *mut (), Ordering::Release);
    Ok(())
}

/// The caller must mask the source and synchronize any in-flight handler first.
pub fn unregister(irq: u32) -> Result<(), IrqError> {
    let idx = irq as usize;
    if idx >= MAX_IRQS {
        return Err(IrqError::Invalid);
    }
    let _guard = REG_LOCK.lock();
    if !EXCLUSIVE[idx].load(Ordering::Relaxed) || HANDLERS[idx][0].load(Ordering::Relaxed).is_null()
    {
        return Err(IrqError::NotRegistered);
    }
    HANDLERS[idx][0].store(core::ptr::null_mut(), Ordering::Release);
    TOKENS[idx][0].store(0, Ordering::Relaxed);
    EXCLUSIVE[idx].store(false, Ordering::Relaxed);
    Ok(())
}

/// Register a shared interrupt handler (Linux `IRQF_SHARED` semantics) keyed by
/// a non-zero `token`. Returns `Ok(true)` when this is the first registrant on
/// `irq` (so the caller should enable/unmask the hardware line), `Ok(false)`
/// when the line was already active for another sharer.
pub fn register_shared(irq: u32, handler: Handler, token: usize) -> Result<bool, IrqError> {
    let idx = irq as usize;
    if idx >= MAX_IRQS || token == 0 {
        return Err(IrqError::Invalid);
    }
    let _guard = REG_LOCK.lock();
    if EXCLUSIVE[idx].load(Ordering::Relaxed) {
        return Err(IrqError::InUse);
    }
    let mut existing = 0usize;
    let mut free_slot = None;
    for slot in 0..MAX_SHARED {
        let ptr = HANDLERS[idx][slot].load(Ordering::Relaxed);
        if !ptr.is_null() {
            if TOKENS[idx][slot].load(Ordering::Relaxed) == token {
                return Err(IrqError::InUse);
            }
            existing += 1;
        } else if free_slot.is_none() {
            free_slot = Some(slot);
        }
    }
    let slot = free_slot.ok_or(IrqError::InUse)?;
    TOKENS[idx][slot].store(token, Ordering::Relaxed);
    HANDLERS[idx][slot].store(handler as *mut (), Ordering::Release);
    Ok(existing == 0)
}

/// Unregister a shared handler previously added with `register_shared`.
/// Returns `Ok(true)` when no handlers remain on `irq` (so the caller may mask
/// the hardware line), `Ok(false)` when other sharers remain active.
pub fn unregister_shared(irq: u32, token: usize) -> Result<bool, IrqError> {
    let idx = irq as usize;
    if idx >= MAX_IRQS || token == 0 {
        return Err(IrqError::Invalid);
    }
    let _guard = REG_LOCK.lock();
    if EXCLUSIVE[idx].load(Ordering::Relaxed) {
        return Err(IrqError::NotRegistered);
    }
    let mut found = None;
    let mut remaining = 0usize;
    for slot in 0..MAX_SHARED {
        if !HANDLERS[idx][slot].load(Ordering::Relaxed).is_null() {
            if TOKENS[idx][slot].load(Ordering::Relaxed) == token {
                found = Some(slot);
            } else {
                remaining += 1;
            }
        }
    }
    let slot = found.ok_or(IrqError::NotRegistered)?;
    HANDLERS[idx][slot].store(core::ptr::null_mut(), Ordering::Release);
    TOKENS[idx][slot].store(0, Ordering::Relaxed);
    Ok(remaining == 0)
}

pub fn dispatch(irq: u32) {
    let _time = crate::sched::irq_enter();
    // Interrupt arrival times feed the entropy pool (Linux
    // add_interrupt_randomness); cheap, lock-free and per-CPU.
    crate::random::add_interrupt_randomness(irq);
    let Some(slots) = HANDLERS.get(irq as usize) else {
        UNHANDLED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let mut invoked = false;
    for slot in slots {
        let raw = slot.load(Ordering::Acquire);
        if raw.is_null() {
            continue;
        }
        if !invoked {
            COUNTS[irq as usize].fetch_add(1, Ordering::Relaxed);
            invoked = true;
        }
        // SAFETY: non-null slots only ever hold a `Handler` stored by `register*`.
        let handler: Handler = unsafe { core::mem::transmute::<*mut (), Handler>(raw) };
        handler(irq);
    }
    if !invoked {
        UNHANDLED.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn count(irq: u32) -> Option<u64> {
    COUNTS.get(irq as usize).map(|n| n.load(Ordering::Relaxed))
}

pub fn unhandled_count() -> u64 {
    UNHANDLED.load(Ordering::Relaxed)
}

/*
 *
 *       src/panic/trace.rs
 *       Kernel stack unwinding by frame pointers
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The kernel and the core library are built with frame pointers, so every
//! function links its caller's frame. The stack may be damaged: each address
//! is checked against the page tables before it is read.

use super::{Registers, Text};
use crate::{arch, mm::vmm};
use core::fmt::Write;

const DEPTH: usize = 24;
/// More than any kernel stack, to end a walk through damaged frames.
const MAX_STACK: u64 = 256 * 1024;

pub struct Trace {
    addresses: [u64; DEPTH],
    count: usize,
}

impl Trace {
    pub const fn new() -> Self {
        Self {
            addresses: [0; DEPTH],
            count: 0,
        }
    }

    fn push(&mut self, address: u64) {
        if let Some(slot) = self.addresses.get_mut(self.count) {
            *slot = address;
            self.count += 1;
        }
    }

    /// The place of the error, then the calls that led there.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.addresses[..self.count].iter().copied()
    }
}

fn read(address: u64) -> Option<u64> {
    if !address.is_multiple_of(8) || !vmm::mapped_lockless(address) {
        return None;
    }
    // SAFETY: the address is aligned, in the kernel half and mapped.
    Some(unsafe { (address as *const u64).read_volatile() })
}

pub(super) fn collect(registers: &Registers, trace: &mut Trace) {
    trace.push(registers.pc);
    let mut frame = registers.fp;
    let start = frame;
    while trace.count < DEPTH {
        // Where the link and the return address are depends on the ABI.
        let link = frame.wrapping_add_signed(arch::FRAME_LINK);
        let Some(next) = read(link) else { return };
        let Some(caller) = read(link + 8) else { return };
        // Not a call: the frame of an interrupt, or damage.
        if !crate::boot::is_kernel_text(caller) {
            return;
        }
        trace.push(caller);
        // Callers are higher up the same stack.
        if next <= frame || next - start > MAX_STACK {
            return;
        }
        frame = next;
    }
}

/// How many of the first entries are the panic machinery itself.
pub(super) fn machinery(trace: &Trace) -> usize {
    trace
        .iter()
        .take_while(|&address| {
            let mut name = Text::<160>::new();
            describe(address, &mut name);
            let name = name.as_str();
            // The deliberate crashes are what their reports are about.
            if name.starts_with("panic::self_test::") {
                return false;
            }
            [
                "panic::",
                "core::panicking::",
                "core::option::",
                "core::result::",
                "__rustc::",
            ]
            .iter()
            .any(|module| name.starts_with(module))
        })
        .count()
}

/// `function+offset`, or the plain address if the symbol is not known.
pub(super) fn describe(address: u64, out: &mut Text<160>) {
    #[cfg(feature = "kallsyms")]
    {
        let mut symbol = Text::<512>::new();
        // A call that never returns can be the last instruction of its
        // function, so look up the byte before the return address.
        if let Some(start) = crate::kallsyms::lookup(address.wrapping_sub(1), &mut symbol) {
            let mut name = Text::<512>::new();
            let _ = write!(name, "{:#}", rustc_demangle::demangle(symbol.as_str()));
            // The name of this crate would only repeat itself.
            let mut rest = name.as_str();
            while let Some(at) = rest.find("spacekernel::") {
                let _ = out.write_str(&rest[..at]);
                rest = &rest[at + "spacekernel::".len()..];
            }
            let _ = write!(out, "{rest}+{:#x}", address.wrapping_sub(start));
            return;
        }
    }
    let _ = write!(out, "{address:#x}");
}

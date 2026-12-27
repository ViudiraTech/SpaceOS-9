/*
 *
 *       src/kallsyms.rs
 *       Build-time generated kernel symbol table exposed through /proc/kallsyms
 *
 *       2026/11/6 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Full kernel symbol table.
//!
//! `tools/gen_kallsyms.py` rewrites the `.spk_kallsyms` section after the
//! kernel is linked.  Names are stored in address order with front-coding
//! (prefix length, suffix) which cuts the Rust-mangled symbol table to roughly
//! half.  Addresses are link-time relative values; the runtime slide reported
//! by Limine is added when a symbol is printed.

use alloc::{string::String, vec::Vec};

const MAGIC: u32 = 0x534b_5053; // "SPKS"
const VERSION: u32 = 2;
/// The build tool stores where every such record is, and stores its whole name.
const MARKER_EVERY: usize = 256;
const HEADER_SIZE: usize = 32;
pub const CAPACITY: usize = 8 * 1024 * 1024;

#[repr(align(16))]
struct Blob([u8; CAPACITY]);

// A non-zero initializer keeps the linker from turning the reserved area into
// NOBITS: objcopy/ELF patching needs file-backed contents.
#[used]
#[unsafe(link_section = ".spk_kallsyms")]
static KALLSYMS: Blob = Blob([0x5a; CAPACITY]);

/// The table that the build wrote into the finished image. The compiler has
/// only seen the placeholder and would fold it into every lookup, so the
/// address goes through a volatile read.
fn blob() -> &'static [u8; CAPACITY] {
    let pointer: *const Blob = &KALLSYMS;
    // SAFETY: reads a local pointer to a static that nothing writes.
    unsafe { &(*(&raw const pointer).read_volatile()).0 }
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

struct Table {
    count: usize,
    payload_end: usize,
}

fn table() -> Option<Table> {
    let bytes = blob();
    if read_u32(bytes, 0)? != MAGIC || read_u32(bytes, 4)? != VERSION {
        return None;
    }
    let count = read_u32(bytes, 8)? as usize;
    let payload = read_u64(bytes, 16)? as usize;
    let payload_end = HEADER_SIZE.checked_add(payload)?;
    if count == 0 || count > 200_000 || payload_end > CAPACITY {
        return None;
    }
    Some(Table { count, payload_end })
}

pub fn available() -> bool {
    table().is_some()
}

fn slide() -> u64 {
    crate::boot::kernel_virtual()
}

/// Append one `address type name` line per symbol.  Module symbols are handled
/// by the module registry, not by this table.
pub fn append(out: &mut String) {
    let Some(table) = table() else {
        return;
    };
    let bytes = blob();
    let base = slide();
    let mut offset = HEADER_SIZE;
    let mut previous: Vec<u8> = Vec::new();
    for _ in 0..table.count {
        let Some(address) = read_u64(bytes, offset) else {
            return;
        };
        let Some(kind) = bytes.get(offset + 8).copied() else {
            return;
        };
        let Some(prefix) = read_u16(bytes, offset + 9) else {
            return;
        };
        let Some(suffix_len) = read_u16(bytes, offset + 11) else {
            return;
        };
        let suffix_start = offset + 13;
        let suffix_end = suffix_start + suffix_len as usize;
        if prefix as usize > previous.len() || suffix_end > table.payload_end {
            return;
        }
        previous.truncate(prefix as usize);
        previous.extend_from_slice(&bytes[suffix_start..suffix_end]);
        let name = core::str::from_utf8(&previous).unwrap_or("?");
        out.push_str(&alloc::format!(
            "{:016x} {} {}\n",
            address.wrapping_add(base),
            kind as char,
            name
        ));
        offset = suffix_end;
    }
}

/// Find the symbol that `address` belongs to: its name goes to `out` and its
/// address is returned. For the panic report, so it does not allocate; a name
/// too long for `out` is cut off.
pub fn lookup<const N: usize>(address: u64, out: &mut crate::panic::Text<N>) -> Option<u64> {
    let table = table()?;
    let bytes = blob();
    let target = address.checked_sub(slide())?;
    let marker = |index: usize| -> Option<usize> {
        Some(read_u32(bytes, table.payload_end + index * 4)? as usize)
    };
    // How many of the marked records are at or below the target.
    let (mut low, mut high) = (0, table.count.div_ceil(MARKER_EVERY));
    while low < high {
        let middle = low.midpoint(high);
        if read_u64(bytes, marker(middle)?)? <= target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let block = low.checked_sub(1)?;
    let records = MARKER_EVERY.min(table.count - block * MARKER_EVERY);
    // The last function at or below the target; records are sorted.
    let mut name = [0u8; 1024];
    let mut found: Option<(u64, usize)> = None;
    let mut found_name = [0u8; 1024];
    let mut offset = marker(block)?;
    for _ in 0..records {
        let start = read_u64(bytes, offset)?;
        if start > target {
            break;
        }
        let kind = *bytes.get(offset + 8)?;
        let prefix = read_u16(bytes, offset + 9)? as usize;
        let suffix = read_u16(bytes, offset + 11)? as usize;
        let end = offset + 13 + suffix;
        if end > table.payload_end {
            return None;
        }
        // Keep what fits, at the place where it belongs.
        let fits = suffix.min(name.len().saturating_sub(prefix));
        if fits != 0 {
            name[prefix..prefix + fits].copy_from_slice(&bytes[offset + 13..][..fits]);
        }
        if matches!(kind, b't' | b'T') {
            let length = (prefix + suffix).min(name.len());
            found_name[..length].copy_from_slice(&name[..length]);
            found = Some((start, length));
        }
        offset = end;
    }
    let (start, length) = found?;
    let _ = core::fmt::Write::write_str(out, core::str::from_utf8(&found_name[..length]).ok()?);
    Some(start.wrapping_add(slide()))
}

/// Whether a symbol is present in the generated table.  Used by boot
/// self-tests to prove that build-time patching ran.
pub fn has_symbol(name: &str) -> bool {
    let Some(table) = table() else {
        return false;
    };
    let bytes = blob();
    let mut offset = HEADER_SIZE;
    let mut previous: Vec<u8> = Vec::new();
    for _ in 0..table.count {
        let Some(prefix) = read_u16(bytes, offset + 9) else {
            return false;
        };
        let Some(suffix_len) = read_u16(bytes, offset + 11) else {
            return false;
        };
        let suffix_start = offset + 13;
        let suffix_end = suffix_start + suffix_len as usize;
        if prefix as usize > previous.len() || suffix_end > table.payload_end {
            return false;
        }
        previous.truncate(prefix as usize);
        previous.extend_from_slice(&bytes[suffix_start..suffix_end]);
        if previous == name.as_bytes() {
            return true;
        }
        offset = suffix_end;
    }
    false
}

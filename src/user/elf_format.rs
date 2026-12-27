/*
 *       src/user/elf_format.rs
 *       Bounds-checked ELF64 parsing and immutable load planning
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! Pure parsing: no pointer casts, allocation of physical pages or mutations.
//! Only headers are read; what segments contain is up to the loader.
use alloc::{string::String, vec, vec::Vec};
pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;
pub const PT_PHDR: u32 = 6;
pub const PT_TLS: u32 = 7;
pub const PT_GNU_RELRO: u32 = 0x6474e552;
/// Where the bytes of an image come from.
pub trait Source {
    fn size(&self) -> u64;
    /// Fill `buffer` from `offset`, or fail if the image ends before that.
    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), &'static str>;
}
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    pub kind: u32,
    pub flags: u32,
    pub offset: u64,
    pub address: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}
/// Whole pages that segments of equal protection cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
    pub prot: u32,
}
pub struct Plan {
    pub entry: u64,
    pub bias: u64,
    /// The program header table as it is in the file.
    pub headers: Vec<u8>,
    pub phnum: u16,
    pub phdr: Option<u64>,
    pub interpreter: Option<String>,
    pub has_dynamic: bool,
    pub segments: Vec<Segment>,
    /// Pages of the image in ascending order, without overlaps.
    pub ranges: Vec<Range>,
    /// Template of the initial TLS block, only for a program without an
    /// interpreter: with one, thread storage is up to `ld.so`.
    pub tls: Option<Segment>,
    pub relro: Option<(u64, u64)>,
}
fn u16_at(d: &[u8], o: usize) -> Result<u16, &'static str> {
    Ok(u16::from_le_bytes(
        d.get(o..o + 2).ok_or("truncated ELF")?.try_into().unwrap(),
    ))
}
fn u32_at(d: &[u8], o: usize) -> Result<u32, &'static str> {
    Ok(u32::from_le_bytes(
        d.get(o..o + 4).ok_or("truncated ELF")?.try_into().unwrap(),
    ))
}
fn u64_at(d: &[u8], o: usize) -> Result<u64, &'static str> {
    Ok(u64::from_le_bytes(
        d.get(o..o + 8).ok_or("truncated ELF")?.try_into().unwrap(),
    ))
}
fn end(a: u64, b: u64) -> Result<u64, &'static str> {
    a.checked_add(b).ok_or("ELF range overflow")
}
fn up(n: u64) -> Result<u64, &'static str> {
    Ok(end(n, 4095)? & !4095)
}
fn fetch(image: &impl Source, offset: u64, length: usize) -> Result<Vec<u8>, &'static str> {
    if end(offset, length as u64)? > image.size() {
        return Err("truncated ELF");
    }
    let mut bytes = vec![0; length];
    image.read(offset, &mut bytes)?;
    Ok(bytes)
}
impl Segment {
    /// `PROT_*` bits of the segment.
    pub fn prot(&self) -> u32 {
        (self.flags & 4) >> 2 | self.flags & 2 | (self.flags & 1) << 2
    }
}
impl Plan {
    /// Lowest and highest address of the image, page aligned.
    pub fn span(&self) -> (u64, u64) {
        match (self.ranges.first(), self.ranges.last()) {
            (Some(first), Some(last)) => (first.start, last.end),
            _ => (0, 0),
        }
    }
    /// Add the pages of a segment. Where it shares its first or last page with
    /// a neighbour, that page needs the permissions of both.
    fn cover(&mut self, start: u64, end: u64, prot: u32) -> Result<(), &'static str> {
        let mut pieces = Vec::new();
        let mut next = start;
        for range in core::mem::take(&mut self.ranges) {
            if range.end <= start || range.start >= end {
                pieces.push(range);
                continue;
            }
            let (low, high) = (range.start.max(start), range.end.min(end));
            for (start, end, prot) in [
                (range.start, low, range.prot),
                (next, low, prot),
                (low, high, range.prot | prot),
                (high, range.end, range.prot),
            ] {
                if start < end {
                    pieces.push(Range { start, end, prot });
                }
            }
            next = high;
        }
        if next < end {
            pieces.push(Range {
                start: next,
                end,
                prot,
            });
        }
        if pieces.iter().any(|range| range.prot & 6 == 6) {
            return Err("writable executable ELF page prohibited");
        }
        pieces.sort_unstable_by_key(|range| range.start);
        self.ranges = pieces;
        Ok(())
    }
}

pub fn parse(
    image: &impl Source,
    machine: u16,
    dynamic_bias: u64,
    user_limit: u64,
) -> Result<Plan, &'static str> {
    let data = &fetch(image, 0, 64)?[..];
    if &data[..4] != b"\x7fELF"
        || data[4..7] != [2, 1, 1]
        || u16_at(data, 18)? != machine
        || u32_at(data, 20)? != 1
        || u16_at(data, 52)? != 64
        || u16_at(data, 54)? != 56
    {
        return Err("invalid ELF64 header or architecture");
    }
    let kind = u16_at(data, 16)?;
    if kind != 2 && kind != 3 {
        return Err("unsupported ELF file type");
    }
    let flags = u32_at(data, 48)?;
    if machine != 243 && flags != 0 || machine == 243 && flags & !0x1f != 0 {
        return Err("unsupported ELF architecture flags");
    }
    let phnum = u16_at(data, 56)?;
    if phnum == 0 || phnum > 1024 {
        return Err("invalid ELF program header count");
    }
    let phoff = u64_at(data, 32)?;
    if phoff < 64 {
        return Err("ELF program headers outside file");
    }
    let headers = fetch(image, phoff, phnum as usize * 56)?;
    let mut raw = Vec::new();
    let mut alignment = 4096;
    for i in 0..phnum as usize {
        let header = &headers[i * 56..][..56];
        let s = Segment {
            kind: u32_at(header, 0)?,
            flags: u32_at(header, 4)?,
            offset: u64_at(header, 8)?,
            address: u64_at(header, 16)?,
            filesz: u64_at(header, 32)?,
            memsz: u64_at(header, 40)?,
            align: u64_at(header, 48)?,
        };
        if end(s.offset, s.filesz)? > image.size() {
            return Err("ELF segment outside file");
        }
        if s.kind == PT_LOAD {
            if s.filesz > s.memsz
                || s.flags & !7 != 0
                || s.align > 1
                    && (!s.align.is_power_of_two()
                        || s.align > 2 * 1024 * 1024
                        || s.address % s.align != s.offset % s.align)
            {
                return Err("invalid ELF segment geometry");
            }
            if s.address % 4096 != s.offset % 4096 {
                return Err("ELF page alignment mismatch");
            }
            alignment = alignment.max(s.align);
        }
        raw.push(s);
    }
    let bias = if kind == 3 {
        dynamic_bias & !(alignment - 1)
    } else {
        0
    };
    let entry = end(u64_at(data, 24)?, bias)?;
    if entry < 4096 || entry >= user_limit {
        return Err("invalid ELF entry");
    }
    let mut plan = Plan {
        entry,
        bias,
        headers,
        phnum,
        phdr: None,
        interpreter: None,
        has_dynamic: false,
        segments: Vec::new(),
        ranges: Vec::new(),
        tls: None,
        relro: None,
    };
    let mut pt_phdr = None;
    let mut dynamic_seg = None;
    let mut tls = Vec::new();
    for mut s in raw {
        s.address = end(s.address, bias)?;
        if s.kind == PT_PHDR {
            if pt_phdr.is_some()
                || s.filesz != phnum as u64 * 56
                || s.memsz != s.filesz
                || s.offset != phoff
            {
                return Err("invalid ELF PT_PHDR");
            }
            pt_phdr = Some(s.address);
        }
        if s.kind == PT_DYNAMIC {
            if dynamic_seg.is_some() || s.filesz > s.memsz || s.filesz % 16 != 0 {
                return Err("invalid ELF PT_DYNAMIC");
            }
            plan.has_dynamic = true;
            dynamic_seg = Some(s);
        }
        if s.kind == PT_INTERP {
            if plan.interpreter.is_some() || s.filesz < 2 || s.filesz > 4096 {
                return Err("invalid ELF interpreter length");
            }
            let bytes = fetch(image, s.offset, s.filesz as usize)?;
            if bytes.last() != Some(&0) || bytes[..bytes.len() - 1].contains(&0) || bytes[0] != b'/'
            {
                return Err("invalid ELF interpreter path");
            }
            plan.interpreter = Some(String::from(
                core::str::from_utf8(&bytes[..bytes.len() - 1])
                    .map_err(|_| "non UTF8 interpreter path")?,
            ));
        }
        if s.kind == 0x6474e551 && s.flags & 1 != 0 {
            return Err("executable ELF stacks prohibited");
        }
        if s.kind == PT_LOAD {
            let high = end(s.address, s.memsz)?;
            if s.address < 4096 || high > user_limit {
                return Err("ELF segment outside user range");
            }
            if s.memsz != 0 {
                if plan.segments.iter().any(|p: &Segment| {
                    p.kind == PT_LOAD
                        && p.memsz != 0
                        && p.address < high
                        && s.address < p.address + p.memsz
                }) {
                    return Err("conflicting ELF segment overlap");
                }
                plan.cover(s.address & !4095, up(high)?, s.prot())?;
                if s.offset <= phoff && phoff + plan.headers.len() as u64 <= s.offset + s.filesz {
                    plan.phdr = Some(s.address + phoff - s.offset);
                }
            }
        }
        if s.kind == PT_TLS {
            tls.push(s);
        }
        // Recorded for diagnostics only; Linux binfmt_elf neither applies
        // nor validates PT_GNU_RELRO, so a quirky one never refuses an exec.
        if s.kind == PT_GNU_RELRO && plan.relro.is_none() {
            plan.relro = s.address.checked_add(s.memsz).map(|high| (s.address, high));
        }
        plan.segments.push(s);
    }
    if let Some(expected_phdr) = pt_phdr {
        if plan.phdr != Some(expected_phdr) {
            return Err("ELF PT_PHDR not covered by PT_LOAD");
        }
    }
    if let Some(d) = dynamic_seg {
        if !plan.segments.iter().any(|s| {
            s.kind == PT_LOAD
                && d.address >= s.address
                && d.address + d.memsz <= s.address + s.memsz
        }) {
            return Err("ELF PT_DYNAMIC outside load image");
        }
        if kind == 3 && plan.interpreter.is_none() {
            let entries = usize::try_from(d.filesz).map_err(|_| "ELF offset overflow")?;
            if entries > 1024 * 1024 {
                return Err("invalid ELF PT_DYNAMIC");
            }
            for entry_bytes in fetch(image, d.offset, entries)?.chunks_exact(16) {
                let tag = u64::from_le_bytes(entry_bytes[..8].try_into().unwrap());
                if tag == 0 {
                    break;
                }
                if tag == 1 {
                    return Err("dynamic ELF requires PT_INTERP");
                }
            }
        }
    }
    if !plan.segments.iter().any(|s| {
        s.kind == PT_LOAD && s.flags & 1 != 0 && entry >= s.address && entry < s.address + s.memsz
    }) {
        return Err("ELF entry outside executable segment");
    }
    // Linux does not look at PT_TLS at all, and neither does this for a program
    // with an interpreter. One without gets its first TLS block from the kernel,
    // which copies `filesz` bytes and clears the rest. Those need not be part of
    // a load segment: `.tbss` takes no room in the image, so a template without
    // initialized data commonly starts just past the end of one.
    if plan.interpreter.is_none() {
        plan.tls = match tls[..] {
            [] => None,
            [t] if t.filesz <= t.memsz
                && t.memsz <= 256 * 1024 * 1024
                && (t.align <= 1 || t.align.is_power_of_two() && t.align <= 2 * 1024 * 1024) =>
            {
                Some(t)
            }
            [_] => return Err("invalid ELF TLS template"),
            _ => return Err("duplicate ELF TLS template"),
        };
    }
    Ok(plan)
}

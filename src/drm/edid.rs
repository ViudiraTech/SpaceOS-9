/*
 *       src/drm/edid.rs
 *       Validated EDID block sequences and connector timings
 *
 *       Copyright (C) ViudiraTech, based on the Apache 2.0 license.
 */

pub mod ddc;
mod timings;

use super::Mode;
use alloc::vec::Vec;

const BLOCK: usize = 128;
pub(crate) const MAX_LEN: usize = BLOCK * 256;
const INTERLACE: u32 = 1 << 4;
const ASPECT: u32 = 0xf << 19;

pub(crate) struct Edid<'a>(&'a [u8]);

impl<'a> Edid<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Option<Self> {
        let base = bytes.first_chunk::<BLOCK>()?;
        if bytes.len() > MAX_LEN || !valid_base(base) {
            return None;
        }
        let extensions = if base[126] == 0 {
            0
        } else {
            extension_count(base, bytes.get(BLOCK..2 * BLOCK)?)
        };
        let len = (extensions + 1) * BLOCK;
        let data = bytes.get(..len)?;
        // Padding after the declared record isn't part of EDID. Don't repair
        // bad blocks or manufacture a shorter record with a new checksum.
        if bytes[len..].iter().any(|&b| b != 0) || data.chunks_exact(BLOCK).any(|b| !block_valid(b))
        {
            return None;
        }
        Some(Self(data))
    }

    pub(crate) fn bytes(&self) -> &'a [u8] {
        self.0
    }

    pub(crate) fn size_mm(&self) -> (u32, u32) {
        match (self.0[21], self.0[22]) {
            (0, _) | (_, 0) => (0, 0), // EDID 1.4 can encode aspect ratio here.
            (w, h) => (u32::from(w) * 10, u32::from(h) * 10),
        }
    }

    pub(crate) fn modes(&self) -> Vec<Mode> {
        let mut modes = Vec::new();
        let base = &self.0[..BLOCK];
        let desc = base[54..126].chunks_exact(18);
        let mut preferred = base[19] >= 4 || base[24] & 2 != 0;
        for d in desc.clone() {
            if let Some(mut m) = detailed(d) {
                m.preferred = preferred;
                preferred = false;
                add(&mut modes, m);
            }
        }
        for ext in self.0[BLOCK..].chunks_exact(BLOCK) {
            match ext[0] {
                2 => {
                    let offset = usize::from(ext[2]);
                    if (4..=127).contains(&offset) {
                        for (i, d) in ext[offset..127].chunks_exact(18).enumerate() {
                            if let Some(mut m) = detailed(d) {
                                m.preferred = i < usize::from(ext[3] & 15);
                                add(&mut modes, m);
                            }
                        }
                        if ext[1] >= 3 {
                            cta(&ext[4..offset], &mut modes);
                        }
                    }
                }
                0x10 if ext[1] == 1 => {
                    for d in ext[5..127].chunks_exact(18).take(usize::from(ext[2])) {
                        if let Some(m) = detailed(d) {
                            add(&mut modes, m);
                        }
                    }
                }
                0x70 => displayid(ext, &mut modes),
                _ => {}
            }
        }
        let range = desc.clone().find(|d| d[..4] == [0, 0, 0, 0xfd]);
        let rb = if base[19] >= 4 {
            range.is_some_and(|d| d[10] == 4 && d[15] & 0x10 != 0)
        } else {
            base[20] & 0x80 != 0
        };
        for d in desc
            .clone()
            .filter(|d| d[..4] == [0, 0, 0, 0xf8] && d[5] == 1)
        {
            for code in d[6..18].chunks_exact(3).filter(|c| *c != [0, 0, 0]) {
                let h = (u32::from(code[0]) | (u32::from(code[1] & 0xf0) << 4)) * 2 + 2;
                let (num, den) =
                    [(4, 3), (16, 9), (16, 10), (15, 9)][usize::from((code[1] >> 2) & 3)];
                for (i, rate) in [60, 85, 75, 60, 50].into_iter().enumerate() {
                    if code[2] & (1 << i) != 0
                        && let Some(m) = cvt(h * num / den, h, rate, i == 0)
                    {
                        add(&mut modes, m);
                    }
                }
            }
        }
        let standards = base[38..54].chunks_exact(2).chain(
            desc.clone()
                .filter(|d| d[..4] == [0, 0, 0, 0xfa])
                .flat_map(|d| d[5..17].chunks_exact(2)),
        );
        for s in standards {
            if matches!(s, [0, 0] | [1, 1] | [0x20, 0x20]) {
                continue;
            }
            let w = (u16::from(s[0]) + 31) * 8;
            let h = match s[1] >> 6 {
                0 if base[19] < 3 => w,
                0 => w * 10 / 16,
                1 => w * 3 / 4,
                2 => w * 4 / 5,
                _ => w * 9 / 16,
            };
            let rate = u32::from(s[1] & 63) + 60;
            if modes
                .iter()
                .any(|m| (m.hdisplay, m.vdisplay, m.vrefresh) == (w, h, rate))
            {
                continue;
            }
            let candidate = rb
                .then(|| dmt(w, h, rate, true))
                .flatten()
                .or_else(|| dmt(w, h, rate, false))
                .or_else(|| {
                    let formula = range.map(|d| d[10]);
                    match formula {
                        Some(0 | 2) => gtf(w, h, rate, range.filter(|d| d[10] == 2)),
                        Some(4) => cvt(w.into(), h.into(), rate, false),
                        _ if base[19] >= 4 => cvt(w.into(), h.into(), rate, false),
                        _ if base[19] >= 2 => gtf(w, h, rate, None),
                        _ => None,
                    }
                });
            if let Some(m) = candidate {
                add(&mut modes, m);
            }
        }
        let established =
            u32::from(base[35]) | (u32::from(base[36]) << 8) | (u32::from(base[37] & 0x80) << 9);
        for (i, timing) in timings::ESTABLISHED.into_iter().enumerate() {
            if established & (1 << i) != 0 {
                add(&mut modes, modeline(timing).unwrap());
            }
        }
        for d in desc.filter(|d| d[..4] == [0, 0, 0, 0xf7]) {
            for (i, (w, h, rate, rb)) in timings::ESTABLISHED_III.into_iter().enumerate() {
                if d[6 + i / 8] & (128 >> (i % 8)) != 0
                    && let Some(m) = dmt(w, h, rate, rb)
                {
                    add(&mut modes, m);
                }
            }
        }
        modes.sort_by_key(|m| {
            (
                !m.preferred,
                core::cmp::Reverse(u32::from(m.hdisplay) * u32::from(m.vdisplay)),
                core::cmp::Reverse(m.vrefresh),
            )
        });
        modes
    }
}

fn valid_base(base: &[u8; BLOCK]) -> bool {
    base[..8] == [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] && base[18] == 1
}

fn block_valid(block: &[u8]) -> bool {
    checksum(block) && block.iter().any(|&b| b != 0)
}

fn extension_count(base: &[u8; BLOCK], first: &[u8]) -> usize {
    let declared = usize::from(base[126]);
    // HDMI Forum EEODB, the first data block of the first CTA extension.
    let end = usize::from(first[2]);
    let len = usize::from(first[4] & 31);
    if declared != 0
        && first[0] == 2
        && first[1] >= 3
        && (7..=127).contains(&end)
        && first[4] >> 5 == 7
        && len >= 2
        && 5 + len <= end
        && first[5] == 0x78
    {
        return declared.max(usize::from(first[6]));
    }
    declared
}

fn checksum(data: &[u8]) -> bool {
    data.iter().copied().fold(0u8, u8::wrapping_add) == 0
}

fn modeline(t: timings::Timing) -> Option<Mode> {
    let [clock, w, hs, he, ht, h, vs, ve, vt, flags] = t;
    if clock == 0
        || w == 0
        || h == 0
        || !(w <= hs && hs < he && he <= ht)
        || !(h <= vs && vs < ve && ve <= vt)
        || ht > u16::MAX as u32
        || vt > u16::MAX as u32
    {
        return None;
    }
    let total = u64::from(ht) * u64::from(vt);
    let hz = u64::from(clock) * 1000 * if flags & INTERLACE != 0 { 2 } else { 1 };
    Some(Mode {
        clock_khz: clock,
        hdisplay: w as u16,
        hsync_start: hs as u16,
        hsync_end: he as u16,
        htotal: ht as u16,
        vdisplay: h as u16,
        vsync_start: vs as u16,
        vsync_end: ve as u16,
        vtotal: vt as u16,
        vrefresh: ((hz + total / 2) / total) as u32,
        flags,
        preferred: false,
    })
}

fn add(modes: &mut Vec<Mode>, mode: Mode) {
    if let Some(old) = modes.iter_mut().find(|m| {
        if (m.flags & ASPECT) != 0 && (mode.flags & ASPECT) != 0 && m.flags != mode.flags {
            return false;
        }
        Mode {
            flags: m.flags & !ASPECT,
            ..**m
        }
        .same_timing(&Mode {
            flags: mode.flags & !ASPECT,
            ..mode
        })
    }) {
        old.preferred |= mode.preferred;
        old.flags |= mode.flags & ASPECT;
    } else {
        modes.push(mode);
    }
}

fn detailed(d: &[u8]) -> Option<Mode> {
    let clock = u32::from(u16::from_le_bytes([d[0], d[1]])) * 10;
    if clock == 0 || d[17] & 0x60 != 0 {
        return None; // No KMS stereo support.
    }
    let word = |lo: u8, hi: u8| u32::from(lo) | (u32::from(hi) << 8);
    let w = word(d[2], d[4] >> 4);
    let mut h = word(d[5], d[7] >> 4);
    let ht = w + word(d[3], d[4] & 15);
    let mut vt = h + word(d[6], d[7] & 15);
    let hs = w + word(d[8], 0) + u32::from(d[11] & 0xc0) * 4;
    let he = hs + word(d[9], 0) + u32::from(d[11] & 0x30) * 16;
    let mut vs = h + u32::from(d[10] >> 4) + u32::from(d[11] & 0x0c) * 4;
    let mut ve = vs + u32::from(d[10] & 15) + u32::from(d[11] & 3) * 16;
    let mut flags = match (d[17] >> 3) & 3 {
        3 => sync_flags(d[17] & 2 != 0, d[17] & 4 != 0),
        2 => (1 << 6) | if d[17] & 2 != 0 { 1 << 7 } else { 1 << 8 },
        _ => 1 << 6,
    };
    if d[17] & 0x80 != 0 {
        flags |= INTERLACE;
        if matches!((w, h), (1920, 540) | (720 | 1440 | 2880, 240 | 288)) {
            h *= 2;
            vs *= 2;
            ve *= 2;
            vt = (vt * 2) | 1;
        }
    }
    modeline([clock, w, hs, he, ht, h, vs, ve, vt, flags])
}

fn sync_flags(h: bool, v: bool) -> u32 {
    (if h { 1 } else { 2 }) | (if v { 4 } else { 8 })
}

fn vic(code: u8) -> Option<Mode> {
    let timing = match code {
        1..=127 => timings::CTA_1[usize::from(code - 1)],
        193..=219 => timings::CTA_193[usize::from(code - 193)],
        _ => return None,
    };
    modeline(timing)
}

fn add_cta_mode(modes: &mut Vec<Mode>, m: Mode) {
    add(modes, m);
    // CTA timings at a multiple of 6 Hz also have the 1000/1001 variant.
    if m.vrefresh % 6 == 0 {
        let (num, den) = if matches!(m.vdisplay, 240 | 480) {
            (1001, 1000)
        } else {
            (1000, 1001)
        };
        let clock = (m.clock_khz * num + den / 2) / den;
        add(
            modes,
            Mode {
                clock_khz: clock,
                preferred: false,
                ..m
            },
        );
    }
}

fn cta(mut data: &[u8], modes: &mut Vec<Mode>) {
    while let Some((&header, rest)) = data.split_first() {
        let Some((body, next)) = rest.split_at_checked(usize::from(header & 31)) else {
            break;
        };
        data = next;
        match header >> 5 {
            2 => {
                for &code in body {
                    let native = (129..=192).contains(&code);
                    if let Some(mut m) = vic(if native { code & 127 } else { code }) {
                        m.preferred = native;
                        add_cta_mode(modes, m);
                    }
                }
            }
            3 if body.starts_with(&[3, 12, 0]) && body.len() >= 8 && body[7] & 0x20 != 0 => {
                let latency = if body[7] & 0x80 == 0 {
                    0
                } else if body[7] & 0x40 == 0 {
                    2
                } else {
                    4
                };
                if let Some(&length) = body.get(9 + latency) {
                    for &code in body[10 + latency..].iter().take(usize::from(length >> 5)) {
                        if (1..=4).contains(&code) {
                            add_cta_mode(
                                modes,
                                modeline(timings::HDMI_VIC[usize::from(code - 1)]).unwrap(),
                            );
                        }
                    }
                }
            }
            // YCbCr 4:2:0-only and stereo capabilities remain in the raw
            // blob; these modes aren't supported by our RGB KMS pipeline.
            _ => {}
        }
    }
}

fn displayid(ext: &[u8], modes: &mut Vec<Mode>) {
    let end = 5 + usize::from(ext[2]);
    if end >= 127 || !checksum(&ext[1..=end]) {
        return;
    }
    let mut rest = &ext[5..end];
    while let Some(&[tag, _, len]) = rest.first_chunk::<3>() {
        let Some((body, next)) = rest[3..].split_at_checked(usize::from(len)) else {
            break;
        };
        rest = next;
        match (ext[1] >> 4, tag) {
            (1, 3) | (2, 0x22) if body.len() % 20 == 0 => {
                for d in body.chunks_exact(20) {
                    let le = |i: usize, high: u8| {
                        1 + u32::from(u16::from_le_bytes([d[i], d[i + 1] & high]))
                    };
                    let clock = (1 + u32::from_le_bytes([d[0], d[1], d[2], 0]))
                        * if tag == 3 { 10 } else { 1 };
                    let (w, h) = (le(4, 255), le(12, 255));
                    let (hs, vs) = (w + le(8, 127), h + le(16, 127));
                    let flags = sync_flags(d[9] & 128 != 0, d[17] & 128 != 0);
                    if let Some(mut m) = modeline([
                        clock,
                        w,
                        hs,
                        hs + le(10, 255),
                        w + le(6, 255),
                        h,
                        vs,
                        vs + le(18, 255),
                        h + le(14, 255),
                        flags,
                    ]) {
                        m.preferred = d[3] & 128 != 0;
                        add(modes, m);
                    }
                }
            }
            (_, 0x81) => cta(body, modes),
            _ => {}
        }
    }
}

fn dmt(w: u16, h: u16, rate: u32, reduced: bool) -> Option<Mode> {
    timings::DMT.into_iter().filter_map(modeline).find(|m| {
        let rb = m.htotal - m.hdisplay == 160
            && m.hsync_end - m.hdisplay == 80
            && m.hsync_end - m.hsync_start == 32
            && m.vsync_start - m.vdisplay == 3;
        (m.hdisplay, m.vdisplay, m.vrefresh, rb) == (w, h, rate, reduced)
    })
}

/// VESA DMT modes, independent of EDID, for a connected virtual output that
/// could not supply usable timings.
pub(super) fn virtual_fallback(w: u32, h: u32) -> Vec<Mode> {
    let mut modes: Vec<_> = timings::DMT
        .into_iter()
        .filter_map(modeline)
        .filter(|m| {
            m.hdisplay <= 8192 && m.vdisplay <= 8192 && m.vrefresh <= 61 && m.flags & INTERLACE == 0
        })
        .collect();
    if let Some(m) = modes
        .iter_mut()
        .find(|m| u32::from(m.hdisplay) == w && u32::from(m.vdisplay) == h && m.vrefresh == 60)
    {
        m.preferred = true;
    } else if let Some(mut mode) = cvt(w, h, 60, false) {
        mode.preferred = true;
        add(&mut modes, mode);
    } else if let Some(m) = modes
        .iter_mut()
        .find(|m| m.hdisplay == 1024 && m.vdisplay == 768 && m.vrefresh == 60)
    {
        m.preferred = true;
    }
    modes.sort_by_key(|m| !m.preferred);
    modes
}

// Progressive, marginless CVT 1.1 as used by Linux's virtio-gpu fallback.
fn cvt(w: u32, h: u32, rate: u32, reduced: bool) -> Option<Mode> {
    if !(8..=8192).contains(&w) || !(1..=8192).contains(&h) || !(1..=250).contains(&rate) {
        return None;
    }
    let width = w & !7;
    let v_sync = match () {
        _ if h % 3 == 0 && h * 4 / 3 == w => 4,
        _ if h % 9 == 0 && h * 16 / 9 == w => 5,
        _ if h % 10 == 0 && h * 16 / 10 == w => 6,
        _ if (h % 4 == 0 && h * 5 / 4 == w) || (h % 9 == 0 && h * 15 / 9 == w) => 7,
        _ => 10,
    };
    let period = if reduced {
        (1_000_000_000 - 460_000 * rate) / (h * rate)
    } else {
        (1_000_000_000 - 550_000 * rate) / ((h + 3) * rate)
    };
    let (ht, hs, he, vt, flags) = if reduced {
        (
            width + 160,
            width + 48,
            width + 80,
            h + (460_000 / period + 1).max(v_sync + 9),
            1 | 8,
        )
    } else {
        let duty = 30_000u32.saturating_sub(300 * period / 1000).max(20_000);
        let blank = (width * duty / (100_000 - duty)) & !15;
        let ht = width + blank;
        let he = width + blank / 2;
        let hs = he.checked_sub(ht * 8 / 100)?;
        (
            ht,
            hs + 8 - hs % 8,
            he,
            h + 3 + (550_000 / period + 1).max(v_sync + 3),
            2 | 4,
        )
    };
    let clock = u64::from(ht) * 1_000_000 / u64::from(period);
    modeline([
        (clock / 250 * 250) as u32,
        width,
        hs,
        he,
        ht,
        h,
        h + 3,
        h + 3 + v_sync,
        vt,
        flags,
    ])
}

// Progressive, marginless VESA GTF; optional secondary curve from EDID.
fn gtf(w: u16, h: u16, rate: u32, range: Option<&[u8]>) -> Option<Mode> {
    let (w, h, rate) = (i64::from(w), i64::from(h), i64::from(rate));
    let w = (w + 4) / 8 * 8;
    let hfreq = (h + 1) * rate * 1_000_000 / (1_000_000 - 550 * rate);
    let sync_back = (550 * hfreq + 500_000) / 1_000_000;
    let total_v = h + 1 + sync_back;
    let (m, c, k, j, flags) = match range {
        Some(d) if hfreq >= i64::from(d[12]) * 2000 && d[16] != 0 => (
            i64::from(u16::from_le_bytes([d[14], d[15]])),
            i64::from(d[13]),
            i64::from(d[16]),
            i64::from(d[17]),
            1 | 8,
        ),
        _ => (600, 80, 128, 40, 2 | 4),
    };
    let c_prime = (c - j) * k * 500 / 256 + j * 500;
    let m_prime = m * k / 256;
    let duty = c_prime - m_prime * 1_000_000 / hfreq;
    if !(1..100_000).contains(&duty) {
        return None;
    }
    let blank = (w * duty / (100_000 - duty) + 8) / 16 * 16;
    let total_h = w + blank;
    let sync = (total_h * 8 / 100 + 4) / 8 * 8;
    let end = w + blank / 2;
    modeline([
        (total_h * hfreq / 1000) as u32,
        w as u32,
        (end - sync) as u32,
        end as u32,
        total_h as u32,
        h as u32,
        (h + 1) as u32,
        (h + 4) as u32,
        total_v as u32,
        flags,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal(block: &mut [u8]) {
        block[127] = 0u8.wrapping_sub(block[..127].iter().copied().fold(0u8, u8::wrapping_add));
    }

    #[test]
    fn validates_and_retains_unknown_extensions() {
        let mut bytes = [0; 3 * BLOCK];
        bytes[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        bytes[18..23].copy_from_slice(&[1, 4, 0x80, 52, 29]);
        bytes[126] = 1;
        bytes[128..136].copy_from_slice(&[2, 3, 9, 0, 0xe2, 0x78, 2, 0x41]);
        bytes[136] = 0x90; // native CTA VIC 16
        bytes[256] = 0xab;
        for block in bytes.chunks_exact_mut(BLOCK) {
            seal(block);
        }
        let edid = Edid::new(&bytes).unwrap();
        assert_eq!(edid.bytes(), &bytes);
        assert_eq!(edid.size_mm(), (520, 290));
        let mode = edid.modes()[0];
        assert_eq!(
            (
                mode.hdisplay,
                mode.vdisplay,
                mode.clock_khz,
                mode.flags & 15,
                mode.preferred
            ),
            (1920, 1080, 148_500, 5, true)
        );
        assert!(Edid::new(&bytes[..256]).is_none());
        bytes[280] ^= 1;
        assert!(Edid::new(&bytes).is_none());
    }

    #[test]
    fn checks_standard_table_and_cvt() {
        for t in timings::DMT
            .into_iter()
            .chain(timings::CTA_1)
            .chain(timings::CTA_193)
            .chain(timings::ESTABLISHED)
        {
            assert!(modeline(t).is_some(), "{t:?}");
        }
        let m = cvt(1920, 1080, 60, true).unwrap();
        assert_eq!((m.clock_khz, m.htotal, m.vtotal), (138_500, 2080, 1111));
    }
}

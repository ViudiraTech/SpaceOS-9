/*
 *
 *       src/panic/qr.rs
 *       QR code encoder for the panic screen
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! QR codes (ISO/IEC 18004) in byte mode, at the lowest level of error
//! correction and up to version 20. Like Linux `drm_panic_qr.rs` it must not
//! allocate, so everything lives in one `Code`, which is meant to be static.

const MAX_VERSION: usize = 20;
/// Modules on a side of the largest code.
const MAX_SIZE: usize = 17 + 4 * MAX_VERSION;
/// Codewords of the largest code.
const MAX_CODEWORDS: usize = 1085;
/// Most bytes of text that fit.
pub const CAPACITY: usize = 858;

/// For each version at level L: all codewords, error correction codewords in
/// a block, blocks. What remains is data, spread evenly over the blocks with
/// the longer ones last.
const VERSIONS: [(usize, usize, usize); MAX_VERSION] = [
    (26, 7, 1),
    (44, 10, 1),
    (70, 15, 1),
    (100, 20, 1),
    (134, 26, 1),
    (172, 18, 2),
    (196, 20, 2),
    (242, 24, 2),
    (292, 30, 2),
    (346, 18, 4),
    (404, 20, 4),
    (466, 24, 4),
    (532, 26, 4),
    (581, 30, 4),
    (655, 22, 6),
    (733, 24, 6),
    (815, 28, 6),
    (901, 30, 6),
    (991, 28, 7),
    (1085, 28, 8),
];

/// Multiply in GF(256) modulo x^8 + x^4 + x^3 + x^2 + 1.
const fn multiply(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = (a << 1) ^ (if a & 0x80 != 0 { 0x1d } else { 0 });
        b >>= 1;
    }
    product
}

/// Remainder of `value << bits` by a generator polynomial of degree `bits`.
fn remainder(value: u32, generator: u32, bits: u32) -> u32 {
    let mut rest = value << bits;
    for shift in (0..32 - bits).rev() {
        if rest >> (shift + bits) & 1 != 0 {
            rest ^= generator << shift;
        }
    }
    rest
}

pub struct Code {
    size: usize,
    dark: [[bool; MAX_SIZE]; MAX_SIZE],
    /// Modules of the function patterns, which hold no data.
    fixed: [[bool; MAX_SIZE]; MAX_SIZE],
    data: [u8; MAX_CODEWORDS],
    codewords: [u8; MAX_CODEWORDS],
}

impl Code {
    pub const fn new() -> Self {
        Self {
            size: 0,
            dark: [[false; MAX_SIZE]; MAX_SIZE],
            fixed: [[false; MAX_SIZE]; MAX_SIZE],
            data: [0; MAX_CODEWORDS],
            codewords: [0; MAX_CODEWORDS],
        }
    }

    /// Modules on a side, without the quiet zone.
    pub fn size(&self) -> usize {
        self.size
    }

    pub fn dark(&self, x: usize, y: usize) -> bool {
        self.dark[y][x]
    }

    /// Encode `text` in the smallest version that holds it.
    pub fn encode(&mut self, text: &[u8]) -> bool {
        // Four bits of mode, the length in one byte or from version 10 in two,
        // and four bits to end it.
        let fitting = (0..MAX_VERSION).find(|&index| {
            let (total, check, blocks) = VERSIONS[index];
            total - check * blocks >= text.len() + if index < 9 { 2 } else { 3 }
        });
        let Some(index) = fitting else {
            return false;
        };
        let version = index + 1;
        self.size = 17 + 4 * version;
        self.dark = [[false; MAX_SIZE]; MAX_SIZE];
        self.fixed = [[false; MAX_SIZE]; MAX_SIZE];
        self.fill_data(version, text);
        self.interleave(version);
        self.draw_patterns(version);
        self.draw_codewords(VERSIONS[index].0);
        true
    }

    fn fill_data(&mut self, version: usize, text: &[u8]) {
        let (total, check, blocks) = VERSIONS[version - 1];
        let capacity = total - check * blocks;
        self.data = [0; MAX_CODEWORDS];
        let mut position = 0;
        let mut put = |value: u32, bits: usize| {
            for bit in (0..bits).rev() {
                if value >> bit & 1 != 0 {
                    self.data[position / 8] |= 0x80 >> (position % 8);
                }
                position += 1;
            }
        };
        put(0b0100, 4);
        put(text.len() as u32, if version < 10 { 8 } else { 16 });
        for &byte in text {
            put(byte.into(), 8);
        }
        // The terminator and the padding of its byte are zero already.
        let used = (position + 4).div_ceil(8);
        for (index, byte) in self.data[used.min(capacity)..capacity]
            .iter_mut()
            .enumerate()
        {
            *byte = if index % 2 == 0 { 0xec } else { 0x11 };
        }
    }

    /// Add error correction to each block and interleave them.
    fn interleave(&mut self, version: usize) {
        let (total, check, blocks) = VERSIONS[version - 1];
        let capacity = total - check * blocks;
        let short = capacity / blocks;
        let first_long = blocks - capacity % blocks;
        // Coefficients of the product of (x - 2^i), without the leading 1.
        let mut generator = [0u8; 30];
        generator[check - 1] = 1;
        let mut root = 1;
        for _ in 0..check {
            for index in 0..check {
                let next = generator.get(index + 1).copied().unwrap_or(0);
                let next = if index + 1 < check { next } else { 0 };
                generator[index] = multiply(generator[index], root) ^ next;
            }
            root = multiply(root, 2);
        }
        let mut start = 0;
        for block in 0..blocks {
            let length = short + usize::from(block >= first_long);
            let mut rest = [0u8; 30];
            for (index, &byte) in self.data[start..start + length].iter().enumerate() {
                // The extra byte of long blocks comes after all short ones.
                let at = if index < short {
                    index * blocks + block
                } else {
                    short * blocks + block - first_long
                };
                self.codewords[at] = byte;
                let factor = byte ^ rest[0];
                for index in 0..check {
                    let next = if index + 1 < check {
                        rest[index + 1]
                    } else {
                        0
                    };
                    rest[index] = next ^ multiply(generator[index], factor);
                }
            }
            for (index, &byte) in rest[..check].iter().enumerate() {
                self.codewords[capacity + index * blocks + block] = byte;
            }
            start += length;
        }
    }

    fn set(&mut self, x: usize, y: usize, dark: bool) {
        self.dark[y][x] = dark;
        self.fixed[y][x] = true;
    }

    fn draw_patterns(&mut self, version: usize) {
        let size = self.size;
        for index in 0..size {
            self.set(6, index, index % 2 == 0);
            self.set(index, 6, index % 2 == 0);
        }
        // Finders with their separators.
        for (left, top) in [(0, 0), (size - 7, 0), (0, size - 7)] {
            for y in top.saturating_sub(1)..(top + 8).min(size) {
                for x in left.saturating_sub(1)..(left + 8).min(size) {
                    let ring = (x + 1).abs_diff(left + 4).max((y + 1).abs_diff(top + 4));
                    self.set(x, y, ring != 2 && ring != 4);
                }
            }
        }
        // Alignment patterns, except where a finder is.
        if version > 1 {
            let count = version / 7 + 2;
            let step = (version * 8 + count * 3 + 5) / (count * 4 - 4) * 2;
            let center = |index: usize| match index {
                0 => 6,
                _ => size - 7 - (count - 1 - index) * step,
            };
            for row in 0..count {
                for column in 0..count {
                    let last = count - 1;
                    if matches!((row, column), (0, 0))
                        || (row, column) == (0, last)
                        || (row, column) == (last, 0)
                    {
                        continue;
                    }
                    let (cx, cy) = (center(column), center(row));
                    for y in cy - 2..=cy + 2 {
                        for x in cx - 2..=cx + 2 {
                            self.set(x, y, x.abs_diff(cx).max(y.abs_diff(cy)) != 1);
                        }
                    }
                }
            }
        }
        // Format: level L (01) with mask 0, twice.
        let level = 0b01 << 3;
        let format = (level << 10 | remainder(level, 0x537, 10)) ^ 0x5412;
        for bit in 0..15 {
            let dark = format >> bit & 1 != 0;
            match bit {
                0..=5 => self.set(8, bit, dark),
                6 | 7 => self.set(8, bit + 1, dark),
                8 => self.set(7, 8, dark),
                _ => self.set(14 - bit, 8, dark),
            }
            if bit < 8 {
                self.set(size - 1 - bit, 8, dark);
            } else {
                self.set(8, size - 15 + bit, dark);
            }
        }
        self.set(8, size - 8, true);
        if version >= 7 {
            let value = version as u32;
            let value = value << 12 | remainder(value, 0x1f25, 12);
            for bit in 0..18 {
                let dark = value >> bit & 1 != 0;
                let (along, across) = (bit / 3, size - 11 + bit % 3);
                self.set(across, along, dark);
                self.set(along, across, dark);
            }
        }
    }

    /// Place the bits in two-module columns that zigzag from the lower right
    /// corner, under mask 0. Like Linux, no other mask is tried: scanners
    /// read all of them, and this one leaves no large even areas.
    fn draw_codewords(&mut self, total: usize) {
        let size = self.size;
        let mut position = 0;
        let mut right = size - 1;
        let mut upward = true;
        loop {
            for step in 0..size {
                let y = if upward { size - 1 - step } else { step };
                for x in [right, right - 1] {
                    if self.fixed[y][x] {
                        continue;
                    }
                    let bit = position < total * 8
                        && self.codewords[position / 8] >> (7 - position % 8) & 1 != 0;
                    self.dark[y][x] = bit ^ ((x + y) % 2 == 0);
                    position += 1;
                }
            }
            if right == 1 {
                break;
            }
            upward = !upward;
            // The vertical timing pattern takes a whole column.
            right -= if right == 8 { 3 } else { 2 };
        }
    }
}

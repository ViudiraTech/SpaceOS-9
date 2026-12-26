/*
 *
 *       src/crc32c.rs
 *       CRC32C with CPU instructions or slicing tables
 *
 *       2026/12/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! CRC32C (Castagnoli), the checksum of ext4 and jbd2 metadata.
//!
//! x86-64 (SSE4.2 `crc32q`) and AArch64 (`crc32cx`) have instructions for it
//! that work on general-purpose registers, so no FPU state is involved. They
//! have a latency of three cycles but start one per cycle: a file system block
//! is therefore split in three streams, and the results are joined with tables
//! that advance a checksum over the bytes of the later streams. Without the
//! instructions, eight tables consume eight bytes per step.

use core::sync::atomic::{AtomicU8, Ordering};

/// The polynomial, bit-reversed.
const POLYNOMIAL: u32 = 0x82F6_3B78;

const fn times_x(value: u32) -> u32 {
    if value & 1 != 0 {
        (value >> 1) ^ POLYNOMIAL
    } else {
        value >> 1
    }
}

const fn slicing_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut index = 0;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = times_x(crc);
            bit += 1;
        }
        tables[0][index] = crc;
        index += 1;
    }
    let mut table = 1;
    while table < 8 {
        let mut index = 0;
        while index < 256 {
            let previous = tables[table - 1][index];
            tables[table][index] = tables[0][(previous & 0xFF) as usize] ^ (previous >> 8);
            index += 1;
        }
        table += 1;
    }
    tables
}

static TABLES: [[u32; 256]; 8] = slicing_tables();

/// Bytes per stream: three streams nearly fill a 4 KiB block.
const STREAM: usize = 1360;

/// Tables that advance a checksum over `STREAM` zero bytes, that is, multiply
/// it by x^(8 * STREAM) modulo the polynomial, one table per checksum byte.
const fn advance_tables() -> [[u32; 256]; 4] {
    let mut power = 1u32 << 31;
    let mut bit = 0;
    while bit < 8 * STREAM {
        power = times_x(power);
        bit += 1;
    }
    let mut tables = [[0u32; 256]; 4];
    let mut table = 0;
    while table < 4 {
        let mut index = 0;
        while index < 256 {
            let mut factor = (index as u32) << (8 * table);
            let mut product = 0;
            let mut mask = 1u32 << 31;
            while mask != 0 {
                if power & mask != 0 {
                    product ^= factor;
                }
                factor = times_x(factor);
                mask >>= 1;
            }
            tables[table][index] = product;
            index += 1;
        }
        table += 1;
    }
    tables
}

static ADVANCE: [[u32; 256]; 4] = advance_tables();

fn advance(crc: u32) -> u32 {
    ADVANCE[0][(crc & 0xFF) as usize]
        ^ ADVANCE[1][(crc >> 8 & 0xFF) as usize]
        ^ ADVANCE[2][(crc >> 16 & 0xFF) as usize]
        ^ ADVANCE[3][(crc >> 24) as usize]
}

const UNKNOWN: u8 = 0;
const TABLE: u8 = 1;
const INSTRUCTION: u8 = 2;
static METHOD: AtomicU8 = AtomicU8::new(UNKNOWN);

#[cfg(target_arch = "x86_64")]
fn supported() -> bool {
    crate::arch::cpuid::query(1, 0).is_some_and(|leaf| leaf.ecx & (1 << 20) != 0)
}

#[cfg(target_arch = "aarch64")]
fn supported() -> bool {
    let features: u64;
    // SAFETY: reads an identification register.
    unsafe {
        core::arch::asm!(
            "mrs {}, ID_AA64ISAR0_EL1",
            out(reg) features,
            options(nomem, nostack, preserves_flags)
        )
    };
    features >> 16 & 0xF != 0
}

#[cfg(target_arch = "riscv64")]
fn supported() -> bool {
    false
}

#[cold]
fn detect() -> u8 {
    let method = if supported() { INSTRUCTION } else { TABLE };
    METHOD.store(method, Ordering::Relaxed);
    method
}

/// # Safety
/// The CPU must have the instruction.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn step_word(crc: u32, word: u64) -> u32 {
    let mut crc = u64::from(crc);
    // SAFETY: the caller's contract; only registers are touched.
    unsafe {
        core::arch::asm!(
            "crc32 {0:r}, {1:r}",
            inout(reg) crc,
            in(reg) word,
            options(pure, nomem, nostack, preserves_flags)
        )
    };
    crc as u32
}

/// # Safety
/// The CPU must have the instruction.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn step_byte(mut crc: u32, byte: u8) -> u32 {
    // SAFETY: the caller's contract; only registers are touched.
    unsafe {
        core::arch::asm!(
            "crc32 {0:e}, {1}",
            inout(reg) crc,
            in(reg_byte) byte,
            options(pure, nomem, nostack, preserves_flags)
        )
    };
    crc
}

/// # Safety
/// The CPU must have the instruction.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn step_word(mut crc: u32, word: u64) -> u32 {
    // SAFETY: the caller's contract; only registers are touched.
    unsafe {
        core::arch::asm!(
            ".arch_extension crc",
            "crc32cx {0:w}, {0:w}, {1:x}",
            inout(reg) crc,
            in(reg) word,
            options(pure, nomem, nostack, preserves_flags)
        )
    };
    crc
}

/// # Safety
/// The CPU must have the instruction.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn step_byte(mut crc: u32, byte: u8) -> u32 {
    // SAFETY: the caller's contract; only registers are touched.
    unsafe {
        core::arch::asm!(
            ".arch_extension crc",
            "crc32cb {0:w}, {0:w}, {1:w}",
            inout(reg) crc,
            in(reg) u32::from(byte),
            options(pure, nomem, nostack, preserves_flags)
        )
    };
    crc
}

/// # Safety
/// Never called: `supported` is false.
#[cfg(target_arch = "riscv64")]
unsafe fn step_word(_crc: u32, _word: u64) -> u32 {
    unreachable!()
}

/// # Safety
/// Never called: `supported` is false.
#[cfg(target_arch = "riscv64")]
unsafe fn step_byte(_crc: u32, _byte: u8) -> u32 {
    unreachable!()
}

#[inline(always)]
fn word(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("eight bytes"))
}

/// # Safety
/// The CPU must have the instructions.
unsafe fn by_instruction(mut crc: u32, mut data: &[u8]) -> u32 {
    // SAFETY: the caller's contract, here and below.
    unsafe {
        while data.len() >= 3 * STREAM {
            let (first, rest) = data.split_at(STREAM);
            let (second, rest) = rest.split_at(STREAM);
            let (third, rest) = rest.split_at(STREAM);
            let (mut a, mut b, mut c) = (crc, 0, 0);
            for ((x, y), z) in first
                .chunks_exact(8)
                .zip(second.chunks_exact(8))
                .zip(third.chunks_exact(8))
            {
                a = step_word(a, word(x));
                b = step_word(b, word(y));
                c = step_word(c, word(z));
            }
            crc = advance(advance(a) ^ b) ^ c;
            data = rest;
        }
        let words = data.chunks_exact(8);
        let tail = words.remainder();
        for bytes in words {
            crc = step_word(crc, word(bytes));
        }
        for &byte in tail {
            crc = step_byte(crc, byte);
        }
    }
    crc
}

fn by_table(mut crc: u32, data: &[u8]) -> u32 {
    let words = data.chunks_exact(8);
    let tail = words.remainder();
    for bytes in words {
        let value = word(bytes) ^ u64::from(crc);
        crc = 0;
        for (table, byte) in TABLES.iter().rev().zip(value.to_le_bytes()) {
            crc ^= table[usize::from(byte)];
        }
    }
    for &byte in tail {
        crc = TABLES[0][((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// Advance the raw CRC32C state `seed` over `data`, like Linux's
/// `crc32c(seed, data, len)`: nothing is inverted before or after, so calls
/// can be chained.
pub fn crc32c(seed: u32, data: &[u8]) -> u32 {
    let method = match METHOD.load(Ordering::Relaxed) {
        UNKNOWN => detect(),
        method => method,
    };
    if method == INSTRUCTION {
        // SAFETY: `detect` found the instructions.
        unsafe { by_instruction(seed, data) }
    } else {
        by_table(seed, data)
    }
}

#[cfg(feature = "boot-self-test")]
pub fn self_test() {
    // The check value of the CRC catalogue, and RFC 3720 B.4's zeros.
    assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
    assert_eq!(!crc32c(!0, &[0; 32]), 0x8A91_36AA);
    let mut data = alloc::vec![0u8; 9000];
    let mut state = 1u32;
    for byte in &mut data {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        *byte = (state >> 16) as u8;
    }
    for length in [0, 1, 7, 8, 255, 4079, 4080, 4081, 4096, 8191, 9000] {
        let data = &data[..length];
        let bitwise = data.iter().fold(!0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| times_x(crc))
        });
        assert_eq!(
            by_table(!0, data),
            bitwise,
            "crc32c: tables, {length} bytes"
        );
        assert_eq!(crc32c(!0, data), bitwise, "crc32c: {length} bytes");
    }
}

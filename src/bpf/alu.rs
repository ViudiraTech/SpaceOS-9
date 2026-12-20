/*
 *
 *       src/bpf/alu.rs
 *       eBPF ALU and conditional-jump semantics (kernel/bpf/core.c)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Scalar arithmetic exactly as `___bpf_prog_run` and the verifier's
//! rewrites define it. The interpreter executes these functions and the
//! verifier folds constants with the same ones, so both always agree.

use super::insn::*;

fn sign_extend(value: u64, bits: u32) -> u64 {
    let shift = 64 - bits;
    (((value << shift) as i64) >> shift) as u64
}

/// One ALU operation. `is64` selects `BPF_ALU64`; 32-bit results are zero
/// extended. `off` carries the signed-division and sign-extending-move
/// selectors, `imm` the `BPF_END` width. Division by zero yields 0 and
/// modulo by zero leaves the dividend, as the verifier's patching does.
pub fn alu(is64: bool, op: u8, src_bit: u8, dst: u64, src: u64, off: i16, imm: i32) -> u64 {
    if is64 {
        alu64(op, src_bit, dst, src, off, imm)
    } else if op == BPF_END && imm == 64 {
        end64(src_bit, dst)
    } else {
        alu32(op, src_bit, dst as u32, src as u32, off, imm) as u64
    }
}

fn alu64(op: u8, src_bit: u8, dst: u64, src: u64, off: i16, imm: i32) -> u64 {
    match op {
        BPF_ADD => dst.wrapping_add(src),
        BPF_SUB => dst.wrapping_sub(src),
        BPF_MUL => dst.wrapping_mul(src),
        BPF_DIV if off == 1 => {
            if src == 0 {
                0
            } else {
                (dst as i64).wrapping_div(src as i64) as u64
            }
        }
        BPF_DIV => dst.checked_div(src).unwrap_or(0),
        BPF_MOD if off == 1 => {
            if src == 0 {
                dst
            } else {
                (dst as i64).wrapping_rem(src as i64) as u64
            }
        }
        BPF_MOD => {
            if src == 0 {
                dst
            } else {
                dst % src
            }
        }
        BPF_OR => dst | src,
        BPF_AND => dst & src,
        BPF_XOR => dst ^ src,
        BPF_LSH => dst << (src & 63),
        BPF_RSH => dst >> (src & 63),
        BPF_ARSH => ((dst as i64) >> (src & 63)) as u64,
        BPF_NEG => dst.wrapping_neg(),
        BPF_MOV => match off {
            8 | 16 | 32 => sign_extend(src, off as u32),
            _ => src,
        },
        // BPF_ALU64 | BPF_END is the unconditional byte swap (bswap).
        BPF_END => {
            let _ = src_bit;
            match imm {
                16 => (dst as u16).swap_bytes() as u64,
                32 => (dst as u32).swap_bytes() as u64,
                _ => dst.swap_bytes(),
            }
        }
        _ => dst,
    }
}

fn alu32(op: u8, src_bit: u8, dst: u32, src: u32, off: i16, imm: i32) -> u32 {
    match op {
        BPF_ADD => dst.wrapping_add(src),
        BPF_SUB => dst.wrapping_sub(src),
        BPF_MUL => dst.wrapping_mul(src),
        BPF_DIV if off == 1 => {
            if src == 0 {
                0
            } else {
                (dst as i32).wrapping_div(src as i32) as u32
            }
        }
        BPF_DIV => dst.checked_div(src).unwrap_or(0),
        BPF_MOD if off == 1 => {
            if src == 0 {
                dst
            } else {
                (dst as i32).wrapping_rem(src as i32) as u32
            }
        }
        BPF_MOD => {
            if src == 0 {
                dst
            } else {
                dst % src
            }
        }
        BPF_OR => dst | src,
        BPF_AND => dst & src,
        BPF_XOR => dst ^ src,
        BPF_LSH => dst << (src & 31),
        BPF_RSH => dst >> (src & 31),
        BPF_ARSH => ((dst as i32) >> (src & 31)) as u32,
        BPF_NEG => dst.wrapping_neg(),
        BPF_MOV => match off {
            8 => src as u8 as i8 as i32 as u32,
            16 => src as u16 as i16 as i32 as u32,
            _ => src,
        },
        // BPF_ALU | BPF_END converts between host (little-endian) and the
        // requested byte order, truncating to the width. The 64-bit width
        // keeps all bits and is dispatched to `end64` by `alu`.
        BPF_END => match (src_bit == BPF_TO_BE, imm) {
            (true, 16) => (dst as u16).swap_bytes() as u32,
            (true, 32) => dst.swap_bytes(),
            (false, 16) => dst as u16 as u32,
            _ => dst,
        },
        _ => dst,
    }
}

/// `BPF_ALU | BPF_END` with a 64-bit width, which yields all 64 bits.
fn end64(src_bit: u8, dst: u64) -> u64 {
    if src_bit == BPF_TO_BE {
        dst.swap_bytes()
    } else {
        dst
    }
}

/// Evaluate a conditional jump. `is32` compares the low 32 bits
/// (`BPF_JMP32`).
pub fn cond(op: u8, is32: bool, dst: u64, src: u64) -> bool {
    if is32 {
        let (a, b) = (dst as u32, src as u32);
        match op {
            BPF_JEQ => a == b,
            BPF_JNE => a != b,
            BPF_JGT => a > b,
            BPF_JGE => a >= b,
            BPF_JLT => a < b,
            BPF_JLE => a <= b,
            BPF_JSET => a & b != 0,
            BPF_JSGT => (a as i32) > (b as i32),
            BPF_JSGE => (a as i32) >= (b as i32),
            BPF_JSLT => (a as i32) < (b as i32),
            BPF_JSLE => (a as i32) <= (b as i32),
            _ => false,
        }
    } else {
        match op {
            BPF_JEQ => dst == src,
            BPF_JNE => dst != src,
            BPF_JGT => dst > src,
            BPF_JGE => dst >= src,
            BPF_JLT => dst < src,
            BPF_JLE => dst <= src,
            BPF_JSET => dst & src != 0,
            BPF_JSGT => (dst as i64) > (src as i64),
            BPF_JSGE => (dst as i64) >= (src as i64),
            BPF_JSLT => (dst as i64) < (src as i64),
            BPF_JSLE => (dst as i64) <= (src as i64),
            _ => false,
        }
    }
}

pub fn op_name(op: u8) -> &'static str {
    match op {
        BPF_ADD => "+=",
        BPF_SUB => "-=",
        BPF_MUL => "*=",
        BPF_DIV => "/=",
        BPF_OR => "|=",
        BPF_AND => "&=",
        BPF_LSH => "<<=",
        BPF_RSH => ">>=",
        BPF_NEG => "neg",
        BPF_MOD => "%=",
        BPF_XOR => "^=",
        BPF_MOV => "=",
        BPF_ARSH => "s>>=",
        _ => "?",
    }
}

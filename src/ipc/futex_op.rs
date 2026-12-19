/*
 *
 *       src/ipc/futex_op.rs
 *       FUTEX_WAKE_OP operation word decoding and evaluation
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Pure decoding of the `val3` word of `FUTEX_WAKE_OP`, kept free of kernel
//! dependencies so `tools/futex_model_test.rs` can test it on the host.
//!
//! Layout (Linux `include/uapi/linux/futex.h`):
//! `[31] OPARG_SHIFT | [30:28] op | [27:24] cmp | [23:12] oparg | [11:0] cmparg`,
//! where `oparg` and `cmparg` are sign-extended 12-bit values.

pub const FUTEX_OP_SET: u32 = 0;
pub const FUTEX_OP_ADD: u32 = 1;
pub const FUTEX_OP_OR: u32 = 2;
pub const FUTEX_OP_ANDN: u32 = 3;
pub const FUTEX_OP_XOR: u32 = 4;
pub const FUTEX_OP_OPARG_SHIFT: u32 = 8;

pub const FUTEX_OP_CMP_EQ: u32 = 0;
pub const FUTEX_OP_CMP_NE: u32 = 1;
pub const FUTEX_OP_CMP_LT: u32 = 2;
pub const FUTEX_OP_CMP_LE: u32 = 3;
pub const FUTEX_OP_CMP_GT: u32 = 4;
pub const FUTEX_OP_CMP_GE: u32 = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Set,
    Add,
    Or,
    AndNot,
    Xor,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A decoded `FUTEX_WAKE_OP` word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WakeOp {
    pub op: Op,
    /// Operand after `FUTEX_OP_OPARG_SHIFT` has been applied.
    pub oparg: u32,
    pub cmp: Cmp,
    pub cmparg: i32,
}

/// Sign-extend the low 12 bits of `value`.
const fn sign_extend_12(value: u32) -> i32 {
    ((value << 20) as i32) >> 20
}

/// Build the `val3` word the same way as Linux's `FUTEX_OP()` macro.
pub const fn encode(op: u32, oparg: u32, cmp: u32, cmparg: u32) -> u32 {
    ((op & 0xf) << 28) | ((cmp & 0xf) << 24) | ((oparg & 0xfff) << 12) | (cmparg & 0xfff)
}

/// Decode `val3`. Unknown operations or comparisons yield `None`, which the
/// syscall reports as `ENOSYS` like Linux does.
pub fn decode(word: u32) -> Option<WakeOp> {
    let shift = word >> 28 & FUTEX_OP_OPARG_SHIFT != 0;
    let op = match word >> 28 & 7 {
        FUTEX_OP_SET => Op::Set,
        FUTEX_OP_ADD => Op::Add,
        FUTEX_OP_OR => Op::Or,
        FUTEX_OP_ANDN => Op::AndNot,
        FUTEX_OP_XOR => Op::Xor,
        _ => return None,
    };
    let cmp = match word >> 24 & 0xf {
        FUTEX_OP_CMP_EQ => Cmp::Eq,
        FUTEX_OP_CMP_NE => Cmp::Ne,
        FUTEX_OP_CMP_LT => Cmp::Lt,
        FUTEX_OP_CMP_LE => Cmp::Le,
        FUTEX_OP_CMP_GT => Cmp::Gt,
        FUTEX_OP_CMP_GE => Cmp::Ge,
        _ => return None,
    };
    let mut oparg = sign_extend_12(word >> 12 & 0xfff) as u32;
    if shift {
        // Linux warns about shifts outside 0..=31 and masks them; do the same
        // without the warning.
        oparg = 1u32 << (oparg & 31);
    }
    Some(WakeOp {
        op,
        oparg,
        cmp,
        cmparg: sign_extend_12(word & 0xfff),
    })
}

impl WakeOp {
    /// New value stored at `uaddr2` given its old value.
    pub fn apply(&self, old: u32) -> u32 {
        match self.op {
            Op::Set => self.oparg,
            Op::Add => old.wrapping_add(self.oparg),
            Op::Or => old | self.oparg,
            Op::AndNot => old & !self.oparg,
            Op::Xor => old ^ self.oparg,
        }
    }

    /// Whether waiters on `uaddr2` are woken, comparing the old value as a
    /// signed integer as Linux does.
    pub fn compare(&self, old: u32) -> bool {
        let old = old as i32;
        match self.cmp {
            Cmp::Eq => old == self.cmparg,
            Cmp::Ne => old != self.cmparg,
            Cmp::Lt => old < self.cmparg,
            Cmp::Le => old <= self.cmparg,
            Cmp::Gt => old > self.cmparg,
            Cmp::Ge => old >= self.cmparg,
        }
    }
}

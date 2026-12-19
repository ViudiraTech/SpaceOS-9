/*
 *
 *       tools/futex_model_test.rs
 *       Host tests for FUTEX_WAKE_OP word decoding and evaluation
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#[path = "../src/ipc/futex_op.rs"]
#[allow(dead_code)]
mod futex_op;

use futex_op::*;

fn op(word: u32) -> WakeOp {
    decode(word).expect("valid FUTEX_WAKE_OP word")
}

#[test]
fn glibc_condvar_word() {
    // glibc's FUTEX_OP_CLEAR_WAKE_IF_GT_ONE: set *uaddr2 = 0, wake if old > 1.
    let w = op(encode(FUTEX_OP_SET, 0, FUTEX_OP_CMP_GT, 1));
    assert_eq!(w.op, Op::Set);
    assert_eq!(w.apply(7), 0);
    assert!(w.compare(2));
    assert!(!w.compare(1));
    assert!(!w.compare(0));
}

#[test]
fn arithmetic_operations() {
    assert_eq!(op(encode(FUTEX_OP_ADD, 5, FUTEX_OP_CMP_EQ, 0)).apply(10), 15);
    assert_eq!(op(encode(FUTEX_OP_OR, 0x30, FUTEX_OP_CMP_EQ, 0)).apply(0x0f), 0x3f);
    assert_eq!(op(encode(FUTEX_OP_ANDN, 0x0f, FUTEX_OP_CMP_EQ, 0)).apply(0xff), 0xf0);
    assert_eq!(op(encode(FUTEX_OP_XOR, 0xff, FUTEX_OP_CMP_EQ, 0)).apply(0x0f), 0xf0);
    // ADD wraps like the kernel's atomic add.
    assert_eq!(op(encode(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_EQ, 0)).apply(u32::MAX), 0);
}

#[test]
fn oparg_and_cmparg_are_sign_extended() {
    // oparg 0xfff is -1: ADD -1 decrements.
    assert_eq!(op(encode(FUTEX_OP_ADD, 0xfff, FUTEX_OP_CMP_EQ, 0)).apply(10), 9);
    // cmparg 0xfff is -1, and the old value compares as signed.
    let w = op(encode(FUTEX_OP_SET, 0, FUTEX_OP_CMP_LT, 0xfff));
    assert_eq!(w.cmparg, -1);
    assert!(w.compare(-2i32 as u32));
    assert!(!w.compare(0));
    assert!(!w.compare(u32::MAX)); // -1 < -1 is false
}

#[test]
fn oparg_shift() {
    let w = op(encode(FUTEX_OP_OR | FUTEX_OP_OPARG_SHIFT, 4, FUTEX_OP_CMP_EQ, 0));
    assert_eq!(w.oparg, 1 << 4);
    assert_eq!(w.apply(1), 0x11);
    // Out-of-range shifts are masked to 0..=31 like Linux.
    assert_eq!(op(encode(FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 33, FUTEX_OP_CMP_EQ, 0)).oparg, 1 << 1);
    assert_eq!(op(encode(FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 0xfff, FUTEX_OP_CMP_EQ, 0)).oparg, 1 << 31);
}

#[test]
fn every_comparison() {
    let cases = [
        (FUTEX_OP_CMP_EQ, [false, true, false]),
        (FUTEX_OP_CMP_NE, [true, false, true]),
        (FUTEX_OP_CMP_LT, [true, false, false]),
        (FUTEX_OP_CMP_LE, [true, true, false]),
        (FUTEX_OP_CMP_GT, [false, false, true]),
        (FUTEX_OP_CMP_GE, [false, true, true]),
    ];
    for (cmp, expected) in cases {
        let w = op(encode(FUTEX_OP_SET, 0, cmp, 5));
        assert_eq!([w.compare(4), w.compare(5), w.compare(6)], expected, "cmp {cmp}");
    }
}

#[test]
fn unknown_op_or_cmp_is_rejected() {
    for bad_op in 5..8 {
        assert!(decode(encode(bad_op, 0, FUTEX_OP_CMP_EQ, 0)).is_none(), "op {bad_op}");
    }
    for bad_cmp in 6..16 {
        assert!(decode(encode(FUTEX_OP_SET, 0, bad_cmp, 0)).is_none(), "cmp {bad_cmp}");
    }
}

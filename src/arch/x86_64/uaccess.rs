/*
 *       src/arch/x86_64/uaccess.rs
 *       Safe Rust wrappers over copy_user_64.S and __ex_table
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

core::arch::global_asm!(
    include_str!("copy_user_64.S"),
    smap_off = const core::mem::offset_of!(super::scheduler::CpuLocal, smap_enabled),
    ex_type_ua = const super::extable::EX_TYPE_UACCESS,
);

unsafe extern "C" {
    fn spacekernel_copy_user_generic(dst: *mut u8, src: *const u8, len: usize) -> usize;
    fn spacekernel_clear_user_generic(dst: *mut u8, len: usize) -> usize;
    fn spacekernel_strncpy_from_user_asm(dst: *mut u8, src: *const u8, limit: usize) -> isize;
    fn spacekernel_get_user_u32(src: *const u32, out: *mut u32) -> i32;
    fn spacekernel_put_user_u32(dst: *mut u32, val: u32) -> i32;
    fn spacekernel_get_user_u64(src: *const u64, out: *mut u64) -> i32;
    fn spacekernel_put_user_u64(dst: *mut u64, val: u64) -> i32;
    fn spacekernel_futex_cmpxchg_u32(
        addr: *mut u32,
        expected: u32,
        desired: u32,
        actual_out: *mut u32,
    ) -> i32;
}

/// # Safety
/// Caller must ensure `src..src+len` is a validated user-range canonical address
/// and `dst..dst+len` is valid writable kernel memory.
#[inline]
pub unsafe fn copy_from_user(dst: *mut u8, src: u64, len: usize) -> usize {
    unsafe { spacekernel_copy_user_generic(dst, src as *const u8, len) }
}

/// # Safety
/// Caller must ensure `dst..dst+len` is a validated user-range canonical address
/// and `src..src+len` is valid readable kernel memory.
#[inline]
pub unsafe fn copy_to_user(dst: u64, src: *const u8, len: usize) -> usize {
    unsafe { spacekernel_copy_user_generic(dst as *mut u8, src, len) }
}

/// # Safety
/// Caller must ensure `dst..dst+len` is a validated user-range canonical address.
#[inline]
pub unsafe fn clear_user(dst: u64, len: usize) -> usize {
    unsafe { spacekernel_clear_user_generic(dst as *mut u8, len) }
}

/// # Safety
/// Caller must ensure `src..src+limit` stays within user canonical space and
/// `dst` holds at least `limit` writable bytes.
#[inline]
pub unsafe fn strncpy_from_user(dst: *mut u8, src: u64, limit: usize) -> isize {
    unsafe { spacekernel_strncpy_from_user_asm(dst, src as *const u8, limit) }
}

/// # Safety
/// Caller must ensure `src` is within validated user canonical space.
#[inline]
pub unsafe fn get_user_u32(src: u64) -> Option<u32> {
    let mut val = 0u32;
    let rc = unsafe { spacekernel_get_user_u32(src as *const u32, &mut val) };
    (rc == 0).then_some(val)
}

/// # Safety
/// Caller must ensure `dst` is within validated user canonical space.
#[inline]
pub unsafe fn put_user_u32(dst: u64, val: u32) -> bool {
    unsafe { spacekernel_put_user_u32(dst as *mut u32, val) == 0 }
}

/// # Safety
/// Caller must ensure `src` is within validated user canonical space.
#[inline]
pub unsafe fn get_user_u64(src: u64) -> Option<u64> {
    let mut val = 0u64;
    let rc = unsafe { spacekernel_get_user_u64(src as *const u64, &mut val) };
    (rc == 0).then_some(val)
}

/// # Safety
/// Caller must ensure `dst` is within validated user canonical space.
#[inline]
pub unsafe fn put_user_u64(dst: u64, val: u64) -> bool {
    unsafe { spacekernel_put_user_u64(dst as *mut u64, val) == 0 }
}

/// # Safety
/// Caller must ensure `addr` is a validated 4-byte-aligned user address.
/// Returns `Some((exchanged, actual_value))` or `None` on fault.
#[inline]
pub unsafe fn cmpxchg_u32_user(addr: u64, expected: u32, desired: u32) -> Option<(bool, u32)> {
    let mut actual = 0u32;
    let rc =
        unsafe { spacekernel_futex_cmpxchg_u32(addr as *mut u32, expected, desired, &mut actual) };
    if rc < 0 {
        None
    } else {
        Some((rc == 0, actual))
    }
}

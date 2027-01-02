/*
 *       src/user/uaccess.rs
 *       Checked user copies through retained physical mappings
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! User pointers are never dereferenced. Copies hold the address-space lock and
//! use retained HHDM pages, so unmap cannot race validation and copying.

use super::{
    UserAddressSpace,
    address_space::{FaultWork, PAGE_SIZE, PROT_WRITE},
};
use crate::{
    mm::pmm,
    sched,
    sync::Mutex,
    vfs::{Inode, VfsError},
};
use alloc::{string::String, sync::Arc, vec, vec::Vec};

/// Types whose bytes are a stable ABI representation.
/// # Safety
/// All bit patterns must be valid, and values must contain no uninitialized padding.
pub unsafe trait UserPod: Copy {}
macro_rules! pod { ($($t:ty),*) => { $(unsafe impl UserPod for $t {})* }; }
pod!(u8, u16, u32, u64, i32, i64);
unsafe impl<T: UserPod, const N: usize> UserPod for [T; N] {}
unsafe impl UserPod for crate::vfs::abi::IoVec {}
unsafe impl UserPod for crate::vfs::abi::WinSize {}
unsafe impl UserPod for crate::vfs::abi::LinuxStat {}
unsafe impl UserPod for crate::vfs::abi::LinuxStatFs {}

/// Make every page in the range resident so a later locked copy cannot miss.
///
/// May sleep for file I/O, so the caller must not hold any spin lock.
#[track_caller]
pub fn prefault(address: u64, length: usize, write: bool) -> Result<(), VfsError> {
    might_fault();
    if length == 0 {
        return Ok(());
    }
    if !UserAddressSpace::valid_range(address, length) {
        return Err(VfsError::Fault);
    }
    let space = current_space()?;
    loop {
        let absent = space.lock().first_absent(address, length);
        let Some(page) = absent else {
            return Ok(());
        };
        if !resolve_fault(&space, page, write, false)? {
            return Err(VfsError::Fault);
        }
    }
}

/// Do `copy` for each part of `length` bytes from `address` on that lies in one
/// page of another process, bringing the page in first. Returns how many bytes
/// that worked for (Linux `access_remote_vm`).
fn remote(
    space: &Arc<Mutex<UserAddressSpace>>,
    address: u64,
    length: usize,
    write: bool,
    mut copy: impl FnMut(&mut UserAddressSpace, u64, core::ops::Range<usize>) -> Result<(), VfsError>,
) -> usize {
    if !UserAddressSpace::valid_range(address, length) {
        return 0;
    }
    let mut done = 0;
    while done < length {
        let at = address + done as u64;
        let part = (PAGE_SIZE - at % PAGE_SIZE).min((length - done) as u64) as usize;
        if copy(&mut space.lock(), at, done..done + part).is_ok() {
            done += part;
        } else if resolve_fault(space, at, write, false) != Ok(true) {
            break;
        }
    }
    done
}

pub fn read_remote(space: &Arc<Mutex<UserAddressSpace>>, address: u64, buffer: &mut [u8]) -> usize {
    remote(space, address, buffer.len(), false, |space, at, range| {
        space.read_bytes(at, &mut buffer[range])
    })
}

pub fn write_remote(space: &Arc<Mutex<UserAddressSpace>>, address: u64, data: &[u8]) -> usize {
    remote(space, address, data.len(), true, |space, at, range| {
        space.write_bytes(at, &data[range])
    })
}

/// Bring one page in. Returns false when no mapping permits the access.
///
/// May sleep for file I/O and, when memory runs out, for reclaim.
pub fn resolve_user_fault(
    space: &Arc<Mutex<UserAddressSpace>>,
    address: u64,
    write: bool,
    exec: bool,
) -> Result<bool, VfsError> {
    let page = address & !4095;
    loop {
        let fault = space.lock().missing_fault(page, write, exec);
        if let Some(queue) = fault {
            queue.sleep(page)?;
            continue;
        }
        let mut major = false;
        let result = try_resolve_fault(space, address, write, exec, &mut major);
        if result == Ok(true)
            && let Some(task) = sched::current()
        {
            let mut t = task.lock();
            if major {
                t.major_faults += 1;
            } else {
                t.minor_faults += 1;
            }
        }
        if result != Err(VfsError::NoMemory) {
            return result;
        }
        // Unlike a kernel copy, a hardware fault can retry the instruction
        // after signal delivery. Never turn exhausted retries into SIGSEGV.
        if kill_pending() {
            return Ok(true);
        }
        let reclaimed = crate::mm::page_cache::under_pressure()
            && crate::mm::page_cache::reclaim_or_oom(32) != 0;
        if !reclaimed && !kill_pending() {
            sched::sleep_micros(10_000);
        }
        return Ok(true);
    }
}

pub(crate) fn page_fault_signal(result: Result<bool, VfsError>, address: u64) -> (u32, i32) {
    use crate::signal::{SIGBUS, SIGSEGV, segv_code};
    match result {
        Err(VfsError::MappedPastEnd) => (SIGBUS, 2), // BUS_ADRERR
        _ => (SIGSEGV, segv_code(address)),
    }
}

fn kill_pending() -> bool {
    sched::current().is_some_and(|task| {
        let local = task.thread_signals().lock().pending_mask();
        (local | task.signals().shared_pending_mask()) & crate::signal::SIGKILL_MASK != 0
    })
}

pub fn resolve_fault(
    space: &Arc<Mutex<UserAddressSpace>>,
    address: u64,
    write: bool,
    exec: bool,
) -> Result<bool, VfsError> {
    let mut attempts = 0;
    loop {
        let result = try_resolve_fault(space, address, write, exec, &mut false);
        if result != Err(VfsError::NoMemory)
            || !crate::mm::page_cache::under_pressure()
            || attempts == 16
        {
            return result;
        }
        attempts += 1;
        // Linux `out_of_memory`: if nothing can be reclaimed, a victim is
        // killed; give it time to exit, unless it is this task.
        if crate::mm::page_cache::reclaim_or_oom(32) == 0 {
            if kill_pending() {
                return result;
            }
            sched::sleep_micros(10_000);
        }
    }
}

fn try_resolve_fault(
    space: &Arc<Mutex<UserAddressSpace>>,
    address: u64,
    write: bool,
    exec: bool,
    major: &mut bool,
) -> Result<bool, VfsError> {
    let work = space.lock().fault(address, write, exec)?;
    match work {
        FaultWork::Done => Ok(true),
        FaultWork::Violation => Ok(false),
        FaultWork::ReadFile { file, offset } => {
            let (frame, cached) = private_page(&file, offset, write, major)?;
            space
                .lock()
                .finish_file_fault(address, frame, &file, offset, cached)?;
            Ok(true)
        }
        FaultWork::MapShared {
            file,
            page,
            offset,
            prot,
        } => {
            if let Some(result) = file.fault_shared_mmap(space, page, &file, offset) {
                *major = result?;
                return Ok(true);
            }
            if let Some(inode) = ext4_inode(&file) {
                let cached = inode.shared_page(offset, prot & PROT_WRITE != 0)?;
                *major = cached.fault_miss;
                let frame = cached.into_raw();
                let result = space.lock().map_shared_page(page, frame, &file, offset);
                if let Err(error) = result {
                    let _ = pmm::release(frame, 1);
                    // Mapped by another thread, or changed while reading: the
                    // access is simply repeated.
                    if error == VfsError::NoMemory {
                        return Err(error);
                    }
                }
                return Ok(true);
            }
            let mut locked = space.lock();
            if !locked.page_present(page) {
                file.mmap_page(&mut locked, page, offset, prot)?;
            }
            Ok(true)
        }
    }
}

fn ext4_inode(file: &Arc<dyn Inode>) -> Option<Arc<crate::vfs::ext4::Ext4Inode>> {
    let any: Arc<dyn core::any::Any + Send + Sync> = file.clone();
    any.downcast().ok()
}

/// Frame with the contents of a private file mapping's page, with a reference
/// for the caller. For reading this is the file's cached page itself, if it has
/// one; the reference makes a later write copy it.
fn private_page(
    file: &Arc<dyn Inode>,
    offset: u64,
    write: bool,
    major: &mut bool,
) -> Result<(u64, bool), VfsError> {
    let cached = match ext4_inode(file) {
        Some(inode) if offset < inode.size()? => Some(inode.cached_page(offset)?),
        _ => None,
    };
    if let Some(page) = cached {
        *major = page.fault_miss;
        if !write {
            return Ok((page.into_raw(), true));
        }
        let frame = pmm::alloc(1).ok_or(VfsError::NoMemory)?;
        // SAFETY: a fresh frame, and a page that `page` keeps alive.
        unsafe {
            core::ptr::copy_nonoverlapping(page.as_ptr(), pmm::phys_to_virt(frame) as *mut u8, 4096)
        };
        return Ok((frame, false));
    }
    let frame = pmm::alloc(1).ok_or(VfsError::NoMemory)?;
    // SAFETY: the frame is exclusively ours.
    let buffer =
        unsafe { core::slice::from_raw_parts_mut(pmm::phys_to_virt(frame) as *mut u8, 4096) };
    buffer.fill(0);
    if let Err(error) = file.read_at(offset, buffer) {
        let _ = pmm::free(frame, 1);
        return Err(error);
    }
    Ok((frame, false))
}

/// Log who died and what the address space looked like around the fault, so a
/// crash in a stripped userland binary can be mapped back to a module offset.
pub fn report_fatal_fault(address: u64, ip: u64, sp: u64) {
    let Some(task) = sched::current() else {
        return;
    };
    let stats = task.stats();
    let comm = task.comm();
    let length = comm
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(comm.len());
    crate::kwarn!(
        "fatal fault: comm={} tid={} tgid={} ip={:#x} sp={:#x} address={:#x}",
        core::str::from_utf8(&comm[..length]).unwrap_or("?"),
        stats.ltid,
        stats.tgid,
        ip,
        sp,
        address
    );
    let Some(space) = task.address_space() else {
        return;
    };
    let entries = UserAddressSpace::map_entries(&space);
    let nearest = entries.partition_point(|entry| entry.1 <= address);
    let around = nearest.saturating_sub(3)..(nearest + 3).min(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let holds_ip = (entry.0..entry.1).contains(&ip);
        if around.contains(&index) || holds_ip {
            crate::kwarn!(
                "  {:#x}-{:#x} prot={} shared={} ino={}{}",
                entry.0,
                entry.1,
                entry.2,
                entry.3,
                entry.5,
                if holds_ip { " <- ip" } else { "" }
            );
        }
    }
}

pub fn current_space() -> Result<alloc::sync::Arc<crate::sync::Mutex<UserAddressSpace>>, VfsError> {
    sched::current()
        .and_then(|t| t.lock().address_space())
        .ok_or(VfsError::Fault)
}

#[cfg(feature = "boot-self-test")]
static KERNEL_TEST_ACCESS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Enable trusted kernel buffers only during the single-CPU, pre-scheduler tests.
/// # Safety
/// Every syscall pointer passed by `test` must point into a live kernel object.
/// No user task or secondary CPU may run until this scope returns.
#[cfg(feature = "boot-self-test")]
pub unsafe fn kernel_test_scope(test: impl FnOnce()) {
    use core::sync::atomic::Ordering;
    assert!(sched::current().is_none());
    assert!(!KERNEL_TEST_ACCESS.swap(true, Ordering::AcqRel));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            KERNEL_TEST_ACCESS.store(false, Ordering::Release);
        }
    }
    let _reset = Reset;
    test();
}

fn kernel_test_access() -> bool {
    #[cfg(feature = "boot-self-test")]
    {
        return KERNEL_TEST_ACCESS.load(core::sync::atomic::Ordering::Acquire);
    }
    #[cfg(not(feature = "boot-self-test"))]
    {
        false
    }
}

#[inline]
fn fast_user_active() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if kernel_test_access() {
            return false;
        }
        sched::with_current(|task| crate::arch::user_root_loaded(task.mm_root_phys()))
            .unwrap_or(false)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[track_caller]
pub fn check(address: u64, length: usize, write: bool) -> Result<(), VfsError> {
    might_fault();
    if length == 0 {
        return Ok(());
    }
    if kernel_test_access() {
        return if address != 0 && address.checked_add(length as u64).is_some() {
            Ok(())
        } else {
            Err(VfsError::Fault)
        };
    }
    #[cfg(target_arch = "x86_64")]
    if write && fast_user_active() {
        // Touch each page the way the later copy will (Linux
        // `fault_in_safe_writeable`): exchanging zero for zero writes nothing
        // new, but faults unless the page is writable.
        if !UserAddressSpace::valid_range(address, length) {
            return Err(VfsError::Fault);
        }
        let last = (address + length as u64 - 1) & !3;
        let mut word = address & !3;
        loop {
            // SAFETY: an aligned word on a page of the validated range.
            if unsafe { crate::arch::uaccess::cmpxchg_u32_user(word, 0, 0) }.is_none() {
                return Err(VfsError::Fault);
            }
            if word & !4095 == last & !4095 {
                return Ok(());
            }
            word = (word & !4095) + 4096;
        }
    }
    prefault(address, length, write)?;
    current_space()?.lock().validate(address, length, write)
}

/// Copy to user memory and return how many bytes arrived before a fault.
fn copy_out(address: u64, src: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        if !UserAddressSpace::valid_range(address, src.len()) {
            return 0;
        }
        // SAFETY: a user range; __ex_table handles faults.
        let rem = unsafe { crate::arch::uaccess::copy_to_user(address, src.as_ptr(), src.len()) };
        return src.len() - rem;
    }
    by_page(address, src.len(), |address, at, count| {
        write(address, &src[at..at + count])
    })
}

/// Copy from user memory to `dst` and return how many bytes arrived before a
/// fault.
///
/// # Safety
/// `dst` must be valid for writing `length` bytes.
unsafe fn copy_in(address: u64, dst: *mut u8, length: usize) -> usize {
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        if !UserAddressSpace::valid_range(address, length) {
            return 0;
        }
        // SAFETY: a user range; __ex_table handles faults.
        let rem = unsafe { crate::arch::uaccess::copy_from_user(dst, address, length) };
        return length - rem;
    }
    // SAFETY: the caller's contract; zeroed so that a slice may refer to it.
    let dst = unsafe {
        core::ptr::write_bytes(dst, 0, length);
        core::slice::from_raw_parts_mut(dst, length)
    };
    by_page(address, length, |address, at, count| {
        read(address, &mut dst[at..at + count])
    })
}

/// Do `step(address, offset, count)` for the part of a range in each page and
/// return how many bytes succeeded.
fn by_page(
    address: u64,
    length: usize,
    mut step: impl FnMut(u64, usize, usize) -> Result<(), VfsError>,
) -> usize {
    let mut done = 0;
    while done < length {
        let current = address.wrapping_add(done as u64);
        let count = (4096 - (current as usize & 4095)).min(length - done);
        if step(current, done, count).is_err() {
            break;
        }
        done += count;
    }
    done
}

/// Where a read delivers its bytes or a write takes them from (Linux
/// `iov_iter`), so that files can move data straight between their own pages
/// and user memory. Copies may fault and sleep: hold no spinlock.
pub struct IoBuffer<'a>(Place<'a>);

enum Place<'a> {
    Kernel {
        pointer: *mut u8,
        length: usize,
        writable: bool,
    },
    User(u64),
    /// Address and length of each part.
    Vectors(&'a [(u64, usize)]),
}

impl<'a> IoBuffer<'a> {
    pub fn user(address: u64) -> Self {
        Self(Place::User(address))
    }

    pub fn vectors(parts: &'a [(u64, usize)]) -> Self {
        Self(Place::Vectors(parts))
    }

    /// Kernel memory to read into.
    pub fn output(slice: &'a mut [u8]) -> Self {
        Self(Place::Kernel {
            pointer: slice.as_mut_ptr(),
            length: slice.len(),
            writable: true,
        })
    }

    /// Kernel memory to write out.
    pub fn input(slice: &'a [u8]) -> Self {
        Self(Place::Kernel {
            pointer: slice.as_ptr().cast_mut(),
            length: slice.len(),
            writable: false,
        })
    }

    /// Store `src` at `offset`. Returns how many bytes arrived.
    pub fn copy_to(&self, offset: usize, src: &[u8]) -> usize {
        self.parts(offset, src.len(), |place, at, count| match place {
            // SAFETY: `parts` checked the range, borrowed mutably by `output`.
            Ok(pointer) => unsafe {
                core::ptr::copy_nonoverlapping(src[at..].as_ptr(), pointer, count);
                count
            },
            Err(address) => copy_out(address, &src[at..at + count]),
        })
    }

    /// Fill `dst` from `offset` on. Returns how many bytes arrived.
    ///
    /// # Safety
    /// `dst` must be valid for writing `length` bytes, and only what arrived
    /// may be taken for initialized.
    pub unsafe fn copy_from(&self, offset: usize, dst: *mut u8, length: usize) -> usize {
        self.parts(offset, length, |place, at, count| {
            // SAFETY: the caller's contract, and `parts` checked the source.
            unsafe {
                match place {
                    Ok(pointer) => {
                        core::ptr::copy_nonoverlapping(pointer, dst.add(at), count);
                        count
                    }
                    Err(address) => copy_in(address, dst.add(at), count),
                }
            }
        })
    }

    /// Store `length` zeros at `offset`. Returns how many bytes arrived.
    pub fn clear(&self, offset: usize, length: usize) -> usize {
        self.parts(offset, length, |place, _, count| match place {
            // SAFETY: as in `copy_to`.
            Ok(pointer) => unsafe {
                core::ptr::write_bytes(pointer, 0, count);
                count
            },
            Err(address) => by_page(address, count, |address, _, count| {
                clear_user(address, count)
            }),
        })
    }

    /// Do `copy(place, distance, count)` for the contiguous parts of a range
    /// until one falls short.
    fn parts(
        &self,
        offset: usize,
        length: usize,
        mut copy: impl FnMut(Result<*mut u8, u64>, usize, usize) -> usize,
    ) -> usize {
        match self.0 {
            Place::Kernel {
                pointer,
                length: size,
                ..
            } => {
                assert!(offset <= size && length <= size - offset);
                copy(Ok(pointer.wrapping_add(offset)), 0, length)
            }
            Place::User(address) => copy(Err(address.wrapping_add(offset as u64)), 0, length),
            Place::Vectors(parts) => {
                let (mut skip, mut done) = (offset, 0);
                for &(address, size) in parts {
                    if skip >= size {
                        skip -= size;
                        continue;
                    }
                    let count = (size - skip).min(length - done);
                    let copied = copy(Err(address.wrapping_add(skip as u64)), done, count);
                    done += copied;
                    skip = 0;
                    if copied < count || done == length {
                        break;
                    }
                }
                done
            }
        }
    }

    /// Whether `copy_to` and `clear` are allowed.
    pub fn is_output(&self) -> bool {
        !matches!(
            self.0,
            Place::Kernel {
                writable: false,
                ..
            }
        )
    }
}

#[track_caller]
pub fn read(address: u64, dst: &mut [u8]) -> Result<(), VfsError> {
    might_fault();
    if dst.is_empty() {
        return Ok(());
    }
    if kernel_test_access() {
        check(address, dst.len(), false)?;
        // SAFETY: kernel_test_scope requires live kernel buffers from the test.
        unsafe {
            core::ptr::copy_nonoverlapping(address as *const u8, dst.as_mut_ptr(), dst.len())
        };
        return Ok(());
    }
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        if !UserAddressSpace::valid_range(address, dst.len()) {
            return Err(VfsError::Fault);
        }
        // SAFETY: validated user range; __ex_table handles demand paging and EFAULT.
        let rem =
            unsafe { crate::arch::uaccess::copy_from_user(dst.as_mut_ptr(), address, dst.len()) };
        return if rem == 0 {
            Ok(())
        } else {
            Err(VfsError::Fault)
        };
    }
    prefault(address, dst.len(), false)?;
    current_space()?.lock().read_bytes(address, dst)
}

#[track_caller]
pub fn write(address: u64, src: &[u8]) -> Result<(), VfsError> {
    might_fault();
    if src.is_empty() {
        return Ok(());
    }
    if kernel_test_access() {
        check(address, src.len(), true)?;
        // SAFETY: same trusted, pre-scheduler test scope as read().
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), address as *mut u8, src.len()) };
        return Ok(());
    }
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        if !UserAddressSpace::valid_range(address, src.len()) {
            return Err(VfsError::Fault);
        }
        // SAFETY: validated user range; __ex_table handles COW, demand paging and EFAULT.
        let rem = unsafe { crate::arch::uaccess::copy_to_user(address, src.as_ptr(), src.len()) };
        return if rem == 0 {
            Ok(())
        } else {
            Err(VfsError::Fault)
        };
    }
    prefault(address, src.len(), true)?;
    current_space()?.lock().write_bytes(address, src)
}

/// Zero `length` bytes directly in user memory.
#[track_caller]
pub fn clear_user(mut address: u64, mut length: usize) -> Result<(), VfsError> {
    might_fault();
    if length == 0 {
        return Ok(());
    }
    if kernel_test_access() {
        check(address, length, true)?;
        unsafe { core::ptr::write_bytes(address as *mut u8, 0, length) };
        return Ok(());
    }
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        if !UserAddressSpace::valid_range(address, length) {
            return Err(VfsError::Fault);
        }
        let rem = unsafe { crate::arch::uaccess::clear_user(address, length) };
        return if rem == 0 {
            Ok(())
        } else {
            Err(VfsError::Fault)
        };
    }
    let zeros = [0u8; 4096];
    while length > 0 {
        let chunk = length.min(zeros.len());
        write(address, &zeros[..chunk])?;
        address += chunk as u64;
        length -= chunk;
    }
    Ok(())
}

/// Linux `pagefault_disable` section: a fault on a user address inside it
/// fails the access instead of sleeping.
#[cfg(target_arch = "x86_64")]
struct NoFault;

#[cfg(target_arch = "x86_64")]
impl NoFault {
    #[inline]
    fn enter() -> Self {
        crate::arch::pagefault_disable();
        Self
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for NoFault {
    #[inline]
    fn drop(&mut self) {
        crate::arch::pagefault_enable();
    }
}

/// Read an aligned user `u32` without sleeping, so it is usable under a
/// spinlock (Linux `futex_get_value_locked`). `Fault` means the page is not
/// accessible right now: drop the lock, `read_value` the word to fault it in
/// or learn that it is really invalid, and retry.
#[inline]
pub fn read_u32_nofault(address: u64) -> Result<u32, VfsError> {
    if kernel_test_access() {
        return read_value(address);
    }
    if address & 3 != 0 || !UserAddressSpace::valid_range(address, 4) {
        return Err(VfsError::Fault);
    }
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        let _section = NoFault::enter();
        // SAFETY: validated, aligned user word; faults land in __ex_table.
        return unsafe { crate::arch::uaccess::get_user_u32(address) }.ok_or(VfsError::Fault);
    }
    let space = current_space()?;
    let space = space.try_lock().ok_or(VfsError::Fault)?;
    let mut bytes = [0u8; 4];
    space.read_bytes(address, &mut bytes)?;
    Ok(u32::from_ne_bytes(bytes))
}

/// `atomic_update_u32` without sleeping (Linux `futex_atomic_op_inuser`).
/// On `Fault`, drop the lock, make the word writable with `check`, and retry.
pub fn atomic_update_u32_nofault(
    address: u64,
    update: impl FnMut(u32) -> u32,
) -> Result<u32, VfsError> {
    if kernel_test_access() {
        return atomic_update_u32(address, update);
    }
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        let _section = NoFault::enter();
        return cmpxchg_loop(address, update);
    }
    let space = current_space()?;
    let mut space = space.try_lock().ok_or(VfsError::Fault)?;
    space.atomic_update_u32(address, update)
}

#[cfg(target_arch = "x86_64")]
fn cmpxchg_loop(address: u64, mut update: impl FnMut(u32) -> u32) -> Result<u32, VfsError> {
    if address & 3 != 0 || !UserAddressSpace::valid_range(address, 4) {
        return Err(VfsError::Fault);
    }
    // SAFETY: validated, aligned user word; __ex_table handles COW and faults.
    let mut old = unsafe { crate::arch::uaccess::get_user_u32(address) }.ok_or(VfsError::Fault)?;
    loop {
        // SAFETY: as above.
        match unsafe { crate::arch::uaccess::cmpxchg_u32_user(address, old, update(old)) } {
            Some((true, previous)) => return Ok(previous),
            Some((false, actual)) => old = actual,
            None => return Err(VfsError::Fault),
        }
    }
}

/// Linux `might_fault`: a user access may sleep to bring its page in, so it
/// must not run with interrupts masked, which every `SpinLock` guard does.
/// Such an access works while the page happens to be resident and fails with
/// EFAULT when it is not; report it on every run, not only the unlucky ones.
#[inline(always)]
#[track_caller]
fn might_fault() {
    #[cfg(any(debug_assertions, feature = "boot-self-test"))]
    if !crate::arch::irqs_enabled() && !kernel_test_access() && sched::current().is_some() {
        report_atomic_access(core::panic::Location::caller());
    }
}

#[cfg(any(debug_assertions, feature = "boot-self-test"))]
#[cold]
fn report_atomic_access(location: &core::panic::Location<'_>) {
    use core::sync::atomic::{AtomicU32, Ordering};
    static REPORTS: AtomicU32 = AtomicU32::new(0);
    if REPORTS.fetch_add(1, Ordering::Relaxed) < 32 {
        crate::kwarn!("bug: user access with interrupts masked at {location}");
    }
}

#[track_caller]
pub fn read_value<T: UserPod>(address: u64) -> Result<T, VfsError> {
    let mut value = core::mem::MaybeUninit::<T>::uninit();
    // SAFETY: UserPod admits all bit patterns; read initializes every byte.
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(value.as_mut_ptr() as *mut u8, core::mem::size_of::<T>())
    };
    read(address, bytes)?;
    Ok(unsafe { value.assume_init() })
}

#[track_caller]
pub fn write_value<T: UserPod>(address: u64, value: &T) -> Result<(), VfsError> {
    // SAFETY: UserPod forbids uninitialized padding in the ABI representation.
    let bytes = unsafe {
        core::slice::from_raw_parts(value as *const T as *const u8, core::mem::size_of::<T>())
    };
    write(address, bytes)
}

/// Atomically apply `update` to the aligned `u32` at user `address` and
/// return the previous value (the futex "fetch-and-op" primitive).
#[track_caller]
pub fn atomic_update_u32(
    address: u64,
    mut update: impl FnMut(u32) -> u32,
) -> Result<u32, VfsError> {
    might_fault();
    if address & 3 != 0 {
        return Err(VfsError::InvalidArgument);
    }
    if kernel_test_access() {
        check(address, 4, true)?;
        // SAFETY: kernel_test_scope guarantees a live, aligned kernel word.
        let word = unsafe { core::sync::atomic::AtomicU32::from_ptr(address as *mut u32) };
        let mut old = word.load(core::sync::atomic::Ordering::Relaxed);
        loop {
            match word.compare_exchange_weak(
                old,
                update(old),
                core::sync::atomic::Ordering::SeqCst,
                core::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(previous) => return Ok(previous),
                Err(current) => old = current,
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        return cmpxchg_loop(address, update);
    }
    prefault(address, 4, true)?;
    current_space()?.lock().atomic_update_u32(address, update)
}

#[track_caller]
pub fn read_vec(address: u64, length: usize, limit: usize) -> Result<Vec<u8>, VfsError> {
    if length > limit {
        return Err(VfsError::InvalidArgument);
    }
    let mut bytes = vec![0; length];
    read(address, &mut bytes)?;
    Ok(bytes)
}

/// Copy a NUL-terminated UTF-8 string into caller-provided storage (e.g. a
/// stack buffer for path lookups) without heap allocation.
#[track_caller]
pub fn string_into<'a>(address: u64, buf: &'a mut [u8]) -> Result<&'a str, VfsError> {
    might_fault();
    let limit = buf.len();
    if kernel_test_access() {
        if address == 0 {
            return Err(VfsError::Fault);
        }
        for (i, slot) in buf[..limit].iter_mut().enumerate() {
            let b = unsafe { (address as *const u8).add(i).read() };
            if b == 0 {
                return core::str::from_utf8(&buf[..i]).map_err(|_| VfsError::InvalidArgument);
            }
            *slot = b;
        }
        return Err(VfsError::NameTooLong);
    }
    if address == 0 || address >= UserAddressSpace::user_limit() {
        return Err(VfsError::Fault);
    }
    let avail = limit.min((UserAddressSpace::user_limit() - address) as usize);
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        let rc =
            unsafe { crate::arch::uaccess::strncpy_from_user(buf.as_mut_ptr(), address, avail) };
        if rc >= 0 {
            return core::str::from_utf8(&buf[..rc as usize])
                .map_err(|_| VfsError::InvalidArgument);
        }
        return Err(if rc == -1 || avail < limit {
            VfsError::Fault
        } else {
            VfsError::NameTooLong
        });
    }
    let space = current_space()?;
    let mut done = 0usize;
    while done < avail {
        let cur = address + done as u64;
        let page = cur & !4095;
        let chunk = (4096 - (cur as usize & 4095)).min(avail - done);
        if !resolve_fault(&space, page, false, false)? {
            return Err(VfsError::Fault);
        }
        if let Some(len) = space
            .lock()
            .read_cstr_page(cur, &mut buf[done..done + chunk])?
        {
            return core::str::from_utf8(&buf[..done + len]).map_err(|_| VfsError::InvalidArgument);
        }
        done += chunk;
    }
    Err(if avail < limit {
        VfsError::Fault
    } else {
        VfsError::NameTooLong
    })
}

/// Longest pathname a system call takes, with its terminator (Linux
/// `PATH_MAX`).
pub const PATH_MAX: usize = 4096;

/// Storage for a pathname from user space, which seldom needs the heap.
pub struct UserPath {
    inline: [u8; 256],
    long: String,
}

impl UserPath {
    pub fn new() -> Self {
        Self {
            inline: [0; 256],
            long: String::new(),
        }
    }

    pub fn read(&mut self, address: u64) -> Result<&str, VfsError> {
        match string_into(address, &mut self.inline) {
            Err(VfsError::NameTooLong) => {
                self.long = string(address, PATH_MAX)?;
                Ok(&self.long)
            }
            Err(error) => Err(error),
            // Looked up again because of the borrow in the first arm.
            Ok(path) => {
                let length = path.len();
                core::str::from_utf8(&self.inline[..length]).map_err(|_| VfsError::InvalidArgument)
            }
        }
    }
}

#[track_caller]
pub fn string(address: u64, limit: usize) -> Result<String, VfsError> {
    String::from_utf8(c_string(address, limit)?).map_err(|_| VfsError::InvalidArgument)
}

#[track_caller]
pub fn c_string(address: u64, limit: usize) -> Result<Vec<u8>, VfsError> {
    might_fault();
    if kernel_test_access() {
        if address == 0 {
            return Err(VfsError::Fault);
        }
        let mut result = Vec::new();
        for index in 0..limit {
            let byte = unsafe { (address as *const u8).add(index).read() };
            if byte == 0 {
                return Ok(result);
            }
            result.push(byte);
        }
        return Err(VfsError::NameTooLong);
    }
    if address == 0 || address >= UserAddressSpace::user_limit() {
        return Err(VfsError::Fault);
    }
    let avail = limit.min((UserAddressSpace::user_limit() - address) as usize);
    #[cfg(target_arch = "x86_64")]
    if fast_user_active() {
        let mut stack = [0u8; 256];
        let probe = avail.min(stack.len());
        let rc =
            unsafe { crate::arch::uaccess::strncpy_from_user(stack.as_mut_ptr(), address, probe) };
        if rc >= 0 {
            return Ok(stack[..rc as usize].to_vec());
        }
        if rc == -1 {
            return Err(VfsError::Fault);
        }
        if avail <= probe {
            return Err(if avail < limit {
                VfsError::Fault
            } else {
                VfsError::NameTooLong
            });
        }
        let mut buf = vec![0u8; avail];
        let rc =
            unsafe { crate::arch::uaccess::strncpy_from_user(buf.as_mut_ptr(), address, avail) };
        if rc >= 0 {
            buf.truncate(rc as usize);
            return Ok(buf);
        }
        return Err(if rc == -1 || avail < limit {
            VfsError::Fault
        } else {
            VfsError::NameTooLong
        });
    }
    let space = current_space()?;
    let mut result = Vec::new();
    let mut done = 0usize;
    let mut page_buf = [0u8; 4096];
    while done < avail {
        let cur = address + done as u64;
        let page = cur & !4095;
        let chunk = (4096 - (cur as usize & 4095)).min(avail - done);
        if !resolve_fault(&space, page, false, false)? {
            return Err(VfsError::Fault);
        }
        match space.lock().read_cstr_page(cur, &mut page_buf[..chunk])? {
            Some(len) => {
                result.extend_from_slice(&page_buf[..len]);
                return Ok(result);
            }
            None => {
                result.extend_from_slice(&page_buf[..chunk]);
                done += chunk;
            }
        }
    }
    Err(if avail < limit {
        VfsError::Fault
    } else {
        VfsError::NameTooLong
    })
}

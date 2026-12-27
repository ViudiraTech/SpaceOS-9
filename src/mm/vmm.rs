/*
 *
 *       src/mm/vmm.rs
 *       Geometry-aware kernel virtual reservations and page mappings
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::{
    arch,
    mm::pmm::{self, PAGE_SIZE},
    sync::SpinLock,
};

const ENTRIES_PER_TABLE: usize = 512;
/// Root of the kernel's page tables, zero before `init`.
static ROOT: AtomicU64 = AtomicU64::new(0);
static VMM: SpinLock<State> = SpinLock::new(State::empty());

struct State {
    root: u64,
    base: u64,
    next: u64,
    limit: u64,
    geometry: arch::paging::Geometry,
}

impl State {
    const fn empty() -> Self {
        Self {
            root: 0,
            base: 0,
            next: 0,
            limit: 0,
            geometry: arch::paging::Geometry {
                levels: 4,
                virtual_bits: 48,
                physical_bits: 48,
            },
        }
    }
}

/// An exclusively reserved subrange of an architecture-sized kernel slot.
/// Each page can be populated once. Keeping the mapping monotonic avoids
/// cross-CPU TLB invalidation until an IPI shootdown implementation exists.
#[derive(Clone, Copy)]
pub struct Region {
    base: u64,
    pages: usize,
}

impl Region {
    pub fn base(&self) -> u64 {
        self.base
    }
    pub fn pages(&self) -> usize {
        self.pages
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    NotReady,
    OutOfMemory,
    OutOfRange,
    AlreadyMapped,
    Unaligned,
    InvalidPhysicalAddress,
    MalformedTable,
}

pub fn init() {
    let mut state = VMM.lock();
    assert_eq!(state.root, 0, "VMM initialized twice");
    let geometry = arch::paging_geometry();
    let boot_root = arch::page_root();
    let root = pmm::alloc(1).expect("root page table allocation failed");
    let source = pmm::phys_to_virt(boot_root) as *const u64;
    let target = pmm::phys_to_virt(root) as *mut u64;
    // SAFETY: source is the active Limine root and target is a new page frame;
    // their 4096-byte ranges cannot overlap.
    unsafe { core::ptr::copy_nonoverlapping(source, target, ENTRIES_PER_TABLE) }
    let slot = (256..511)
        .find(|&index| {
            // SAFETY: the copied root frame contains exactly 512 entries.
            unsafe { target.add(index).read_volatile() == 0 }
        })
        .expect("no free kernel virtual slot");
    let base = geometry.slot_base(slot);
    // Publish the slot's next-level table now. User address spaces copy the
    // kernel half of the root when they are created, so a link added to the
    // root later (a module or kernel stack mapped after the first process)
    // would be missing from every existing address space. Everything below
    // this table is shared, so later mappings appear everywhere.
    let slot_table = pmm::alloc(1).expect("kernel slot table allocation failed");
    // SAFETY: the frame is private until linked below; `target` is the new
    // root and `slot` indexes one of its 512 entries.
    unsafe {
        core::ptr::write_bytes(
            pmm::phys_to_virt(slot_table) as *mut u8,
            0,
            PAGE_SIZE as usize,
        );
        target.add(slot).write_volatile(arch::pte_table(slot_table));
    }
    state.geometry = geometry;
    state.root = root;
    state.base = base;
    state.next = base;
    state.limit = base
        .checked_add(geometry.slot_bytes())
        .expect("virtual slot overflow");
    #[cfg(target_arch = "aarch64")]
    arch::setup_device_memory();
    #[cfg(target_arch = "x86_64")]
    {
        arch::globalize_kernel_half(root);
        arch::setup_memory_protection();
    }
    arch::set_page_root(root);
    ROOT.store(root, Ordering::Release);
}

pub fn root() -> Option<u64> {
    Some(ROOT.load(Ordering::Acquire)).filter(|&root| root != 0)
}

pub fn reserve(pages: usize) -> Result<Region, MapError> {
    if pages == 0 {
        return Err(MapError::OutOfRange);
    }
    let mut state = VMM.lock();
    if state.root == 0 {
        return Err(MapError::NotReady);
    }
    let length = (pages as u64)
        .checked_mul(PAGE_SIZE)
        .ok_or(MapError::OutOfRange)?;
    let end = state.next.checked_add(length).ok_or(MapError::OutOfRange)?;
    if end > state.limit {
        return Err(MapError::OutOfRange);
    }
    let region = Region {
        base: state.next,
        pages,
    };
    state.next = end;
    Ok(region)
}

pub fn map(region: Region, index: usize, physical: u64, device: bool) -> Result<(), MapError> {
    if index >= region.pages {
        return Err(MapError::OutOfRange);
    }
    if !physical.is_multiple_of(PAGE_SIZE) {
        return Err(MapError::Unaligned);
    }
    let virtual_address = region.base + index as u64 * PAGE_SIZE;
    let state = VMM.lock();
    if state.root == 0 {
        return Err(MapError::NotReady);
    }
    if virtual_address < state.base || virtual_address >= state.next {
        return Err(MapError::OutOfRange);
    }
    if !state.geometry.valid_physical(physical) {
        return Err(MapError::InvalidPhysicalAddress);
    }
    install_mapping(&state, virtual_address, arch::pte_leaf(physical, device))
}

/// Install a leaf mapping for a page. The caller holds the VMM lock and has
/// already validated the address and physical range.
fn install_mapping(state: &State, virtual_address: u64, leaf_entry: u64) -> Result<(), MapError> {
    let mut table = state.root;
    // Build missing descendants privately, then publish a single link only
    // after every allocation succeeds. OOM leaves no visible partial mapping.
    for level in (1..state.geometry.levels).rev() {
        let entry = entry_ptr(table, virtual_address, level);
        // SAFETY: VMM owns this hierarchy and its lock excludes PTE writers.
        let value = unsafe { entry.read_volatile() };
        if arch::pte_present(value) {
            if !arch::pte_is_table(value, level) {
                return Err(MapError::MalformedTable);
            }
            table = arch::pte_phys(value);
            continue;
        }
        let mut frames = [0u64; 3];
        for i in 0..level {
            let Some(frame) = pmm::alloc(1) else {
                for &allocated in &frames[..i] {
                    pmm::free(allocated, 1).expect("page table rollback failed");
                }
                return Err(MapError::OutOfMemory);
            };
            frames[i] = frame;
            // SAFETY: the frame is private until the parent link is published.
            unsafe {
                core::ptr::write_bytes(pmm::phys_to_virt(frame) as *mut u8, 0, PAGE_SIZE as usize)
            };
        }
        for i in 0..level - 1 {
            // SAFETY: link private, initialized descendant tables.
            unsafe {
                entry_ptr(frames[i], virtual_address, level - i - 1)
                    .write_volatile(arch::pte_table(frames[i + 1]))
            };
        }
        // SAFETY: the leaf is in a fresh, exclusively owned table.
        unsafe { entry_ptr(frames[level - 1], virtual_address, 0).write_volatile(leaf_entry) };
        core::sync::atomic::fence(Ordering::Release);
        // SAFETY: publish the completed hierarchy while holding the VMM lock.
        unsafe { entry.write_volatile(arch::pte_table(frames[0])) };
        arch::flush_table(virtual_address);
        return Ok(());
    }
    let leaf = entry_ptr(table, virtual_address, 0);
    // SAFETY: the existing leaf table is protected by the VMM lock.
    if arch::pte_present(unsafe { leaf.read_volatile() }) {
        return Err(MapError::AlreadyMapped);
    }
    // SAFETY: exclusively publish this newly populated page.
    unsafe { leaf.write_volatile(leaf_entry) }
    arch::flush_page(virtual_address);
    Ok(())
}

/// True when the kernel page tables resolve `virtual_address` to any leaf,
/// including a huge mapping at an intermediate level.
pub fn is_mapped(virtual_address: u64) -> bool {
    let state = VMM.lock();
    if state.root == 0 {
        return false;
    }
    let mut table = state.root;
    for level in (1..state.geometry.levels).rev() {
        // SAFETY: the kernel root is owned by the VMM and this walk only reads.
        let value = unsafe { entry_ptr(table, virtual_address, level).read_volatile() };
        if !arch::pte_present(value) {
            return false;
        }
        if !arch::pte_is_table(value, level) {
            return true;
        }
        table = arch::pte_phys(value);
    }
    // SAFETY: the leaf table is reachable from the kernel root.
    arch::pte_present(unsafe { entry_ptr(table, virtual_address, 0).read_volatile() })
}

/// `is_mapped` for the panic report, which cannot wait for the lock: walks the
/// tables of this CPU, whose kernel half is the same in all of them.
pub fn mapped_lockless(virtual_address: u64) -> bool {
    // User addresses are never of interest there.
    if virtual_address >> 63 == 0 {
        return false;
    }
    let geometry = arch::paging_geometry();
    let mut table = arch::page_root();
    for level in (0..geometry.levels).rev() {
        // SAFETY: page tables are in the direct map and this walk only reads.
        let value = unsafe { entry_ptr(table, virtual_address, level).read_volatile() };
        if !arch::pte_present(value) {
            return false;
        }
        if level == 0 || !arch::pte_is_table(value, level) {
            return true;
        }
        table = arch::pte_phys(value);
    }
    false
}

/// Map a contiguous physical run into the higher half outside the managed
/// VMM slot. Module text and data live here so code can be placed within the
/// architecture's relocation range. Page-table frames stay owned by the VMM;
/// leaf frames stay owned by the caller and are released by `unmap`.
pub fn map_kernel(
    virtual_address: u64,
    physical: u64,
    pages: usize,
    prot: arch::paging::KernelProt,
) -> Result<(), MapError> {
    map_kernel_inner(virtual_address, physical, pages, prot)?;
    arch::tlb_shootdown(virtual_address, pages);
    Ok(())
}

/// `map_kernel` for a range that is known to be unmapped (freshly reserved,
/// or unmapped with a completed shootdown). No CPU can cache a translation
/// for it, so only the architecture's publication barrier is needed instead
/// of an IPI shootdown; installing over a present leaf still fails.
pub fn map_kernel_new(
    virtual_address: u64,
    physical: u64,
    pages: usize,
    prot: arch::paging::KernelProt,
) -> Result<(), MapError> {
    map_kernel_inner(virtual_address, physical, pages, prot)?;
    arch::publish_new_mapping(virtual_address, pages);
    Ok(())
}

fn map_kernel_inner(
    virtual_address: u64,
    physical: u64,
    pages: usize,
    prot: arch::paging::KernelProt,
) -> Result<(), MapError> {
    if pages == 0 {
        return Err(MapError::OutOfRange);
    }
    if !virtual_address.is_multiple_of(PAGE_SIZE) || !physical.is_multiple_of(PAGE_SIZE) {
        return Err(MapError::Unaligned);
    }
    let state = VMM.lock();
    if state.root == 0 {
        return Err(MapError::NotReady);
    }
    if (virtual_address >> (state.geometry.virtual_bits - 1)) & 1 == 0 {
        return Err(MapError::OutOfRange);
    }
    let mut installed = 0usize;
    for index in 0..pages {
        let va = virtual_address + index as u64 * PAGE_SIZE;
        let pa = physical + index as u64 * PAGE_SIZE;
        if !state.geometry.valid_physical(pa) {
            break;
        }
        match install_mapping(&state, va, arch::pte_kernel(pa, prot)) {
            Ok(()) => installed += 1,
            Err(error) => {
                for rollback in 0..installed {
                    clear_mapping(&state, virtual_address + rollback as u64 * PAGE_SIZE);
                }
                return Err(error);
            }
        }
    }
    if installed != pages {
        for rollback in 0..installed {
            clear_mapping(&state, virtual_address + rollback as u64 * PAGE_SIZE);
        }
        return Err(MapError::InvalidPhysicalAddress);
    }
    drop(state);
    Ok(())
}

/// Clear `pages` leaves installed by `map_kernel` without releasing their
/// backing frames; the module loader still owns every frame.
pub fn unmap_kernel(virtual_address: u64, pages: usize) -> Result<(), MapError> {
    if pages == 0 {
        return Err(MapError::OutOfRange);
    }
    if !virtual_address.is_multiple_of(PAGE_SIZE) {
        return Err(MapError::Unaligned);
    }
    let state = VMM.lock();
    if state.root == 0 {
        return Err(MapError::NotReady);
    }
    for index in 0..pages {
        clear_mapping(&state, virtual_address + index as u64 * PAGE_SIZE);
    }
    drop(state);
    arch::tlb_shootdown(virtual_address, pages);
    Ok(())
}

/// Clear one leaf without releasing its physical page. Used to roll back a
/// partially installed module image; the caller still owns every frame.
fn clear_mapping(state: &State, virtual_address: u64) {
    let mut table = state.root;
    for level in (1..state.geometry.levels).rev() {
        // SAFETY: VMM lock excludes concurrent writers.
        let value = unsafe { entry_ptr(table, virtual_address, level).read_volatile() };
        if !arch::pte_present(value) || !arch::pte_is_table(value, level) {
            return;
        }
        table = arch::pte_phys(value);
    }
    let leaf = entry_ptr(table, virtual_address, 0);
    // SAFETY: the leaf was installed by this VMM and the lock is held.
    if arch::pte_present(unsafe { leaf.read_volatile() }) {
        unsafe { leaf.write_volatile(0) };
        arch::flush_page(virtual_address);
    }
}

pub fn translate(virtual_address: u64) -> Option<u64> {
    let state = VMM.lock();
    if state.root == 0 || virtual_address < state.base || virtual_address >= state.next {
        return None;
    }
    let mut table = state.root;
    for level in (1..state.geometry.levels).rev() {
        let value = unsafe { entry_ptr(table, virtual_address, level).read_volatile() };
        if !arch::pte_is_table(value, level) {
            return None;
        }
        table = arch::pte_phys(value);
    }
    let leaf = unsafe { entry_ptr(table, virtual_address, 0).read_volatile() };
    arch::pte_present(leaf).then(|| arch::pte_phys(leaf) + virtual_address % PAGE_SIZE)
}

pub fn map_device_page(physical: u64) -> Result<u64, MapError> {
    if !arch::paging_geometry().valid_physical(physical) {
        return Err(MapError::InvalidPhysicalAddress);
    }
    let region = reserve(1)?;
    map(region, 0, physical & !(PAGE_SIZE - 1), true)?;
    Ok(region.base + physical % PAGE_SIZE)
}

pub fn map_device_range(physical: u64, length: usize) -> Result<u64, MapError> {
    if length == 0 {
        return Err(MapError::OutOfRange);
    }
    let offset = physical % PAGE_SIZE;
    let base_phys = physical & !(PAGE_SIZE - 1);
    let end = physical
        .checked_add(length as u64 - 1)
        .ok_or(MapError::OutOfRange)?;
    if !arch::paging_geometry().valid_physical(end) {
        return Err(MapError::InvalidPhysicalAddress);
    }
    let span = (length as u64)
        .checked_add(offset)
        .ok_or(MapError::OutOfRange)?;
    let pages = span.div_ceil(PAGE_SIZE) as usize;
    let region = reserve(pages)?;
    for i in 0..pages {
        map(region, i, base_phys + (i as u64 * PAGE_SIZE), true)?;
    }
    Ok(region.base + offset)
}

pub fn unmap(virtual_address: u64, pages: usize) -> Result<(), MapError> {
    if pages == 0 {
        return Err(MapError::OutOfRange);
    }
    if !virtual_address.is_multiple_of(PAGE_SIZE) {
        return Err(MapError::Unaligned);
    }
    let state = VMM.lock();
    if state.root == 0 {
        return Err(MapError::NotReady);
    }
    let mut freed_frames = Vec::new();
    for page_idx in 0..pages {
        let va = virtual_address + (page_idx as u64) * PAGE_SIZE;
        let mut table = state.root;
        let mut missing = false;
        for level in (1..state.geometry.levels).rev() {
            let entry = entry_ptr(table, va, level);
            let value = unsafe { entry.read_volatile() };
            if !arch::pte_present(value) || !arch::pte_is_table(value, level) {
                missing = true;
                break;
            }
            table = arch::pte_phys(value);
        }
        if !missing {
            let leaf = entry_ptr(table, va, 0);
            let value = unsafe { leaf.read_volatile() };
            if arch::pte_present(value) {
                unsafe { leaf.write_volatile(0) };
                freed_frames.push(arch::pte_phys(value));
            }
        }
    }
    drop(state);
    arch::tlb_shootdown(virtual_address, pages);
    for phys in freed_frames {
        let _ = pmm::free(phys, 1);
    }
    Ok(())
}

pub fn protect(
    virtual_address: u64,
    pages: usize,
    user: bool,
    writable: bool,
    device: bool,
) -> Result<(), MapError> {
    if pages == 0 {
        return Err(MapError::OutOfRange);
    }
    if !virtual_address.is_multiple_of(PAGE_SIZE) {
        return Err(MapError::Unaligned);
    }
    let state = VMM.lock();
    if state.root == 0 {
        return Err(MapError::NotReady);
    }
    for page_idx in 0..pages {
        let va = virtual_address + (page_idx as u64) * PAGE_SIZE;
        let mut table = state.root;
        let mut missing = false;
        for level in (1..state.geometry.levels).rev() {
            let entry = entry_ptr(table, va, level);
            let value = unsafe { entry.read_volatile() };
            if !arch::pte_present(value) || !arch::pte_is_table(value, level) {
                missing = true;
                break;
            }
            table = arch::pte_phys(value);
        }
        if !missing {
            let leaf = entry_ptr(table, va, 0);
            let value = unsafe { leaf.read_volatile() };
            if arch::pte_present(value) {
                let phys = arch::pte_phys(value);
                let mut new_pte = arch::pte_leaf(phys, device);
                #[cfg(target_arch = "x86_64")]
                {
                    if !writable {
                        new_pte &= !(1 << 1);
                    }
                    if user {
                        new_pte |= 1 << 2;
                    }
                }
                #[cfg(target_arch = "aarch64")]
                {
                    if !writable {
                        new_pte |= 1 << 7;
                    }
                    if user {
                        new_pte |= 1 << 6;
                    }
                }
                #[cfg(target_arch = "riscv64")]
                {
                    if !writable {
                        new_pte &= !(1 << 2);
                    }
                    if user {
                        new_pte |= 1 << 4;
                    }
                }
                unsafe { leaf.write_volatile(new_pte) };
            }
        }
    }
    drop(state);
    arch::tlb_shootdown(virtual_address, pages);
    Ok(())
}

fn entry_ptr(table: u64, virtual_address: u64, level: usize) -> *mut u64 {
    let shift = 12 + level * 9;
    let index = ((virtual_address >> shift) & 0x1ff) as usize;
    (pmm::phys_to_virt(table) as *mut u64).wrapping_add(index)
}

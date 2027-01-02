/*
 *
 *       src/user/address_space.rs
 *       Isolated user virtual address space management and translation tables
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Architecture-aware user virtual address space management.
//!
//! Kernel higher-half tables are shared across all address spaces, while the
//! canonical lower-half is private to each user process.
//!
//! An address space is a set of `Vma`s, which say what may be accessed and
//! where contents come from, and the hardware page tables, which are the only
//! record of the pages that are resident. Every resident page lies in a VMA.

use super::pte;
use crate::ipc::userfaultfd::Queue as FaultQueue;
use crate::vfs::{Inode, VfsError};
use crate::{
    arch,
    mm::{pmm, vmm},
    sync::Mutex,
};
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

pub const PAGE_SIZE: u64 = 4096;
pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;
pub const PROT_ALL: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;
const MAX_MAPPING: u64 = 64 * 1024 * 1024 * 1024;
/// Lowest address `find_free` returns.
const MMAP_BASE: u64 = 0x4000_0000;
/// Bytes one last-level table maps.
const TABLE_SPAN: u64 = 512 * PAGE_SIZE;

#[derive(Clone)]
pub struct ProcessImage {
    pub code: (u64, u64),
    pub data: (u64, u64),
    pub initial_sp: u64,
    pub arg_start: u64,
    pub env_start: u64,
    pub stack_base: u64,
    pub executable: String,
    pub argv: Vec<u8>,
    pub environ: Vec<u8>,
    pub auxv: Vec<u8>,
}

/// Where the pages of a VMA come from.
#[derive(Clone)]
enum Backing {
    /// Private zero-filled memory.
    Anonymous,
    /// Private copy of a file from `offset` on.
    Private { file: Arc<dyn Inode>, offset: u64 },
    /// The file's own pages, mapped on first access.
    Shared {
        file: Arc<dyn Inode>,
        offset: u64,
        _writable: Option<Arc<crate::ipc::memfd::WritableMapping>>,
    },
    /// Pages mapped in advance that `owner` keeps alive. `alias` is where the
    /// kernel can access the start of the range: `None` for RAM, reached
    /// through the direct map, and zero for memory it cannot access.
    Device {
        owner: Arc<dyn Inode>,
        alias: Option<u64>,
    },
    /// Permanent kernel pages, such as the vDSO.
    Special,
}

impl Backing {
    /// Backing of the part that starts `distance` bytes later.
    fn advanced(&self, distance: u64) -> Self {
        let mut result = self.clone();
        match &mut result {
            Self::Private { offset, .. } | Self::Shared { offset, .. } => {
                *offset = offset.wrapping_add(distance);
            }
            Self::Device {
                alias: Some(alias), ..
            } if *alias != 0 => *alias += distance,
            _ => {}
        }
        result
    }

    /// Whether `next` continues this one `length` bytes after its start.
    fn continued_by(&self, length: u64, next: &Self) -> bool {
        match (self, next) {
            (Self::Anonymous, Self::Anonymous) | (Self::Special, Self::Special) => true,
            (
                Self::Private { file, offset },
                Self::Private {
                    file: next_file,
                    offset: next_offset,
                },
            )
            | (
                Self::Shared { file, offset, .. },
                Self::Shared {
                    file: next_file,
                    offset: next_offset,
                    ..
                },
            ) => same_inode(file, next_file) && offset.wrapping_add(length) == *next_offset,
            (
                Self::Device { owner, alias },
                Self::Device {
                    owner: next_owner,
                    alias: next_alias,
                },
            ) => {
                same_inode(owner, next_owner)
                    && match (alias, next_alias) {
                        (Some(0), Some(0)) | (None, None) => true,
                        (Some(alias), Some(next)) => *alias != 0 && alias + length == *next,
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    /// Private pages belong to this address space and are copied on write.
    fn is_private(&self) -> bool {
        matches!(self, Self::Anonymous | Self::Private { .. })
    }

    /// Whether other address spaces see writes to these pages.
    fn is_shared(&self) -> bool {
        matches!(self, Self::Shared { .. } | Self::Device { .. })
    }

    fn inode(&self) -> Option<&Arc<dyn Inode>> {
        match self {
            Self::Private { file, .. } | Self::Shared { file, .. } => Some(file),
            Self::Device { owner, .. } => Some(owner),
            Self::Anonymous | Self::Special => None,
        }
    }
}

fn same_inode(a: &Arc<dyn Inode>, b: &Arc<dyn Inode>) -> bool {
    core::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// A range of addresses with equal permissions and one backing (Linux
/// `vm_area_struct`), keyed by its start.
use crate::mm::commit;
#[derive(Clone)]
struct Vma {
    accounted: bool,
    noreserve: bool,
    faults: alloc::sync::Weak<FaultQueue>,
    locked: bool,
    dont_fork: bool,
    wipe_on_fork: bool,
    dont_dump: bool,
    end: u64,
    prot: u32,
    /// Most that `mprotect` may grant.
    max_prot: u32,
    backing: Backing,
}

impl Vma {
    fn is_data(&self) -> bool {
        self.backing.is_private() && self.prot & PROT_WRITE != 0 && self.prot & PROT_EXEC == 0
    }
    fn continued_by(&self, start: u64, next_start: u64, next: &Self) -> bool {
        self.end == next_start
            && self.accounted == next.accounted
            && self.noreserve == next.noreserve
            && self.faults.ptr_eq(&next.faults)
            && self.locked == next.locked
            && self.dont_fork == next.dont_fork
            && self.wipe_on_fork == next.wipe_on_fork
            && self.dont_dump == next.dont_dump
            && self.prot == next.prot
            && self.max_prot == next.max_prot
            && self.backing.continued_by(next_start - start, &next.backing)
    }

    /// Kernel address of a resident page.
    fn kernel_address(&self, start: u64, page: u64, entry: u64) -> Option<*mut u8> {
        match self.backing {
            Backing::Device { alias: Some(0), .. } => None,
            Backing::Device {
                alias: Some(alias), ..
            } => Some((alias + (page - start)) as *mut u8),
            _ => Some(pmm::phys_to_virt(pte::physical(entry)) as *mut u8),
        }
    }
}

/// What a fault handler must do without the lock.
pub enum FaultWork {
    /// The page is there now, or already was.
    Done,
    /// No mapping allows this access.
    Violation,
    /// Get the page of `file` at `offset`, then call `finish_file_fault`.
    ReadFile { file: Arc<dyn Inode>, offset: u64 },
    /// Ask `file` to install its page.
    MapShared {
        file: Arc<dyn Inode>,
        page: u64,
        offset: u64,
        prot: u32,
    },
}

pub struct UserAddressSpace {
    /// In an `Arc` so that the context switch can use it without the lock.
    context: Arc<arch::MmContext>,
    vmas: BTreeMap<u64, Vma>,
    total_vm: u64,
    data_vm: u64,
    /// Everything from `MMAP_BASE` up to here is mapped, so `find_free` need
    /// not look there.
    packed_end: u64,
    /// Number of nonzero leaf entries.
    resident: usize,
    // Private PTEs still referencing a file cache page, excluding COW copies.
    file_pages: alloc::collections::BTreeSet<u64>,
    peak_resident: usize,
    pub(crate) private_barrier: bool,
    pub(crate) future_lock: u32,
    // Disjoint half-open intervals survive page faults and VMA splits.
    sealed: BTreeMap<u64, u64>,
    pub brk_base: u64,
    pub brk: u64,
    pub image: Option<ProcessImage>,
    /// Keeps the running program from being written to (Linux `mm->exe_file`).
    pub executable_file: Option<Arc<crate::vfs::DenyWrite>>,
}

/// Nonzero leaf entries of a range in ascending order: page, location, value.
///
/// Holds no borrow, so that the caller can change the entries it is given. The
/// caller has the address space locked, which keeps the tables in place: they
/// are only freed with it.
struct Leaves {
    root: u64,
    cursor: u64,
    end: u64,
    table: *mut u64,
}

impl Leaves {
    /// Last-level table for `address`, or the size of the hole there.
    fn table(root: u64, address: u64) -> Result<*mut u64, u64> {
        let mut table = root;
        for level in (1..arch::paging_geometry().levels).rev() {
            // SAFETY: `table` is a live table of this address space.
            let entry = unsafe { entry_pointer(table, address, level).read_volatile() };
            if !arch::pte_present(entry) {
                return Err(1 << (12 + level * 9));
            }
            table = arch::pte_phys(entry);
        }
        Ok(pmm::phys_to_virt(table) as *mut u64)
    }
}

impl Iterator for Leaves {
    type Item = (u64, *mut u64, u64);

    fn next(&mut self) -> Option<Self::Item> {
        while self.cursor < self.end {
            if self.table.is_null() || self.cursor.is_multiple_of(TABLE_SPAN) {
                match Self::table(self.root, self.cursor) {
                    Ok(table) => self.table = table,
                    Err(hole) => {
                        self.table = core::ptr::null_mut();
                        self.cursor = (self.cursor & !(hole - 1)) + hole;
                        continue;
                    }
                }
            }
            let page = self.cursor;
            self.cursor += PAGE_SIZE;
            // SAFETY: the table has 512 entries.
            let leaf = unsafe { self.table.add((page / PAGE_SIZE % 512) as usize) };
            let entry = unsafe { leaf.read_volatile() };
            if entry != 0 {
                return Some((page, leaf, entry));
            }
        }
        None
    }
}

fn entry_pointer(table: u64, address: u64, level: usize) -> *mut u64 {
    let index = ((address >> (12 + level * 9)) & 511) as usize;
    (pmm::phys_to_virt(table) as *mut u64).wrapping_add(index)
}

/// Pages taken out of the page tables, whose frames are released once no TLB
/// refers to them any more (Linux `mmu_gather`).
struct Gather<'a> {
    context: &'a arch::MmContext,
    frames: Vec<u64>,
    start: u64,
    end: u64,
}

impl<'a> Gather<'a> {
    const BATCH: usize = 512;

    fn new(context: &'a arch::MmContext) -> Self {
        Self {
            context,
            frames: Vec::new(),
            start: u64::MAX,
            end: 0,
        }
    }

    /// Note that `entry` no longer maps `page`.
    fn add(&mut self, page: u64, entry: u64) {
        self.start = self.start.min(page);
        self.end = page + PAGE_SIZE;
        if !pte::owned(entry) {
            return;
        }
        if self.frames.len() == self.frames.capacity()
            && (self.frames.len() >= Self::BATCH
                || self.frames.try_reserve(self.frames.len().max(16)).is_err())
        {
            self.flush();
            self.start = page;
            self.end = page + PAGE_SIZE;
        }
        if self.frames.capacity() == 0 {
            // No memory at all for the list: go page by page.
            self.context.flush(page, 1);
            let _ = pmm::release(pte::physical(entry), 1);
        } else {
            self.frames.push(pte::physical(entry));
        }
    }

    fn flush(&mut self) {
        if self.start >= self.end {
            return;
        }
        self.context
            .flush(self.start, ((self.end - self.start) / PAGE_SIZE) as usize);
        for frame in self.frames.drain(..) {
            let _ = pmm::release(frame, 1);
        }
        self.start = u64::MAX;
        self.end = 0;
    }
}

impl Drop for Gather<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Hardware permissions for a private or other page: a private frame that
/// anyone else still refers to is mapped read-only and copied on write.
fn effective_prot(vma: &Vma, entry_or_frame: u64, is_entry: bool) -> u32 {
    let frame = if is_entry {
        pte::physical(entry_or_frame)
    } else {
        entry_or_frame
    };
    if vma.prot & PROT_WRITE != 0
        && vma.backing.is_private()
        && pmm::refcount(frame).map_or(true, |count| count > 1)
    {
        vma.prot & !PROT_WRITE
    } else {
        vma.prot
    }
}

impl UserAddressSpace {
    pub fn new() -> Result<Self, &'static str> {
        let root = pmm::alloc(1).ok_or("failed to allocate user root page table")?;
        let table = pmm::phys_to_virt(root) as *mut u64;
        // SAFETY: a fresh frame.
        unsafe { core::ptr::write_bytes(table, 0, 512) };
        // On x86_64 and RISC-V, share the kernel's half of the root.
        #[cfg(not(target_arch = "aarch64"))]
        {
            let kernel_root = vmm::root().ok_or("kernel VMM root unavailable")?;
            let kernel_table = pmm::phys_to_virt(kernel_root) as *const u64;
            // SAFETY: both are tables of 512 entries.
            unsafe {
                core::ptr::copy_nonoverlapping(kernel_table.add(256), table.add(256), 256);
            }
        }
        #[cfg(target_arch = "aarch64")]
        vmm::root().ok_or("kernel VMM root unavailable")?;
        Ok(Self {
            context: Arc::new(arch::MmContext::new(root)),
            vmas: BTreeMap::new(),
            total_vm: 0,
            data_vm: 0,
            packed_end: MMAP_BASE,
            resident: 0,
            file_pages: Default::default(),
            peak_resident: 0,
            private_barrier: false,
            future_lock: 0,
            sealed: BTreeMap::new(),
            brk_base: 0x2000_0000,
            brk: 0x2000_0000,
            image: None,
            executable_file: None,
        })
    }

    // ---- page tables ----------------------------------------------------

    fn leaves(&self, start: u64, end: u64) -> Leaves {
        Leaves {
            root: self.context.root(),
            cursor: start,
            end,
            table: core::ptr::null_mut(),
        }
    }

    /// Entry of `page`, zero if nothing is mapped.
    fn entry(&self, page: u64) -> u64 {
        self.leaves(page, page + PAGE_SIZE)
            .next()
            .map_or(0, |(_, _, entry)| entry)
    }

    /// Location of the leaf entry for `page`, creating its tables.
    fn leaf(&mut self, page: u64) -> Result<*mut u64, VfsError> {
        debug_assert!(page.is_multiple_of(PAGE_SIZE) && page < Self::user_limit());
        let mut table = self.context.root();
        for level in (1..arch::paging_geometry().levels).rev() {
            let pointer = entry_pointer(table, page, level);
            // SAFETY: a live table of this address space, which is locked.
            let entry = unsafe { pointer.read_volatile() };
            table = if arch::pte_present(entry) {
                arch::pte_phys(entry)
            } else {
                let frame = pmm::alloc(1).ok_or(VfsError::NoMemory)?;
                // SAFETY: a fresh frame, zeroed before the hardware sees it.
                unsafe {
                    core::ptr::write_bytes(pmm::phys_to_virt(frame) as *mut u8, 0, 4096);
                    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
                    pointer.write_volatile(make_user_table_entry(frame));
                }
                frame
            };
        }
        Ok(entry_pointer(table, page, 0))
    }

    /// Map `page`, which must be empty and inside a VMA. The entry takes over
    /// a reference to the frame if `owned`; on failure the caller keeps it.
    fn install(&mut self, page: u64, entry: u64) -> Result<(), VfsError> {
        let leaf = self.leaf(page)?;
        #[cfg(not(target_arch = "x86_64"))]
        if pte::executable(entry) {
            let kernel = pmm::phys_to_virt(pte::physical(entry)) as u64;
            arch::sync_instruction_cache(kernel, PAGE_SIZE as usize);
        }
        // SAFETY: a leaf of this locked address space.
        unsafe {
            if leaf.read_volatile() != 0 {
                return Err(VfsError::AlreadyExists);
            }
            leaf.write_volatile(entry);
        }
        self.resident += 1;
        self.peak_resident = self.peak_resident.max(self.resident);
        arch::publish_user_page(page);
        Ok(())
    }

    /// Map a zeroed frame at `page`.
    fn install_zeroed(&mut self, page: u64, prot: u32) -> Result<(), VfsError> {
        let frame = crate::mm::page_cache::alloc_user_frame()?;
        // SAFETY: a fresh frame.
        unsafe { core::ptr::write_bytes(pmm::phys_to_virt(frame) as *mut u8, 0, 4096) };
        self.install(page, pte::new(frame, prot, true, false))
            .inspect_err(|_| {
                let _ = pmm::free(frame, 1);
            })
    }

    /// Remove every resident page in the range.
    fn zap(&mut self, start: u64, end: u64) {
        let leaves = self.leaves(start, end);
        let mut gather = Gather::new(&self.context);
        for (page, leaf, entry) in leaves {
            // SAFETY: a leaf of this locked address space.
            unsafe { leaf.write_volatile(0) };
            self.file_pages.remove(&page);
            self.resident -= 1;
            gather.add(page, entry);
        }
    }

    // ---- VMAs -----------------------------------------------------------

    fn vma(&self, address: u64) -> Option<(u64, &Vma)> {
        let (&start, vma) = self.vmas.range(..=address).next_back()?;
        (address < vma.end).then_some((start, vma))
    }

    /// VMAs that overlap the range.
    fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &Vma)> {
        let first = self.vma(start).map_or(start, |(first, _)| first);
        self.vmas
            .range(first..end.max(first))
            .map(|(&start, vma)| (start, vma))
    }

    fn check_expansion(&self, bytes: u64, data: u64) -> Result<(), VfsError> {
        if let Some(task) = crate::sched::current() {
            let id = task.tgid();
            if (bytes != 0
                && self.total_vm.saturating_add(bytes) > crate::syscall::soft_limit(id, 9))
                || (data != 0
                    && self.data_vm.saturating_add(data) > crate::syscall::soft_limit(id, 2))
            {
                return Err(VfsError::NoMemory);
            }
        }
        Ok(())
    }
    fn remove_vma(&mut self, start: u64) -> Vma {
        let v = self.vmas.remove(&start).expect("existing VMA");
        self.total_vm -= v.end - start;
        if v.is_data() {
            self.data_vm -= v.end - start;
        }
        v
    }
    /// Add a VMA to a free range, joining it with its neighbours if they
    /// continue each other (Linux `vma_merge`).
    fn insert_vma(&mut self, mut start: u64, mut vma: Vma) {
        self.total_vm += vma.end - start;
        if vma.is_data() {
            self.data_vm += vma.end - start;
        }
        if start <= self.packed_end && vma.end > self.packed_end {
            self.packed_end = vma.end;
        }
        if let Some(next) = self.vmas.get(&vma.end)
            && vma.continued_by(start, vma.end, next)
        {
            let end = next.end;
            self.vmas.remove(&vma.end);
            vma.end = end;
        }
        if let Some((&previous_start, previous)) = self.vmas.range_mut(..start).next_back()
            && previous.continued_by(previous_start, start, &vma)
        {
            previous.end = vma.end;
            start = previous_start;
        } else {
            self.vmas.insert(start, vma);
        }
        // The range may close the gap before an existing neighbour.
        while self.packed_end >= start
            && let Some((_, next)) = self.vma(self.packed_end)
        {
            self.packed_end = next.end;
        }
    }

    /// Cut the VMA around `address` in two there.
    fn split_vma(&mut self, address: u64) {
        if let Some((start, vma)) = self.vma(address)
            && start < address
        {
            let right = Vma {
                backing: vma.backing.advanced(address - start),
                ..vma.clone()
            };
            self.vmas.insert(address, right);
            self.vmas.get_mut(&start).expect("just found").end = address;
        }
    }

    /// Take the VMAs of a range out. They must be dropped only after the pages
    /// are gone from every TLB, because their inodes may own the frames.
    fn take_vmas(&mut self, start: u64, end: u64) -> Vec<(u64, Vma)> {
        self.split_vma(start);
        self.split_vma(end);
        let mut taken = Vec::new();
        while let Some((&key, _)) = self.vmas.range(start..end).next() {
            taken.push((key, self.remove_vma(key)));
        }
        if !taken.is_empty() && self.packed_end > start {
            self.packed_end = start.max(MMAP_BASE);
        }
        taken
    }

    /// Change the VMAs of a range, which may split and join them.
    fn update_vmas(&mut self, start: u64, end: u64, change: impl Fn(&mut Vma)) {
        self.split_vma(start);
        self.split_vma(end);
        let keys: Vec<u64> = self.vmas.range(start..end).map(|(&key, _)| key).collect();
        for key in keys {
            let mut vma = self.remove_vma(key);
            change(&mut vma);
            self.insert_vma(key, vma);
        }
        // `end` may continue the last one without having been touched itself.
        if self.vmas.contains_key(&end) {
            let vma = self.remove_vma(end);
            self.insert_vma(end, vma);
        }
    }

    fn check_map_growth(&self, extra: usize) -> Result<(), VfsError> {
        let max = crate::vfs::procfs::MAX_MAP_COUNT.get() as usize;
        if extra != 0 && self.vmas.len() + extra > max {
            return Err(VfsError::NoMemory);
        }
        Ok(())
    }

    /// Number of VMAs that cutting at the ends of the range adds.
    fn splits(&self, start: u64, end: u64) -> usize {
        let cut = |address: u64| self.vma(address).is_some_and(|(start, _)| start < address);
        usize::from(cut(start)) + usize::from(cut(end))
    }

    // ---- fork and faults ------------------------------------------------

    /// Copy this address space for `fork`/`clone` without CLONE_VM.
    ///
    /// Private pages are shared read-only until either side writes. Pages of
    /// shared files are left out, since a fault finds them again; pages mapped
    /// in advance are copied, since nothing else could restore them.
    pub fn fork_copy(&mut self) -> Result<Self, &'static str> {
        let mut child = Self::new()?;
        for (&start, vma) in &self.vmas {
            if !vma.dont_fork {
                if vma.accounted {
                    commit::charge(vma.end - start, self.total_vm)
                        .map_err(|_| "fork commit limit")?;
                }
                child.insert_vma(
                    start,
                    Vma {
                        faults: alloc::sync::Weak::new(),
                        locked: false,
                        ..vma.clone()
                    },
                );
            }
        }
        child.sealed = self.sealed.clone();
        child.brk_base = self.brk_base;
        child.brk = self.brk;
        child.image = self.image.clone();
        child.executable_file = self.executable_file.clone();

        let (mut protected, mut first) = (0usize, 0);
        let result = (|| {
            // Location of the child's leaf for the page after the last one.
            let mut target: *mut u64 = core::ptr::null_mut();
            let mut target_page = u64::MAX;
            for (&start, vma) in &self.vmas {
                if vma.dont_fork
                    || vma.wipe_on_fork
                    || matches!(vma.backing, Backing::Shared { .. })
                {
                    continue;
                }
                for (page, leaf, mut entry) in self.leaves(start, vma.end) {
                    if page != target_page || page.is_multiple_of(TABLE_SPAN) {
                        target = child.leaf(page)?;
                    }
                    if pte::owned(entry) {
                        pmm::retain(pte::physical(entry), 1).map_err(|_| VfsError::NoMemory)?;
                        if pte::writable(entry) {
                            entry = pte::with_prot(entry, vma.prot & !PROT_WRITE);
                            // SAFETY: a leaf of this locked address space.
                            unsafe { leaf.write_volatile(entry) };
                            if protected == 0 {
                                first = page;
                            }
                            protected += 1;
                        }
                    }
                    // SAFETY: an empty leaf of the child, unknown to any CPU,
                    // and the step stays within or just past its table.
                    unsafe {
                        target.write_volatile(entry);
                        target = target.wrapping_add(1);
                    }
                    target_page = page + PAGE_SIZE;
                    if self.file_pages.contains(&page) {
                        child.file_pages.insert(page);
                    }
                    child.resident += 1;
                    child.peak_resident = child.resident;
                }
            }
            Ok::<(), VfsError>(())
        })();
        // Also after a failure: pages left read-only become writable again on
        // the next write, as their only reference is this space's.
        if protected != 0 {
            self.context
                .flush(first, if protected == 1 { 1 } else { 0 });
        }
        result.map_err(|_| "out of memory copying the address space")?;
        Ok(child)
    }

    /// Resolve an access to `address`. Pages that need I/O are returned as
    /// work to do without the lock.
    pub fn fault(&mut self, address: u64, write: bool, exec: bool) -> Result<FaultWork, VfsError> {
        let page = address & !(PAGE_SIZE - 1);
        let Some((start, vma)) = self.vma(page) else {
            return Ok(FaultWork::Violation);
        };
        let prot = vma.prot;
        if prot == 0 || (write && prot & PROT_WRITE == 0) || (exec && prot & PROT_EXEC == 0) {
            return Ok(FaultWork::Violation);
        }
        let entry = self.entry(page);
        if entry != 0 {
            if write && !pte::writable(entry) {
                self.make_writable(page)?;
            } else {
                self.file_pages.remove(&page);
                arch::flush_spurious_fault(page);
            }
            return Ok(FaultWork::Done);
        }
        match &vma.backing {
            Backing::Anonymous => {
                self.install_zeroed(page, prot)?;
                Ok(FaultWork::Done)
            }
            Backing::Private { file, offset } => Ok(FaultWork::ReadFile {
                file: file.clone(),
                offset: offset.wrapping_add(page - start),
            }),
            Backing::Shared { file, offset, .. } => Ok(FaultWork::MapShared {
                file: file.clone(),
                page,
                offset: offset.wrapping_add(page - start),
                prot,
            }),
            Backing::Device { .. } | Backing::Special => Ok(FaultWork::Violation),
        }
    }

    /// Install the page fetched for `FaultWork::ReadFile`, whose reference to
    /// `frame` it takes over. The frame may be the file's cached page: with
    /// other references left it is mapped read-only and copied on write. If
    /// the mapping has changed meanwhile, the frame is just dropped and the
    /// access faults again.
    pub fn finish_file_fault(
        &mut self,
        address: u64,
        frame: u64,
        file: &Arc<dyn Inode>,
        offset: u64,
        cached: bool,
    ) -> Result<(), VfsError> {
        let page = address & !(PAGE_SIZE - 1);
        let entry = self.vma(page).and_then(|(start, vma)| match &vma.backing {
            Backing::Private {
                file: current,
                offset: base,
            } if same_inode(current, file) && base.wrapping_add(page - start) == offset => Some(
                pte::new(frame, effective_prot(vma, frame, false), true, false),
            ),
            _ => None,
        });
        let result = match entry {
            Some(entry) => self.install(page, entry),
            None => Err(VfsError::AlreadyExists),
        };
        match result {
            Ok(()) => {
                if cached {
                    self.file_pages.insert(page);
                }
                Ok(())
            }
            Err(error) => {
                let _ = pmm::release(frame, 1);
                if error == VfsError::NoMemory {
                    Err(error)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Let user mode write to a resident page whose VMA allows it, copying a
    /// private page that is still shared.
    fn make_writable(&mut self, page: u64) -> Result<(), VfsError> {
        let (_, vma) = self.vma(page).ok_or(VfsError::Fault)?;
        let prot = vma.prot;
        let private = vma.backing.is_private();
        let (_, leaf, entry) = self
            .leaves(page, page + PAGE_SIZE)
            .next()
            .ok_or(VfsError::Fault)?;
        if pte::writable(entry) || prot & PROT_WRITE == 0 {
            return Ok(());
        }
        let old = pte::physical(entry);
        if !private || pmm::refcount(old) == Ok(1) {
            // Everyone else let go of the frame. Other CPUs may keep the
            // read-only translation: their writes fault and find this entry.
            // SAFETY: a leaf of this locked address space.
            unsafe { leaf.write_volatile(pte::with_prot(entry, prot)) };
            self.file_pages.remove(&page);
            arch::flush_spurious_fault(page);
            return Ok(());
        }
        let fresh = crate::mm::page_cache::alloc_user_frame()?;
        // SAFETY: `fresh` is ours alone, and the entry keeps `old` alive. No
        // CPU can write to it, as all its users map it read-only.
        unsafe {
            core::ptr::copy_nonoverlapping(
                pmm::phys_to_virt(old) as *const u8,
                pmm::phys_to_virt(fresh) as *mut u8,
                PAGE_SIZE as usize,
            );
            // Remove the old page everywhere before the new one can be written
            // (Linux `ptep_clear_flush`), or another thread could go on
            // reading the old contents.
            leaf.write_volatile(0);
        }
        self.context.flush(page, 1);
        // SAFETY: as above.
        self.file_pages.remove(&page);
        unsafe { leaf.write_volatile(pte::new(fresh, prot, true, false)) };
        arch::publish_user_page(page);
        let _ = pmm::release(old, 1);
        Ok(())
    }

    /// Prepare kernel writes to the range: copy shared private pages, and
    /// supply anonymous ones that were never touched.
    fn ensure_writable(&mut self, address: u64, length: usize) -> Result<(), VfsError> {
        if length == 0 {
            return Ok(());
        }
        let end = address.checked_add(length as u64).ok_or(VfsError::Fault)?;
        let mut page = address & !(PAGE_SIZE - 1);
        while page < end {
            if self.entry(page) != 0 {
                self.make_writable(page)?;
            } else if let Some((_, vma)) = self.vma(page)
                && matches!(vma.backing, Backing::Anonymous)
                && vma.prot & PROT_WRITE != 0
            {
                let prot = vma.prot;
                self.install_zeroed(page, prot)?;
            }
            page += PAGE_SIZE;
        }
        Ok(())
    }

    /// First page of the range that is not yet resident.
    pub fn first_absent(&self, address: u64, length: usize) -> Option<u64> {
        if length == 0 {
            return None;
        }
        let end = address.saturating_add(length as u64);
        let mut expected = address & !(PAGE_SIZE - 1);
        for (page, _, _) in self.leaves(expected, end) {
            if page != expected {
                break;
            }
            expected += PAGE_SIZE;
        }
        (expected < end).then_some(expected)
    }

    // ---- activation -----------------------------------------------------

    pub fn root_physical(&self) -> u64 {
        self.context.root()
    }

    /// Activate this address space on the current CPU.
    pub fn activate(&self) {
        self.context.activate();
    }

    /// Activate `space` without taking its lock. The context switch path must
    /// not wait for a lock whose holder may need this CPU to make progress.
    pub fn activate_shared(space: &Mutex<Self>) {
        // SAFETY: `context` never changes after construction, and only the
        // pointer in it is read, so no reference to the locked value is formed.
        // The caller's `space` keeps what it points to alive.
        let context =
            unsafe { Arc::as_ptr(&*core::ptr::addr_of!((*space.as_ptr()).context)).as_ref() };
        context.expect("Arc is never null").activate();
    }

    /// Give up the user half of the current CPU's address space for good,
    /// because the current task lets go of its own.
    pub fn deactivate() {
        arch::leave();
    }

    /// Stop using the user half while a kernel thread runs.
    pub fn enter_lazy() {
        arch::enter_lazy();
    }

    /// Maximum exclusive user address. Upper-half kernel tables are never walked.
    pub fn user_limit() -> u64 {
        1u64 << (arch::paging_geometry().virtual_bits - 1)
    }

    pub fn valid_range(address: u64, length: usize) -> bool {
        address >= PAGE_SIZE
            && address
                .checked_add(length as u64)
                .is_some_and(|end| end <= Self::user_limit())
    }

    // ---- mapping --------------------------------------------------------

    /// Fixed read+execute signal-return trampoline virtual address mapped on
    /// demand in the reserved guard band above `stack_top()`.
    #[cfg(not(target_arch = "x86_64"))]
    pub fn sigtramp_address() -> u64 {
        Self::user_limit() - 0x2000
    }

    /// Ensure the read+execute `rt_sigreturn` trampoline page is mapped into
    /// this address space (Linux vDSO `__kernel_rt_sigreturn` equivalent for
    /// AArch64 and RISC-V). Uses one shared permanent physical frame so forks
    /// and exits never release it.
    #[cfg(not(target_arch = "x86_64"))]
    pub fn ensure_sigtramp(&mut self) -> Result<u64, VfsError> {
        use core::sync::atomic::{AtomicU64, Ordering};
        static TRAMP_PHYS: AtomicU64 = AtomicU64::new(0);
        static TRAMP_INIT: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

        let va = Self::sigtramp_address();
        if self.vma(va).is_some() {
            return Ok(va);
        }
        let mut phys = TRAMP_PHYS.load(Ordering::Acquire);
        if phys == 0 {
            let _guard = TRAMP_INIT.lock();
            phys = TRAMP_PHYS.load(Ordering::Acquire);
            if phys == 0 {
                let frame = pmm::alloc(1).ok_or(VfsError::NoMemory)?;
                let virt = pmm::phys_to_virt(frame) as *mut u8;
                // SAFETY: newly allocated exclusive 4 KiB physical page.
                unsafe {
                    core::ptr::write_bytes(virt, 0, PAGE_SIZE as usize);
                    #[cfg(target_arch = "aarch64")]
                    {
                        // Linux arch/arm64/kernel/vdso/sigreturn.S:
                        //   mov x8, #139 (__NR_rt_sigreturn)  -> 0xd2801168
                        //   svc #0                            -> 0xd4000001
                        const CODE: [u32; 2] = [0xd280_1168, 0xd400_0001];
                        core::ptr::copy_nonoverlapping(
                            CODE.as_ptr() as *const u8,
                            virt,
                            core::mem::size_of_val(&CODE),
                        );
                    }
                    #[cfg(target_arch = "riscv64")]
                    {
                        // Linux arch/riscv/kernel/vdso/rt_sigreturn.S:
                        //   addi a7, zero, 139 (__NR_rt_sigreturn) -> 0x08b00893
                        //   ecall                                  -> 0x00000073
                        const CODE: [u32; 2] = [0x08b0_0893, 0x0000_0073];
                        core::ptr::copy_nonoverlapping(
                            CODE.as_ptr() as *const u8,
                            virt,
                            core::mem::size_of_val(&CODE),
                        );
                    }
                }
                arch::sync_instruction_cache(virt as u64, PAGE_SIZE as usize);
                TRAMP_PHYS.store(frame, Ordering::Release);
                phys = frame;
            }
        }
        self.map_pinned_ro(va, phys, PROT_READ | PROT_EXEC)
            .map_err(|_| VfsError::NoMemory)?;
        Ok(va)
    }

    /// Reserve a range whose pages appear on first access. The range must be
    /// free. Shared mappings need a file, which supplies the pages.
    #[allow(clippy::too_many_arguments)]
    pub fn map_lazy(
        &mut self,
        address: u64,
        length: u64,
        prot: u32,
        max_prot: u32,
        file: Option<Arc<dyn Inode>>,
        offset: u64,
        shared: bool,
    ) -> Result<(), VfsError> {
        self.map_with_reservation(address, length, prot, max_prot, file, offset, shared, false)
    }
    pub fn map_with_reservation(
        &mut self,
        address: u64,
        length: u64,
        prot: u32,
        mut max_prot: u32,
        file: Option<Arc<dyn Inode>>,
        offset: u64,
        shared: bool,
        noreserve: bool,
    ) -> Result<(), VfsError> {
        if !address.is_multiple_of(PAGE_SIZE) || !length.is_multiple_of(PAGE_SIZE) || length == 0 {
            return Err(VfsError::InvalidArgument);
        }
        if !Self::valid_range(address, length as usize) {
            return Err(VfsError::NoMemory);
        }
        let backing = match file {
            None if shared => return Err(VfsError::InvalidArgument),
            None => Backing::Anonymous,
            Some(file) if shared => {
                let writable = (&*file as &dyn core::any::Any)
                    .downcast_ref::<crate::ipc::memfd::MemFd>()
                    .map(|memfd| memfd.shared_mapping(prot, &mut max_prot))
                    .transpose()?
                    .flatten();
                Backing::Shared {
                    file,
                    offset,
                    _writable: writable,
                }
            }
            Some(file) => Backing::Private { file, offset },
        };
        self.check_map_growth(1)?;
        let writable = !shared && prot & PROT_WRITE != 0;
        self.check_expansion(
            length,
            if writable && prot & PROT_EXEC == 0 {
                length
            } else {
                0
            },
        )?;
        let noreserve = commit::noreserve(noreserve);
        let accounted = writable && !noreserve;
        if accounted {
            commit::charge(length, self.total_vm)?;
        }
        self.insert_vma(
            address,
            Vma {
                accounted,
                noreserve,
                end: address + length,
                prot: prot & PROT_ALL,
                max_prot,
                faults: alloc::sync::Weak::new(),
                locked: self.future_lock != 0,
                dont_fork: false,
                wipe_on_fork: false,
                dont_dump: false,
                backing,
            },
        );
        Ok(())
    }

    /// Map zeroed private pages that are resident at once.
    pub fn map_zeroed(&mut self, address: u64, length: u64, prot: u32) -> Result<(), &'static str> {
        let length = align_up(length).ok_or("mapping size overflow")?;
        if length == 0
            || length > MAX_MAPPING
            || prot & !PROT_ALL != 0
            || !address.is_multiple_of(PAGE_SIZE)
            || !Self::valid_range(address, length as usize)
            || self.range_in_use(address, address + length)
        {
            return Err("invalid or overlapping user mapping");
        }
        self.map_lazy(address, length, prot, PROT_ALL, None, 0, false)
            .map_err(|_| "too many user mappings")?;
        for page in (address..address + length).step_by(PAGE_SIZE as usize) {
            if self.install_zeroed(page, prot).is_err() {
                let _ = self.unmap(address, length);
                return Err("out of memory for user data");
            }
        }
        Ok(())
    }

    fn map_advance(
        &mut self,
        address: u64,
        entry: u64,
        prot: u32,
        max_prot: u32,
        backing: Backing,
    ) -> Result<(), &'static str> {
        if !address.is_multiple_of(PAGE_SIZE)
            || !Self::valid_range(address, PAGE_SIZE as usize)
            || !arch::paging_geometry().valid_physical(pte::physical(entry))
            || prot & !PROT_ALL != 0
            || self.vma(address).is_some()
        {
            return Err("invalid or overlapping mapping");
        }
        self.install(address, entry)
            .map_err(|_| "out of memory for page table")?;
        self.insert_vma(
            address,
            Vma {
                end: address + PAGE_SIZE,
                accounted: false,
                noreserve: false,
                prot,
                max_prot,
                faults: alloc::sync::Weak::new(),
                locked: self.future_lock != 0,
                dont_fork: false,
                wipe_on_fork: false,
                dont_dump: false,
                backing,
            },
        );
        Ok(())
    }

    /// Map a permanent kernel-owned page (such as `[vvar]` or `[vdso]`).
    /// `mprotect` can never grant more than `prot`.
    pub fn map_pinned_ro(
        &mut self,
        address: u64,
        physical: u64,
        prot: u32,
    ) -> Result<(), &'static str> {
        self.map_advance(
            address,
            pte::new(physical, prot, false, false),
            prot,
            prot,
            Backing::Special,
        )
    }

    /// Map a page that `owner` keeps alive for as long as it is mapped: either
    /// into a free page, or as the answer to a fault on a shared mapping of
    /// `owner`.
    pub fn map_external(
        &mut self,
        address: u64,
        physical: u64,
        prot: u32,
        owner: Arc<dyn Inode>,
    ) -> Result<(), &'static str> {
        if let Some((_, vma)) = self.vma(address) {
            return match &vma.backing {
                Backing::Shared { file, .. } if same_inode(file, &owner) => {
                    let entry = pte::new(physical, vma.prot, false, false);
                    self.install(address & !(PAGE_SIZE - 1), entry)
                        .map_err(|_| "cannot install shared page")
                }
                _ => Err("overlapping mapping"),
            };
        }
        self.map_advance(
            address,
            pte::new(physical, prot, false, false),
            prot,
            PROT_ALL,
            Backing::Device { owner, alias: None },
        )
    }

    /// Like `map_external` into a free page, for memory outside RAM that the
    /// kernel reaches at `kernel`, or not at all if that is zero.
    pub fn map_external_at(
        &mut self,
        address: u64,
        physical: u64,
        kernel: u64,
        prot: u32,
        owner: Arc<dyn Inode>,
        uncached: bool,
    ) -> Result<(), &'static str> {
        self.map_advance(
            address,
            pte::new(physical, prot, false, uncached),
            prot,
            PROT_ALL,
            Backing::Device {
                owner,
                alias: Some(kernel),
            },
        )
    }

    /// Answer a fault on a shared mapping with a page of `file`, whose
    /// reference to `frame` the mapping takes over unless this fails.
    pub fn map_shared_page(
        &mut self,
        address: u64,
        frame: u64,
        file: &Arc<dyn Inode>,
        offset: u64,
    ) -> Result<(), VfsError> {
        let page = address & !(PAGE_SIZE - 1);
        let entry = match self.vma(page) {
            Some((start, vma)) => match &vma.backing {
                Backing::Shared {
                    file: current,
                    offset: base,
                    ..
                } if same_inode(current, file) && base.wrapping_add(page - start) == offset => {
                    pte::new(frame, vma.prot, true, false)
                }
                _ => return Err(VfsError::Fault),
            },
            None => return Err(VfsError::Fault),
        };
        self.install(page, entry)
    }

    /// Whether this exact page is resident; used by shared fault handlers.
    pub fn page_present(&self, page: u64) -> bool {
        self.entry(page) != 0
    }

    /// Node of a readable RAM page, or None if it still needs faulting in.
    pub fn page_node(&self, page: u64) -> Result<Option<i32>, VfsError> {
        let (_, vma) = self.vma(page).ok_or(VfsError::Fault)?;
        if vma.prot & PROT_READ == 0 || matches!(vma.backing, Backing::Device { .. }) {
            return Err(VfsError::Fault);
        }
        // All physical memory belongs to node zero in the current allocator.
        Ok(self.page_present(page).then_some(0))
    }

    pub fn contains(&self, address: u64) -> bool {
        self.vma(address).is_some()
    }

    /// Whether every page of the range is mapped, resident or not.
    pub fn range_mapped(&self, address: u64, length: u64) -> bool {
        let end = address.saturating_add(length);
        let mut cursor = address;
        while cursor < end {
            match self.vma(cursor) {
                Some((_, vma)) => cursor = vma.end,
                None => return false,
            }
        }
        true
    }

    /// Whether any page of the range is mapped, resident or not.
    pub fn range_in_use(&self, start: u64, end: u64) -> bool {
        self.vmas
            .range(..end)
            .next_back()
            .is_some_and(|(_, vma)| vma.end > start)
    }

    /// Lowest free range of `length` bytes at or above `hint`.
    pub fn find_free(&self, hint: u64, length: u64) -> Result<u64, VfsError> {
        let length = align_up(length).ok_or(VfsError::InvalidArgument)?;
        if length == 0 || length > MAX_MAPPING {
            return Err(VfsError::NoSpace);
        }
        let mut address = align_up(hint.max(MMAP_BASE)).ok_or(VfsError::NoSpace)?;
        address = address.max(self.packed_end);
        if let Some((_, vma)) = self.vma(address) {
            address = vma.end;
        }
        for (&start, vma) in self.vmas.range(address..) {
            if start - address >= length {
                break;
            }
            address = vma.end;
        }
        if Self::valid_range(address, length as usize) {
            Ok(address)
        } else {
            Err(VfsError::NoSpace)
        }
    }

    pub fn unmap(&mut self, address: u64, length: u64) -> Result<(), VfsError> {
        let length = align_up(length).ok_or(VfsError::InvalidArgument)?;
        if !address.is_multiple_of(PAGE_SIZE) || !Self::valid_range(address, length as usize) {
            return Err(VfsError::InvalidArgument);
        }
        let end = address + length;
        self.check_unsealed(address, end)?;
        for (_, v) in self.vmas.range(..end) {
            if v.end > address
                && let Some(q) = v.faults.upgrade()
            {
                q.wake(address, end);
            }
        }
        if let Some((start, vma)) = self.vma(address) {
            if start == address && vma.end == end {
                // Undoing one whole mapping is by far the most common case.
                let vma = self.remove_vma(address);
                if vma.accounted {
                    commit::release(length);
                }
                if self.packed_end > address {
                    self.packed_end = address.max(MMAP_BASE);
                }
                self.zap(address, end);
                drop(vma);
                return Ok(());
            }
            if start < address && end < vma.end {
                self.check_map_growth(1)?;
            }
        }
        let taken = self.take_vmas(address, end);
        if !taken.is_empty() {
            self.zap(address, end);
        }
        for (start, v) in &taken {
            if v.accounted {
                commit::release(v.end - start);
            }
        }
        drop(taken);
        Ok(())
    }

    /// `MADV_DONTNEED`: drop private pages so the next touch reads zero, or the
    /// file again for private file mappings. Shared pages stay mapped.
    pub fn discard_private(&mut self, address: u64, length: u64) -> Result<(), VfsError> {
        let end = address + length;
        let private: Vec<(u64, u64)> = self
            .overlapping(address, end)
            .filter(|(_, vma)| vma.backing.is_private())
            .map(|(start, vma)| (start.max(address), vma.end.min(end)))
            .collect();
        for (start, end) in private {
            self.zap(start, end);
        }
        Ok(())
    }

    /// Withdraw permissions that `mprotect` could otherwise grant.
    pub fn restrict_permissions(
        &mut self,
        address: u64,
        length: u64,
        maximum: u32,
    ) -> Result<(), VfsError> {
        let end = address
            .checked_add(length)
            .ok_or(VfsError::InvalidArgument)?;
        if self
            .overlapping(address, end)
            .any(|(_, vma)| vma.max_prot & !maximum != 0)
        {
            self.check_map_growth(self.splits(address, end))?;
            self.update_vmas(address, end, |vma| vma.max_prot &= maximum);
        }
        Ok(())
    }

    pub fn protect(&mut self, address: u64, length: u64, prot: u32) -> Result<(), VfsError> {
        let length = align_up(length).ok_or(VfsError::InvalidArgument)?;
        if !address.is_multiple_of(PAGE_SIZE)
            || length == 0
            || prot & !PROT_ALL != 0
            || !Self::valid_range(address, length as usize)
        {
            return Err(VfsError::InvalidArgument);
        }
        let end = address + length;
        self.check_unsealed(address, end)?;
        if !self.range_mapped(address, length) {
            return Err(VfsError::NoMemory);
        }
        let (mut same, mut revoked) = (true, false);
        for (_, vma) in self.overlapping(address, end) {
            if prot & !vma.max_prot != 0 {
                return Err(VfsError::PermissionDenied);
            }
            same &= vma.prot == prot;
            revoked |= vma.prot & !prot != 0;
        }
        if same {
            return Ok(());
        }
        // Pages of a shared file mapping that is only now becoming writable
        // may already be resident without a write fault having occurred.
        let mut dirty = Vec::new();
        if prot & PROT_WRITE != 0 {
            for (start, vma) in self.overlapping(address, end) {
                if vma.prot & PROT_WRITE != 0 {
                    continue;
                }
                if let Backing::Shared { file, offset, .. } = &vma.backing {
                    for (page, _, _) in self.leaves(start.max(address), vma.end.min(end)) {
                        dirty.push((file.clone(), offset.wrapping_add(page - start)));
                    }
                }
            }
        }
        self.check_map_growth(self.splits(address, end))?;
        let mut charge = 0;
        let mut data = 0;
        if prot & PROT_WRITE != 0 {
            for (start, v) in self.overlapping(address, end) {
                if v.backing.is_private() {
                    let n = v.end.min(end) - start.max(address);
                    if !v.accounted && !v.noreserve {
                        charge += n;
                    }
                    if !v.is_data() && prot & PROT_EXEC == 0 {
                        data += n;
                    }
                }
            }
        }
        self.check_expansion(0, data)?;
        commit::charge(charge, self.total_vm)?;
        self.update_vmas(address, end, |v| {
            v.prot = prot;
            if v.backing.is_private() && !v.noreserve && prot & PROT_WRITE != 0 {
                v.accounted = true;
            }
        });
        for (file, offset) in dirty {
            file.mark_mapped_dirty(offset);
        }
        let mut changed = false;
        for (start, vma) in self.overlapping(address, end) {
            for (_, leaf, entry) in self.leaves(start.max(address), vma.end.min(end)) {
                let new = pte::with_prot(entry, effective_prot(vma, entry, true));
                // SAFETY: a leaf of this locked address space.
                unsafe { leaf.write_volatile(new) };
                changed = true;
            }
        }
        // A CPU with a translation that allows too little faults and retries;
        // only one that allows too much has to go.
        if changed && revoked {
            self.context.flush(address, (length / PAGE_SIZE) as usize);
        }
        Ok(())
    }

    pub fn resize_brk(&mut self, requested: u64) -> u64 {
        if requested < self.brk_base || requested >= Self::user_limit() {
            return self.brk;
        }
        let Some(new_end) = align_up(requested) else {
            return self.brk;
        };
        let old_end = align_up(self.brk).expect("brk below the user limit");
        if new_end > old_end {
            if self.range_in_use(old_end, new_end)
                || self
                    .map_lazy(
                        old_end,
                        new_end - old_end,
                        PROT_READ | PROT_WRITE,
                        PROT_ALL,
                        None,
                        0,
                        false,
                    )
                    .is_err()
            {
                return self.brk;
            }
        } else if new_end < old_end && self.unmap(new_end, old_end - new_end).is_err() {
            return self.brk;
        }
        self.brk = requested;
        self.brk
    }

    /// Move or resize a mapping (`mremap`). Returns the resulting address.
    ///
    /// Resident pages move with their page-table entries, so nothing is copied.
    pub fn remap(
        &mut self,
        old: u64,
        old_size: u64,
        new_size: u64,
        may_move: bool,
        fixed: Option<u64>,
    ) -> Result<u64, VfsError> {
        let old_end = old.checked_add(old_size).ok_or(VfsError::Fault)?;
        self.check_unsealed(old, old_end)?;
        if !self.range_mapped(old, old_size) {
            return Err(VfsError::Fault);
        }
        if let Some(target) = fixed {
            if !target.is_multiple_of(PAGE_SIZE) || !Self::valid_range(target, new_size as usize) {
                return Err(VfsError::InvalidArgument);
            }
            if target < old_end && old < target + new_size {
                return Err(VfsError::InvalidArgument);
            }
            self.unmap(target, new_size)?;
        } else if new_size <= old_size {
            if new_size < old_size {
                self.unmap(old + new_size, old_size - new_size)?;
            }
            return Ok(old);
        }
        // What follows the old end if the mapping grows.
        let tail = (new_size > old_size)
            .then(|| {
                let (start, vma) = self.vma(old_end - 1).ok_or(VfsError::Fault)?;
                if matches!(vma.backing, Backing::Device { .. } | Backing::Special) {
                    // Linux VM_DONTEXPAND: there are no further pages.
                    return Err(VfsError::Fault);
                }
                Ok(Vma {
                    end: 0,
                    backing: vma.backing.advanced(old_end - start),
                    ..vma.clone()
                })
            })
            .transpose()?;
        if let Some(t) = &tail {
            let growth = new_size - old_size;
            self.check_expansion(growth, if t.is_data() { growth } else { 0 })?;
        }
        if fixed.is_none() {
            let end = old.checked_add(new_size).ok_or(VfsError::NoMemory)?;
            if Self::valid_range(old, new_size as usize)
                && !self.range_in_use(old_end, end)
                && let Some(tail) = &tail
            {
                self.check_map_growth(1)?;
                if tail.accounted {
                    commit::charge(new_size - old_size, self.total_vm)?;
                }
                self.insert_vma(
                    old_end,
                    Vma {
                        end,
                        ..tail.clone()
                    },
                );
                return Ok(old);
            }
            if !may_move {
                return Err(VfsError::NoMemory);
            }
        }
        let target = match fixed {
            Some(target) => target,
            None => self
                .find_free(0, new_size)
                .map_err(|_| VfsError::NoMemory)?,
        };
        self.check_map_growth(self.splits(old, old_end) + 1)?;
        if new_size < old_size {
            self.unmap(old + new_size, old_size - new_size)?;
        }
        let moved_end = old + old_size.min(new_size);
        // Create the tables first, so that running out of memory changes
        // nothing.
        for (page, _, _) in self.leaves(old, moved_end) {
            self.leaf(target + (page - old))?;
        }
        if tail.as_ref().is_some_and(|t| t.accounted) {
            commit::charge(new_size - old_size, self.total_vm)?;
        }
        let mut moved = false;
        for (page, leaf, entry) in self.leaves(old, moved_end) {
            let destination = self.leaf(target + (page - old))?;
            // SAFETY: leaves of this locked address space; the target range
            // is unmapped, so its entry is empty.
            unsafe {
                leaf.write_volatile(0);
                destination.write_volatile(entry);
            }
            if self.file_pages.remove(&page) {
                self.file_pages.insert(target + (page - old));
            }
            arch::publish_user_page(target + (page - old));
            moved = true;
        }
        if moved {
            self.context
                .flush(old, ((moved_end - old) / PAGE_SIZE) as usize);
        }
        for (start, mut vma) in self.take_vmas(old, moved_end) {
            vma.end = target + (vma.end - old);
            self.insert_vma(target + (start - old), vma);
        }
        if let Some(tail) = tail {
            self.insert_vma(
                target + old_size,
                Vma {
                    end: target + new_size,
                    ..tail
                },
            );
        }
        Ok(target)
    }

    /// `mremap(old_size = 0)`, which maps the pages of a shared mapping a
    /// second time.
    pub fn duplicate_shared(
        &mut self,
        old: u64,
        new_size: u64,
        fixed: Option<u64>,
    ) -> Result<u64, VfsError> {
        self.check_unsealed(old, old.saturating_add(PAGE_SIZE))?;
        let (start, vma) = self.vma(old).ok_or(VfsError::InvalidArgument)?;
        if !matches!(vma.backing, Backing::Shared { .. }) {
            return Err(VfsError::InvalidArgument);
        }
        let mut copy = Vma {
            backing: vma.backing.advanced(old - start),
            ..vma.clone()
        };
        let target = match fixed {
            Some(target) => {
                self.unmap(target, new_size)?;
                target
            }
            None => self.find_free(0, new_size)?,
        };
        self.check_map_growth(1)?;
        self.check_expansion(new_size, 0)?;
        copy.end = target + new_size;
        self.insert_vma(target, copy);
        Ok(target)
    }

    // ---- kernel access --------------------------------------------------

    /// Kernel address of a resident page.
    fn kernel_page(&self, page: u64) -> Result<*mut u8, VfsError> {
        let (start, vma) = self.vma(page).ok_or(VfsError::Fault)?;
        let entry = self.entry(page);
        if entry == 0 {
            return Err(VfsError::Fault);
        }
        vma.kernel_address(start, page, entry)
            .ok_or(VfsError::Fault)
    }

    /// Read a NUL-terminated string from a single resident page slice starting
    /// at `address`, returning `Ok(Some(len))` if NUL was found within the chunk
    /// or `Ok(None)` if the caller should continue on the next page.
    pub(super) fn read_cstr_page(
        &self,
        address: u64,
        dst: &mut [u8],
    ) -> Result<Option<usize>, VfsError> {
        let offset = (address % PAGE_SIZE) as usize;
        let count = (PAGE_SIZE as usize - offset).min(dst.len());
        self.read_bytes(address, &mut dst[..count])?;
        Ok(dst[..count].iter().position(|&byte| byte == 0))
    }

    /// Check that the range is resident and allows the access.
    pub fn validate(&self, address: u64, length: usize, write: bool) -> Result<(), VfsError> {
        if length == 0 {
            return Ok(());
        }
        if !Self::valid_range(address, length) {
            return Err(VfsError::Fault);
        }
        let needed = if write { PROT_WRITE } else { PROT_READ };
        let end = address + length as u64;
        if self.range_mapped(address, length as u64)
            && self
                .overlapping(address, end)
                .all(|(_, vma)| vma.prot & needed != 0)
            && self.first_absent(address, length).is_none()
        {
            Ok(())
        } else {
            Err(VfsError::Fault)
        }
    }

    pub fn read_bytes(&self, address: u64, dst: &mut [u8]) -> Result<(), VfsError> {
        self.validate(address, dst.len(), false)?;
        self.copy_pages(address, dst.as_mut_ptr(), dst.len(), false)
    }

    pub fn write_bytes(&mut self, address: u64, src: &[u8]) -> Result<(), VfsError> {
        if !Self::valid_range(address, src.len()) && !src.is_empty() {
            return Err(VfsError::Fault);
        }
        self.ensure_writable(address, src.len())?;
        self.validate(address, src.len(), true)?;
        self.copy_pages(address, src.as_ptr() as *mut u8, src.len(), true)
    }

    /// Atomically replace the aligned `u32` at `address` with `update(old)`
    /// and return the old value. The update runs on the HHDM alias of the
    /// resident frame, so it is atomic with respect to user threads on other
    /// CPUs that access the same physical page.
    pub fn atomic_update_u32(
        &mut self,
        address: u64,
        mut update: impl FnMut(u32) -> u32,
    ) -> Result<u32, VfsError> {
        if address & 3 != 0 {
            return Err(VfsError::InvalidArgument);
        }
        if !Self::valid_range(address, 4) {
            return Err(VfsError::Fault);
        }
        self.ensure_writable(address, 4)?;
        self.validate(address, 4, true)?;
        let page = self.kernel_page(address & !(PAGE_SIZE - 1))?;
        // SAFETY: the frame stays mapped while this address space is locked,
        // the address is 4-byte aligned so the word lies inside one page, and
        // user threads only ever touch it through atomic-compatible accesses.
        let word = unsafe {
            core::sync::atomic::AtomicU32::from_ptr(
                page.add((address % PAGE_SIZE) as usize) as *mut u32
            )
        };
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

    /// Fill in part of a new private anonymous mapping, whatever its
    /// permissions. For the program loader.
    pub fn initialize(&mut self, address: u64, src: &[u8]) -> Result<(), VfsError> {
        if !Self::valid_range(address, src.len()) {
            return Err(VfsError::Fault);
        }
        let end = address + src.len() as u64;
        for page in (address & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE as usize) {
            let (_, vma) = self.vma(page).ok_or(VfsError::Fault)?;
            if !matches!(vma.backing, Backing::Anonymous) {
                return Err(VfsError::Fault);
            }
            let prot = vma.prot;
            if self.entry(page) == 0 {
                self.install_zeroed(page, prot)?;
            }
        }
        self.copy_pages(address, src.as_ptr() as *mut u8, src.len(), true)?;
        #[cfg(not(target_arch = "x86_64"))]
        for (_, _, entry) in self.leaves(address & !(PAGE_SIZE - 1), end) {
            if pte::executable(entry) {
                let kernel = pmm::phys_to_virt(pte::physical(entry)) as u64;
                arch::sync_instruction_cache(kernel, PAGE_SIZE as usize);
            }
        }
        Ok(())
    }

    fn copy_pages(
        &self,
        mut address: u64,
        data: *mut u8,
        length: usize,
        write: bool,
    ) -> Result<(), VfsError> {
        let mut done = 0;
        while done < length {
            let offset = (address % PAGE_SIZE) as usize;
            let page = self.kernel_page(address - offset as u64)?;
            let count = (PAGE_SIZE as usize - offset).min(length - done);
            // SAFETY: the page stays mapped while this address space is
            // locked; the other side is a kernel slice of `length` bytes.
            unsafe {
                let page = page.add(offset);
                if write {
                    core::ptr::copy_nonoverlapping(data.add(done), page, count);
                } else {
                    core::ptr::copy_nonoverlapping(page, data.add(done), count);
                }
            }
            address += count as u64;
            done += count;
        }
        Ok(())
    }

    // ---- reports --------------------------------------------------------

    /// Resident private memory for a core file. Never reads device mappings or
    /// faults in untouched pages while handling a fatal signal.
    pub(super) fn core_ranges(&self) -> Option<Vec<(u64, u64, u32)>> {
        let mut ranges: Vec<(u64, u64, u32)> = Vec::new();
        for (&start, vma) in &self.vmas {
            if vma.dont_dump || !vma.backing.is_private() || vma.prot & PROT_READ == 0 {
                continue;
            }
            for (page, _, _) in self.leaves(start, vma.end) {
                if let Some(last) = ranges.last_mut()
                    && last.1 == page
                    && last.2 == vma.prot
                {
                    last.1 += PAGE_SIZE;
                    continue;
                }
                if ranges.len() >= 65533 {
                    return None;
                }
                ranges.try_reserve(1).ok()?;
                ranges.push((page, page + PAGE_SIZE, vma.prot));
            }
        }
        Some(ranges)
    }

    /// `(start, end, prot, shared, rdev, ino)` for every mapping, as shown in
    /// `/proc/<pid>/maps`. Takes the lock itself because a filesystem's `metadata`
    /// may sleep and so has to run after it is released.
    pub fn map_entries(space: &Mutex<Self>) -> Vec<(u64, u64, u32, bool, u64, u64, u64)> {
        let vmas = space.lock().vmas.clone();
        vmas.into_iter()
            .map(|(start, vma)| {
                let (rdev, ino) = vma
                    .backing
                    .inode()
                    .and_then(|inode| inode.metadata().ok())
                    .map_or((0, 0), |stat| (stat.dev, stat.ino));
                let offset = match &vma.backing {
                    Backing::Shared { offset, .. } | Backing::Private { offset, .. } => *offset,
                    _ => 0,
                };
                (
                    start,
                    vma.end,
                    vma.prot,
                    vma.backing.is_shared(),
                    rdev,
                    ino,
                    offset,
                )
            })
            .collect()
    }

    /// Identity of a futex word: its physical address if other processes may
    /// share it, else its address in this one. Never keys a private frame by
    /// physical address, which copy-on-write may change.
    pub fn futex_key(&self, address: u64, private: bool) -> Option<(u64, u64)> {
        let (_, vma) = self.vma(address)?;
        if !private && vma.backing.is_shared() {
            let entry = self.entry(address & !(PAGE_SIZE - 1));
            // Page table roots are aligned, so 1 tags shared keys.
            return (entry != 0).then(|| (1, pte::physical(entry) + address % PAGE_SIZE));
        }
        Some((self.context.root(), address))
    }

    /// Linux statm counts file/shmem residents, executable image pages,
    /// and writable private data plus stack. lib and dt are obsolete.
    pub fn statm(&self) -> (usize, u64, u64) {
        let text = self.image.as_ref().map_or(0, |i| {
            i.code
                .1
                .div_ceil(PAGE_SIZE)
                .saturating_sub(i.code.0 / PAGE_SIZE)
        });
        let mut shared = self.file_pages.len();
        let mut data = 0;
        for (&start, vma) in &self.vmas {
            if vma.backing.is_private() && vma.prot & PROT_WRITE != 0 {
                data += (vma.end - start) / PAGE_SIZE;
            }
            if matches!(vma.backing, Backing::Shared { .. }) {
                shared += self.leaves(start, vma.end).count();
            }
        }
        (shared, text, data)
    }

    pub fn virtual_pages(&self) -> usize {
        self.vmas
            .iter()
            .map(|(&start, vma)| ((vma.end - start) / PAGE_SIZE) as usize)
            .sum()
    }

    pub fn peak_resident_pages(&self) -> usize {
        self.peak_resident
    }

    pub fn locked_bytes(&self) -> u64 {
        self.vmas
            .iter()
            .filter(|(_, v)| v.locked)
            .map(|(&start, v)| v.end - start)
            .sum()
    }

    pub fn any_locked(&self, start: u64, end: u64) -> bool {
        self.overlapping(start, end).any(|(_, v)| v.locked)
    }

    pub fn set_lock(
        &mut self,
        start: u64,
        end: u64,
        lock: bool,
        limit: u64,
    ) -> Result<(), VfsError> {
        if !self.range_mapped(start, end - start) {
            return Err(VfsError::NoMemory);
        }
        if lock {
            let extra: u64 = self
                .overlapping(start, end)
                .filter(|(_, v)| !v.locked)
                .map(|(s, v)| v.end.min(end) - s.max(start))
                .sum();
            if self.locked_bytes().saturating_add(extra) > limit {
                return Err(VfsError::NoMemory);
            }
        }
        self.check_map_growth(self.splits(start, end))?;
        self.update_vmas(start, end, |v| v.locked = lock);
        Ok(())
    }
    pub fn lock_all(&mut self, flags: u32, limit: u64) -> Result<Vec<(u64, u64)>, VfsError> {
        let mut ranges = Vec::new();
        if flags & 1 != 0 && self.virtual_pages() as u64 * PAGE_SIZE > limit {
            return Err(VfsError::NoMemory);
        }
        self.future_lock = flags & 6;
        if flags & 2 == 0 {
            self.future_lock = 0
        }
        if flags == 0 || flags & 1 != 0 {
            for (&start, v) in self.vmas.iter_mut() {
                v.locked = flags != 0;
                if v.locked && flags & 4 == 0 && v.prot != 0 {
                    ranges.push((start, v.end - start))
                }
            }
        }
        Ok(ranges)
    }

    pub fn register_faults(
        &mut self,
        start: u64,
        end: u64,
        q: &Arc<FaultQueue>,
        register: bool,
    ) -> Result<(), VfsError> {
        if !self.range_mapped(start, end - start) {
            return Err(VfsError::InvalidArgument);
        }
        for (_, v) in self.vmas.range(..end) {
            if v.end <= start {
                continue;
            }
            if !matches!(v.backing, Backing::Anonymous) {
                return Err(VfsError::InvalidArgument);
            }
            if let Some(other) = v.faults.upgrade()
                && other.active()
                && !Arc::ptr_eq(q, &other)
            {
                return Err(VfsError::Busy);
            }
        }
        self.check_map_growth(self.splits(start, end))?;
        self.update_vmas(start, end, |v| {
            v.faults = if register {
                Arc::downgrade(q)
            } else {
                alloc::sync::Weak::new()
            }
        });
        Ok(())
    }

    pub fn missing_fault(&self, page: u64, write: bool, exec: bool) -> Option<Arc<FaultQueue>> {
        let (_, v) = self.vma(page)?;
        if v.prot == 0
            || write && v.prot & PROT_WRITE == 0
            || exec && v.prot & PROT_EXEC == 0
            || self.entry(page) != 0
        {
            return None;
        }
        let q = v.faults.upgrade().filter(|q| q.active())?;
        q.enqueue(page, write);
        Some(q)
    }

    pub fn fill_fault(
        &mut self,
        page: u64,
        q: &Arc<FaultQueue>,
        data: &[u8],
    ) -> Result<(), VfsError> {
        let (_, v) = self.vma(page).ok_or(VfsError::NoMemory)?;
        if !v.faults.ptr_eq(&Arc::downgrade(q))
            || data.len() != 4096
            || !matches!(v.backing, Backing::Anonymous)
        {
            return Err(VfsError::InvalidArgument);
        }
        let prot = v.prot;
        let frame = pmm::alloc(1).ok_or(VfsError::NoMemory)?;
        // SAFETY: the fresh frame is private until install publishes it.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                pmm::phys_to_virt(frame) as *mut u8,
                4096,
            );
        }
        self.install(page, pte::new(frame, prot, true, false))
            .inspect_err(|_| {
                let _ = pmm::free(frame, 1);
            })
    }

    pub fn advise_inheritance(
        &mut self,
        start: u64,
        end: u64,
        advice: u32,
    ) -> Result<(), VfsError> {
        if advice == 18
            && self
                .vmas
                .range(..end)
                .any(|(_, v)| v.end > start && !matches!(v.backing, Backing::Anonymous))
        {
            return Err(VfsError::InvalidArgument);
        }
        self.check_map_growth(self.splits(start, end))?;
        self.update_vmas(start, end, |v| match advice {
            10 | 11 => v.dont_fork = advice == 10,
            16 | 17 => v.dont_dump = advice == 16,
            18 | 19 => v.wipe_on_fork = advice == 18,
            _ => unreachable!(),
        });
        Ok(())
    }

    pub fn sync_targets(&self, start: u64, end: u64) -> Vec<(Arc<dyn Inode>, u64, u64)> {
        self.overlapping(start, end)
            .filter(|(_, vma)| vma.end > start)
            .filter_map(|(base, vma)| match &vma.backing {
                Backing::Shared { file, offset, .. } => Some((
                    file.clone(),
                    offset.saturating_add(start.saturating_sub(base)),
                    offset.saturating_add(vma.end.min(end) - base),
                )),
                _ => None,
            })
            .collect()
    }

    /// Remove resident shared pages at and after the aligned truncated EOF.
    /// `matches` identifies the filesystem inode, not a particular VFS handle.
    pub(crate) fn invalidate_shared(&mut self, from: u64, matches: impl Fn(&dyn Inode) -> bool) {
        let ranges: Vec<_> = self
            .vmas
            .iter()
            .filter_map(|(&start, vma)| match &vma.backing {
                Backing::Shared { file, offset, .. } if matches(&**file) => {
                    let first = start.saturating_add(from.saturating_sub(*offset));
                    (first < vma.end).then_some((first, vma.end))
                }
                _ => None,
            })
            .collect();
        for (start, end) in ranges {
            self.zap(start, end);
        }
    }

    pub fn resident_pages(&self) -> usize {
        self.resident
    }

    // ---- mseal ----------------------------------------------------------

    pub fn seal(&mut self, mut start: u64, mut end: u64) -> Result<(), VfsError> {
        if !self.range_mapped(start, end - start) {
            return Err(VfsError::NoMemory);
        }
        if let Some((&a, &b)) = self.sealed.range(..=start).next_back()
            && b >= start
        {
            start = a;
            end = end.max(b);
        }
        while let Some((&a, &b)) = self.sealed.range(start..=end).next() {
            end = end.max(b);
            self.sealed.remove(&a);
        }
        self.sealed.insert(start, end);
        Ok(())
    }

    fn check_unsealed(&self, start: u64, end: u64) -> Result<(), VfsError> {
        if start < end
            && self
                .sealed
                .range(..end)
                .next_back()
                .is_some_and(|(_, b)| *b > start)
        {
            return Err(VfsError::NotPermitted);
        }
        Ok(())
    }

    /// Sealed anonymous memory that cannot be written cannot be discarded
    /// either, as that would change its contents.
    pub fn check_discard(&self, start: u64, end: u64) -> Result<(), VfsError> {
        for (&a, &b) in self.sealed.range(..end) {
            let (from, to) = (a.max(start), b.min(end));
            if from < to
                && self.overlapping(from, to).any(|(_, vma)| {
                    matches!(vma.backing, Backing::Anonymous) && vma.prot & PROT_WRITE == 0
                })
            {
                return Err(VfsError::NotPermitted);
            }
        }
        Ok(())
    }
}

impl Drop for UserAddressSpace {
    fn drop(&mut self) {
        commit::release(
            self.vmas
                .iter()
                .filter(|(_, v)| v.accounted)
                .map(|(s, v)| v.end - s)
                .sum(),
        );
        // Exec and fatal signals leave without shmdt, as does a plain exit.
        crate::ipc::shm::release_address_space(self.context.root());
        // From here on no CPU can reach the tables or anything they map.
        self.context.retire();
        // Only the user half is ours; see `new`.
        free_table(self.context.root(), arch::paging_geometry().levels - 1, 256);
    }
}

/// Free a table, those below it and the pages they own.
fn free_table(table: u64, level: usize, entries: usize) {
    let pointer = pmm::phys_to_virt(table) as *const u64;
    for index in 0..entries {
        // SAFETY: the caller owns this table of 512 entries.
        let entry = unsafe { pointer.add(index).read() };
        if entry == 0 {
            continue;
        }
        if level > 0 {
            free_table(arch::pte_phys(entry), level - 1, 512);
        } else if pte::owned(entry) {
            let _ = pmm::release(pte::physical(entry), 1);
        }
    }
    let _ = pmm::free(table, 1);
}

fn make_user_table_entry(physical: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // Present, Writable, User, Accessed.
        physical | 0x27
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        arch::pte_table(physical)
    }
}

pub fn align_up(value: u64) -> Option<u64> {
    value.checked_add(4095).map(|n| n & !4095)
}

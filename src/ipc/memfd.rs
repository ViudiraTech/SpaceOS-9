/*
 *
 *       src/ipc/memfd.rs
 *       Anonymous in-memory files with Linux seals and MAP_SHARED
 *
 *       2026/10/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Pages are owned by the `MemFd` and mapped into address spaces as external
//! mappings, so read/write and shared mappings observe the same physical
//! memory and fork keeps them shared.  Truncation never frees a page because
//! external mappings do not take per-page references; pages are released when
//! the last address-space owner drops.

use crate::{
    mm::pmm,
    sync::{Mutex, SpinLock},
    user::{UserAddressSpace, uaccess::IoBuffer},
    vfs::{self, Inode, InodeKind, Stat, VfsError},
};
use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};

pub const MFD_CLOEXEC: u32 = 1;
pub const MFD_ALLOW_SEALING: u32 = 2;
pub const MFD_HUGETLB: u32 = 4;

pub const F_SEAL_SEAL: u32 = 1;
pub const F_SEAL_SHRINK: u32 = 2;
pub const F_SEAL_GROW: u32 = 4;
pub const F_SEAL_WRITE: u32 = 8;
pub const F_SEAL_FUTURE_WRITE: u32 = 16;
pub const F_SEAL_EXEC: u32 = 32;

const PAGE_SIZE: u64 = 4096;
const MAX_SIZE: u64 = 16 * 1024 * 1024 * 1024;

use crate::mm::commit;
struct MemFdState {
    reserved: u64,
    pages: BTreeMap<u64, u64>,
    size: u64,
    seals: u32,
    writable_maps: usize,
}

pub struct MemFd {
    /// Serializes writes, truncation and sealing, like Linux's `i_rwsem`. Taken
    /// before `state`, which cannot be held while user memory is accessed.
    io: Mutex<()>,
    state: SpinLock<MemFdState>,
    self_reference: SpinLock<Weak<MemFd>>,
    name: String,
    ino: u64,
    attributes: vfs::special::Attributes,
}

impl MemFd {
    pub fn create(name: String, flags: u32) -> Result<(Arc<Self>, bool), VfsError> {
        if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
            return Err(VfsError::InvalidArgument);
        }
        if name.len() > 249 {
            return Err(VfsError::InvalidArgument);
        }
        let allow_sealing = flags & MFD_ALLOW_SEALING != 0;
        let memfd = Arc::new(Self {
            io: Mutex::new(()),
            state: SpinLock::new(MemFdState {
                pages: BTreeMap::new(),
                size: 0,
                reserved: 0,
                seals: if allow_sealing { 0 } else { F_SEAL_SEAL },
                writable_maps: 0,
            }),
            self_reference: SpinLock::new(Weak::new()),
            name,
            ino: vfs::tree::ino(),
            // Linux `shmem_file_setup`: what matters is who has the file.
            attributes: vfs::special::Attributes::new(0o777),
        });
        *memfd.self_reference.lock() = Arc::downgrade(&memfd);
        Ok((memfd, flags & MFD_CLOEXEC != 0))
    }

    pub fn seals(&self) -> u32 {
        self.state.lock().seals
    }

    pub fn add_seals(&self, mut seals: u32) -> Result<(), VfsError> {
        if seals
            & !(F_SEAL_SEAL
                | F_SEAL_SHRINK
                | F_SEAL_GROW
                | F_SEAL_WRITE
                | F_SEAL_FUTURE_WRITE
                | F_SEAL_EXEC)
            != 0
        {
            return Err(VfsError::InvalidArgument);
        }
        let _io = self.io.lock();
        let mut state = self.state.lock();
        if state.seals & F_SEAL_SEAL != 0 {
            return Err(VfsError::NotPermitted);
        }
        if seals & F_SEAL_EXEC != 0 && self.attributes.mode() & 0o111 != 0 {
            seals |= F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE;
        }
        // Linux mapping_deny_writable accounts for VM_MAYWRITE, even if the
        // mapping has temporarily been mprotected read-only.
        if seals & F_SEAL_WRITE != 0 && state.writable_maps != 0 {
            return Err(VfsError::Busy);
        }
        state.seals |= seals;
        Ok(())
    }

    pub(crate) fn shared_mapping(
        &self,
        prot: u32,
        max_prot: &mut u32,
    ) -> Result<Option<Arc<WritableMapping>>, VfsError> {
        use crate::user::address_space::PROT_WRITE;
        let owner = self
            .self_reference
            .lock()
            .upgrade()
            .ok_or(VfsError::NoDevice)?;
        let mut state = self.state.lock();
        if state.seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
            if prot & PROT_WRITE != 0 {
                return Err(VfsError::NotPermitted);
            }
            *max_prot &= !PROT_WRITE;
        }
        if *max_prot & PROT_WRITE == 0 {
            return Ok(None);
        }
        state.writable_maps += 1;
        drop(state);
        Ok(Some(Arc::new(WritableMapping(owner))))
    }

    // Anonymous MAP_SHARED and SysV objects reserve once, not once per
    // attachment. Ordinary sparse memfd files account instantiated pages.
    pub(crate) fn setup_shared(&self, size: u64, noreserve: bool) -> Result<(), VfsError> {
        if size > MAX_SIZE {
            return Err(VfsError::NoSpace);
        }
        let mut state = self.state.lock();
        if !commit::noreserve(noreserve) {
            commit::charge(size, 0)?;
            state.reserved = size;
        }
        state.size = size;
        Ok(())
    }
    fn ensure_page(state: &mut MemFdState, index: u64) -> Result<u64, VfsError> {
        if let Some(&frame) = state.pages.get(&index) {
            return Ok(frame);
        }
        if state.reserved == 0 {
            commit::charge(PAGE_SIZE, 0)?;
        }
        let frame = pmm::alloc(1).ok_or_else(|| {
            if state.reserved == 0 {
                commit::release(PAGE_SIZE);
            }
            VfsError::NoMemory
        })?;
        // SAFETY: the frame is freshly allocated and unpublished.
        unsafe { core::ptr::write_bytes(pmm::phys_to_virt(frame) as *mut u8, 0, 4096) };
        state.pages.insert(index, frame);
        Ok(frame)
    }

    /// Address of the page at `index`, created if missing. It stays valid for as
    /// long as the inode, because only dropping that frees pages.
    fn page(&self, index: u64) -> Result<*mut u8, VfsError> {
        let address = |frame| pmm::phys_to_virt(frame) as *mut u8;
        Self::ensure_page(&mut self.state.lock(), index).map(address)
    }

    fn read(&self, offset: u64, to: &IoBuffer<'_>, length: usize) -> Result<usize, VfsError> {
        let mut done = 0;
        while done < length {
            let position = offset.saturating_add(done as u64);
            let within = (position % PAGE_SIZE) as usize;
            let (page, count) = {
                let state = self.state.lock();
                if position >= state.size {
                    break;
                }
                let count = (PAGE_SIZE as usize - within)
                    .min(length - done)
                    .min(usize::try_from(state.size - position).unwrap_or(usize::MAX));
                (state.pages.get(&(position / PAGE_SIZE)).copied(), count)
            };
            let copied = match page {
                Some(frame) => {
                    // SAFETY: the frame lives as long as the inode, and the
                    // range stays within it.
                    let source = unsafe {
                        core::slice::from_raw_parts(
                            (pmm::phys_to_virt(frame) as *const u8).add(within),
                            count,
                        )
                    };
                    to.copy_to(done, source)
                }
                None => to.clear(done, count),
            };
            done += copied;
            if copied < count {
                if done == 0 {
                    return Err(VfsError::Fault);
                }
                break;
            }
        }
        Ok(done)
    }

    fn write(&self, offset: u64, from: &IoBuffer<'_>, length: usize) -> Result<usize, VfsError> {
        if length == 0 {
            return Ok(0);
        }
        let _io = self.io.lock();
        {
            let state = self.state.lock();
            if state.seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
                return Err(VfsError::NotPermitted);
            }
            let end = offset
                .checked_add(length as u64)
                .filter(|&end| end <= MAX_SIZE)
                .ok_or(VfsError::NoSpace)?;
            if state.seals & F_SEAL_GROW != 0 && end > state.size {
                return Err(VfsError::NotPermitted);
            }
        }
        let mut done = 0;
        let mut result = Ok(());
        while done < length && result.is_ok() {
            let position = offset + done as u64;
            let within = (position % PAGE_SIZE) as usize;
            let count = (PAGE_SIZE as usize - within).min(length - done);
            match self.page(position / PAGE_SIZE) {
                Ok(page) => {
                    // SAFETY: the page lives as long as the inode, and the
                    // range stays within it.
                    let copied = unsafe { from.copy_from(done, page.add(within), count) };
                    done += copied;
                    if copied < count {
                        result = Err(VfsError::Fault);
                    }
                }
                Err(error) => result = Err(error),
            }
        }
        if done == 0 {
            return result.map(|()| 0);
        }
        let mut state = self.state.lock();
        state.size = state.size.max(offset + done as u64);
        Ok(done)
    }

    pub fn file_name(&self) -> String {
        alloc::format!("/memfd:{}", self.name)
    }
}

impl Inode for MemFd {
    fn metadata(&self) -> Result<Stat, VfsError> {
        let size = self.state.lock().size;
        Ok(self
            .attributes
            .fill(Stat::simple(self.ino, InodeKind::Regular, 0, size)))
    }

    fn chmod(&self, mode: u32) -> Result<(), VfsError> {
        let _io = self.io.lock();
        if self.seals() & F_SEAL_EXEC != 0 && (mode ^ self.attributes.mode()) & 0o111 != 0 {
            return Err(VfsError::NotPermitted);
        }
        self.attributes.chmod(mode)
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<(), VfsError> {
        self.attributes.chown(uid, gid)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        let length = buf.len();
        self.read(offset, &IoBuffer::output(buf), length)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<usize, VfsError> {
        self.write(offset, &IoBuffer::input(buf), buf.len())
    }

    fn read_iter(
        &self,
        offset: u64,
        to: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        Some(self.read(offset, to, length))
    }

    fn write_iter(
        &self,
        offset: u64,
        from: &IoBuffer<'_>,
        length: usize,
    ) -> Option<Result<usize, VfsError>> {
        Some(self.write(offset, from, length))
    }

    fn truncate(&self, size: u64) -> Result<(), VfsError> {
        let _io = self.io.lock();
        let mut state = self.state.lock();
        if size > MAX_SIZE {
            return Err(VfsError::NoSpace);
        }
        if size < state.size && state.seals & F_SEAL_SHRINK != 0 {
            return Err(VfsError::NotPermitted);
        }
        if size > state.size && state.seals & F_SEAL_GROW != 0 {
            return Err(VfsError::NotPermitted);
        }
        // Pages past the new EOF are zeroed, not freed: other address spaces may
        // still map them, and a later grow must read back zeroes.
        if size < state.size {
            let first_whole = size.div_ceil(PAGE_SIZE);
            let frames: Vec<u64> = state
                .pages
                .range(first_whole..)
                .map(|(_, &frame)| frame)
                .collect();
            for frame in frames {
                // SAFETY: the frame stays owned by this inode.
                unsafe { core::ptr::write_bytes(pmm::phys_to_virt(frame) as *mut u8, 0, 4096) };
            }
            let within = (size % PAGE_SIZE) as usize;
            if within != 0
                && let Some(&frame) = state.pages.get(&(size / PAGE_SIZE))
            {
                // SAFETY: as above; the range stays within one page.
                unsafe {
                    core::ptr::write_bytes(
                        (pmm::phys_to_virt(frame) as *mut u8).add(within),
                        0,
                        4096 - within,
                    );
                }
            }
        }
        state.size = size;
        Ok(())
    }

    fn mmap(
        &self,
        space: &mut UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
    ) -> Result<(), VfsError> {
        if offset & 4095 != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let owner: Arc<dyn Inode> = self
            .self_reference
            .lock()
            .upgrade()
            .ok_or(VfsError::NoDevice)?;
        space.map_lazy(address, length, prot, 7, Some(owner), offset, true)
    }

    fn mmap_page(
        &self,
        space: &mut UserAddressSpace,
        page: u64,
        offset: u64,
        _prot: u32,
    ) -> Result<(), VfsError> {
        let owner: Arc<dyn Inode> = self
            .self_reference
            .lock()
            .upgrade()
            .ok_or(VfsError::NoDevice)?;
        let mut state = self.state.lock();
        // Touching past EOF is a bus error on Linux; there is no page to map.
        if offset >= state.size {
            return Err(VfsError::Fault);
        }
        let frame = Self::ensure_page(&mut state, offset / PAGE_SIZE)?;
        drop(state);
        pmm::retain(frame, 1).map_err(|_| VfsError::NoMemory)?;
        space
            .map_shared_page(page, frame, &owner, offset)
            .inspect_err(|_| {
                let _ = pmm::release(frame, 1);
            })
    }
}

/// Pin write capability until the last VMA derived from this map is gone.
pub(crate) struct WritableMapping(Arc<MemFd>);

impl Drop for WritableMapping {
    fn drop(&mut self) {
        self.0.state.lock().writable_maps -= 1;
    }
}

impl Drop for MemFd {
    fn drop(&mut self) {
        let state = self.state.lock();
        commit::release(if state.reserved != 0 {
            state.reserved
        } else {
            state.pages.len() as u64 * PAGE_SIZE
        });
        for frame in state.pages.values() {
            let _ = pmm::release(*frame, 1);
        }
    }
}

pub fn instance(fd: u64) -> Result<Arc<MemFd>, VfsError> {
    if fd > i32::MAX as u64 {
        return Err(VfsError::BadFileDescriptor);
    }
    let inode = vfs::current_fd_table()
        .read()
        .get(fd as usize)
        .ok_or(VfsError::BadFileDescriptor)?
        .file
        .inode
        .clone();
    let any: Arc<dyn core::any::Any + Send + Sync> = inode;
    any.downcast::<MemFd>()
        .map_err(|_| VfsError::InvalidArgument)
}

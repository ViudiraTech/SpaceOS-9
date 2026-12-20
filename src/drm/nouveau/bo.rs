/*
 *
 *       src/drm/nouveau/bo.rs
 *       Nouveau GEM buffer objects (VRAM via BAR1, coherent GART sysmem)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{NouveauBackend, abi};
use crate::{
    drm::{GemBacking, syncobj::Fence},
    mm::{pmm, vmm},
    sync::SpinLock,
    user::UserAddressSpace,
    vfs::{Inode, VfsError},
};
use alloc::{sync::Arc, vec::Vec};
use core::any::Any;

pub const PAGE: u64 = 4096;
const MAX_BO_SIZE: u64 = 1024 << 20;

/// Physical storage backing a [`NouveauBo`].
pub enum BoStorage {
    /// Device VRAM allocated from the backend free-list, mapped via BAR1 when
    /// CPU-accessible.
    Vram {
        offset: u64,
        bar1_phys: Option<u64>,
        backend: Arc<dyn NouveauBackend>,
    },
    /// Coherent system memory (GART) backed by pinned 4 KiB PMM frames.
    Gart { pages: Vec<u64>, kernel: u64 },
}

impl Drop for BoStorage {
    fn drop(&mut self) {
        match self {
            BoStorage::Vram {
                offset, backend, ..
            } => {
                backend.vram_free(*offset);
            }
            BoStorage::Gart { pages, kernel } => {
                let _ = vmm::unmap(*kernel, pages.len());
                for &page in pages.iter() {
                    let _ = pmm::free(page, 1);
                }
            }
        }
    }
}

/// Nouveau GEM buffer object with implicit reservation fences for `CPU_PREP`.
pub struct NouveauBo {
    pub domain: u32,
    pub size: u64,
    pub tile_mode: u32,
    pub tile_flags: u32,
    pub no_share: bool,
    pub storage: BoStorage,
    fences: SpinLock<Vec<Arc<Fence>>>,
}

impl NouveauBo {
    pub fn new(
        backend: &Arc<dyn NouveauBackend>,
        size: u64,
        align: u32,
        domain_req: u32,
        tile_mode: u32,
        tile_flags: u32,
    ) -> Result<Self, VfsError> {
        if size == 0 {
            return Err(VfsError::InvalidArgument);
        }
        if domain_req & !abi::GEM_DOMAIN_MASK != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let aligned_size = size
            .checked_add(PAGE - 1)
            .ok_or(VfsError::InvalidArgument)?
            & !(PAGE - 1);
        if aligned_size > MAX_BO_SIZE {
            return Err(VfsError::NoMemory);
        }
        let alignment = if align == 0 {
            PAGE
        } else {
            let a = u64::from(align);
            if !a.is_power_of_two() {
                return Err(VfsError::InvalidArgument);
            }
            a.max(PAGE)
        };
        let want_vram = domain_req & abi::GEM_DOMAIN_VRAM != 0;
        let want_gart = domain_req & abi::GEM_DOMAIN_GART != 0;
        let no_share = domain_req & abi::GEM_DOMAIN_NO_SHARE != 0;
        if !want_vram && !want_gart {
            return Err(VfsError::InvalidArgument);
        }

        // Prefer VRAM when requested; fall back to coherent GART if caller also
        // allows GART and VRAM allocation fails (matching Linux TTM placement).
        let (domain, storage) = if want_vram {
            match backend.vram_alloc(aligned_size, alignment) {
                Ok((offset, bar1_phys)) => {
                    let mut flags = abi::GEM_DOMAIN_VRAM;
                    if bar1_phys.is_some() {
                        flags |= abi::GEM_DOMAIN_MAPPABLE;
                    }
                    if no_share {
                        flags |= abi::GEM_DOMAIN_NO_SHARE;
                    }
                    (
                        flags,
                        BoStorage::Vram {
                            offset,
                            bar1_phys,
                            backend: backend.clone(),
                        },
                    )
                }
                Err(_) if want_gart => Self::alloc_gart(aligned_size, no_share)?,
                Err(err) => return Err(err),
            }
        } else {
            Self::alloc_gart(aligned_size, no_share)?
        };

        Ok(Self {
            domain,
            size: aligned_size,
            tile_mode,
            tile_flags,
            no_share,
            storage,
            fences: SpinLock::new(Vec::new()),
        })
    }

    fn alloc_gart(aligned_size: u64, no_share: bool) -> Result<(u32, BoStorage), VfsError> {
        let count = (aligned_size / PAGE) as usize;
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(phys) = pmm::alloc(1) else {
                for &p in &pages {
                    let _ = pmm::free(p, 1);
                }
                return Err(VfsError::NoMemory);
            };
            // SAFETY: freshly allocated exclusive PMM frame in HHDM.
            unsafe {
                core::ptr::write_bytes(pmm::phys_to_virt(phys) as *mut u8, 0, PAGE as usize);
            }
            pages.push(phys);
        }
        let Ok(region) = vmm::reserve(count) else {
            for &p in &pages {
                let _ = pmm::free(p, 1);
            }
            return Err(VfsError::NoMemory);
        };
        for (idx, &phys) in pages.iter().enumerate() {
            if vmm::map(region, idx, phys, false).is_err() {
                let _ = vmm::unmap(region.base(), idx);
                for &p in &pages {
                    let _ = pmm::free(p, 1);
                }
                return Err(VfsError::NoMemory);
            }
        }
        let mut flags = abi::GEM_DOMAIN_GART | abi::GEM_DOMAIN_MAPPABLE | abi::GEM_DOMAIN_COHERENT;
        if no_share {
            flags |= abi::GEM_DOMAIN_NO_SHARE;
        }
        Ok((
            flags,
            BoStorage::Gart {
                pages,
                kernel: region.base(),
            },
        ))
    }

    /// Physical address of the 4 KiB page at `bo_offset`, and whether it is
    /// in VRAM (`true`) or coherent system RAM (`false`).
    pub fn phys_at(&self, bo_offset: u64) -> Option<(u64, bool)> {
        if bo_offset >= self.size || bo_offset % PAGE != 0 {
            return None;
        }
        match &self.storage {
            BoStorage::Vram { offset, .. } => Some((*offset + bo_offset, true)),
            BoStorage::Gart { pages, .. } => {
                let idx = (bo_offset / PAGE) as usize;
                pages.get(idx).copied().map(|p| (p, false))
            }
        }
    }

    /// Attach a fence produced by `EXEC` or async `VM_BIND`.
    pub fn add_fence(&self, fence: Arc<Fence>) {
        let mut list = self.fences.lock();
        list.retain(|f| f.status() == 0);
        list.push(fence);
    }

    /// Wait on all attached fences (`NOUVEAU_GEM_CPU_PREP`).
    pub fn cpu_prep(&self, nowait: bool) -> Result<(), VfsError> {
        let pending: Vec<Arc<Fence>> = {
            let mut list = self.fences.lock();
            list.retain(|f| f.status() == 0);
            list.clone()
        };
        if nowait && !pending.is_empty() {
            return Err(VfsError::Busy);
        }
        for fence in pending {
            fence.wait()?;
        }
        Ok(())
    }

    pub fn is_vram(&self) -> bool {
        matches!(self.storage, BoStorage::Vram { .. })
    }

    /// Offset reported in `drm_nouveau_gem_info::offset` (valid for VM_BIND-less legacy info).
    pub fn legacy_offset(&self) -> u64 {
        match &self.storage {
            BoStorage::Vram { offset, .. } => *offset,
            BoStorage::Gart { .. } => 0,
        }
    }
}

impl GemBacking for NouveauBo {
    fn size(&self) -> u64 {
        self.size
    }

    fn vaddr(&self) -> Option<*mut u8> {
        match &self.storage {
            BoStorage::Gart { kernel, .. } => Some(*kernel as *mut u8),
            BoStorage::Vram { .. } => None,
        }
    }

    fn map_user(
        &self,
        space: &mut UserAddressSpace,
        address: u64,
        length: u64,
        offset: u64,
        prot: u32,
        owner: Arc<dyn Inode>,
    ) -> Result<(), VfsError> {
        match &self.storage {
            BoStorage::Gart { pages, .. } => {
                for done in (0..length).step_by(PAGE as usize) {
                    let phys = pages[((offset + done) / PAGE) as usize];
                    if space
                        .map_external(address + done, phys, prot, owner.clone())
                        .is_err()
                    {
                        let _ = space.unmap(address, done);
                        return Err(VfsError::NoMemory);
                    }
                }
                Ok(())
            }
            BoStorage::Vram { bar1_phys, .. } => {
                let Some(bar1) = *bar1_phys else {
                    return Err(VfsError::NoDevice);
                };
                for done in (0..length).step_by(PAGE as usize) {
                    let phys = bar1 + offset + done;
                    if space
                        .map_external_at(address + done, phys, 0, prot, owner.clone(), true)
                        .is_err()
                    {
                        let _ = space.unmap(address, done);
                        return Err(VfsError::NoMemory);
                    }
                }
                Ok(())
            }
        }
    }

    fn poll(&self) -> u32 {
        let mut list = self.fences.lock();
        list.retain(|f| f.status() == 0);
        if list.is_empty() { 1 | 4 } else { 0 }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

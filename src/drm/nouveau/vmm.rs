/*
 *
 *       src/drm/nouveau/vmm.rs
 *       Per-client GPU virtual address manager (drm_gpuvm / nouveau_uvmm)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Manages a client's GPU virtual address space for `VM_INIT` and `VM_BIND`,
//! mirroring Linux `drivers/gpu/drm/nouveau/nouveau_uvmm.c`:
//! * Tracks sparse VA reservations separately from memory-backed mappings so
//!   unmapping a BO inside a sparse region restores the underlying sparse PTEs.
//! * Splits/trims overlapping mappings on partial `MAP` / `UNMAP`.
//! * Programs real hardware GMMU page tables through [`NouveauBackend`] and
//!   flushes the GPU MMU TLB once per `VM_BIND` batch.

use super::{
    NouveauBackend, abi,
    bo::{NouveauBo, PAGE},
};
use crate::{drm::GemObject, sync::SpinLock, vfs::VfsError};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

#[derive(Clone)]
struct Mapping {
    end: u64,
    bo: Arc<GemObject>,
    bo_offset: u64,
}

#[derive(Clone, Copy)]
struct SparseRange {
    end: u64,
}

struct VmState {
    /// Hardware-owned GMMU virtual address space handle.
    hw_vas: u64,
    va_limit: u64,
    kernel_start: u64,
    kernel_end: u64,
    /// Memory-backed mappings keyed by inclusive `start`.
    mappings: BTreeMap<u64, Mapping>,
    /// Sparse VA reservations keyed by inclusive `start`.
    sparse: BTreeMap<u64, SparseRange>,
}

pub struct NouveauVm {
    backend: Arc<dyn NouveauBackend>,
    state: SpinLock<VmState>,
}

impl NouveauVm {
    pub fn new(
        backend: Arc<dyn NouveauBackend>,
        kernel_addr: u64,
        kernel_size: u64,
    ) -> Result<Self, VfsError> {
        let info = backend.info();
        let va_limit = 1u64.checked_shl(info.va_bits).unwrap_or(1u64 << 40);
        if kernel_addr % PAGE != 0 || kernel_size % PAGE != 0 {
            return Err(VfsError::InvalidArgument);
        }
        let kernel_end = kernel_addr
            .checked_add(kernel_size)
            .ok_or(VfsError::InvalidArgument)?;
        if kernel_end > va_limit {
            return Err(VfsError::InvalidArgument);
        }
        let hw_vas = backend.vm_create(kernel_addr, kernel_size)?;
        Ok(Self {
            backend,
            state: SpinLock::new(VmState {
                hw_vas,
                va_limit,
                kernel_start: kernel_addr,
                kernel_end,
                mappings: BTreeMap::new(),
                sparse: BTreeMap::new(),
            }),
        })
    }

    pub fn hw_vas(&self) -> u64 {
        self.state.lock().hw_vas
    }

    /// True if `[va, va + len)` is completely covered by live memory mappings.
    pub fn is_mapped(&self, va: u64, len: u64) -> bool {
        let Some(end) = va.checked_add(len) else {
            return false;
        };
        if len == 0 {
            return false;
        }
        let state = self.state.lock();
        let mut cursor = va;
        while cursor < end {
            let Some((&start, map)) = state.mappings.range(..=cursor).next_back() else {
                return false;
            };
            if start > cursor || map.end <= cursor {
                return false;
            }
            cursor = map.end;
        }
        true
    }

    /// Collect all BOs covering `[va, va + len)` for implicit BO fencing.
    pub fn objects_in_range(&self, va: u64, len: u64) -> Vec<Arc<GemObject>> {
        let Some(end) = va.checked_add(len) else {
            return Vec::new();
        };
        let state = self.state.lock();
        let mut out = Vec::new();
        for (&start, map) in state.mappings.iter() {
            if start >= end {
                break;
            }
            if map.end > va {
                out.push(map.bo.clone());
            }
        }
        out
    }

    /// Validate and apply one `VM_BIND` operation batch, flushing the GPU TLB
    /// if any page table entry changed.
    pub fn apply_ops(
        &self,
        ops: &[(abi::VmBindOp, Option<Arc<GemObject>>)],
    ) -> Result<Vec<Arc<GemObject>>, VfsError> {
        let mut state = self.state.lock();
        let mut dirty_tlb = false;
        let mut touched_bos = Vec::new();

        for (op, bo_opt) in ops {
            if op.pad != 0 || op.range == 0 || op.addr % PAGE != 0 || op.range % PAGE != 0 {
                return Err(VfsError::InvalidArgument);
            }
            let end = op
                .addr
                .checked_add(op.range)
                .ok_or(VfsError::InvalidArgument)?;
            if end > state.va_limit {
                return Err(VfsError::InvalidArgument);
            }
            // Reject bindings overlapping the kernel-managed VA window.
            if state.kernel_end > state.kernel_start
                && op.addr < state.kernel_end
                && end > state.kernel_start
            {
                return Err(VfsError::InvalidArgument);
            }
            let is_sparse = op.flags & abi::VM_BIND_SPARSE != 0;
            if op.flags & !abi::VM_BIND_SPARSE != 0 {
                return Err(VfsError::InvalidArgument);
            }
            match op.op {
                abi::VM_BIND_OP_MAP if is_sparse => {
                    if op.handle != 0 || op.bo_offset != 0 {
                        return Err(VfsError::InvalidArgument);
                    }
                    // Sparse regions cannot overwrite existing mappings.
                    if state
                        .mappings
                        .iter()
                        .any(|(&s, m)| s < end && m.end > op.addr)
                    {
                        return Err(VfsError::InvalidArgument);
                    }
                    self.insert_sparse(&mut state, op.addr, end)?;
                    dirty_tlb = true;
                }
                abi::VM_BIND_OP_MAP => {
                    let bo = bo_opt.as_ref().ok_or(VfsError::InvalidArgument)?;
                    let nbo = bo.backing::<NouveauBo>().ok_or(VfsError::InvalidArgument)?;
                    if op.bo_offset % PAGE != 0
                        || op
                            .bo_offset
                            .checked_add(op.range)
                            .is_none_or(|bo_end| bo_end > nbo.size)
                    {
                        return Err(VfsError::InvalidArgument);
                    }
                    // Remove any overlapping memory mapping before installing the new one.
                    self.remove_mappings(&mut state, op.addr, end, false)?;
                    // Program GMMU PTEs page-by-page (coalescing contiguous physical runs).
                    let mut off = 0u64;
                    while off < op.range {
                        let (phys, is_vram) = nbo
                            .phys_at(op.bo_offset + off)
                            .ok_or(VfsError::InvalidArgument)?;
                        let mut run = PAGE;
                        while off + run < op.range {
                            let Some((next_phys, next_vram)) =
                                nbo.phys_at(op.bo_offset + off + run)
                            else {
                                break;
                            };
                            if next_vram != is_vram || next_phys != phys + run {
                                break;
                            }
                            run += PAGE;
                        }
                        self.backend.vm_map(
                            state.hw_vas,
                            op.addr + off,
                            phys,
                            run,
                            is_vram,
                            nbo.tile_flags,
                        )?;
                        off += run;
                    }
                    state.mappings.insert(
                        op.addr,
                        Mapping {
                            end,
                            bo: bo.clone(),
                            bo_offset: op.bo_offset,
                        },
                    );
                    touched_bos.push(bo.clone());
                    dirty_tlb = true;
                }
                abi::VM_BIND_OP_UNMAP if is_sparse => {
                    if op.handle != 0 || op.bo_offset != 0 {
                        return Err(VfsError::InvalidArgument);
                    }
                    self.remove_mappings(&mut state, op.addr, end, false)?;
                    self.remove_sparse(&mut state, op.addr, end)?;
                    dirty_tlb = true;
                }
                abi::VM_BIND_OP_UNMAP => {
                    if op.handle != 0 || op.bo_offset != 0 {
                        return Err(VfsError::InvalidArgument);
                    }
                    self.remove_mappings(&mut state, op.addr, end, true)?;
                    dirty_tlb = true;
                }
                _ => return Err(VfsError::InvalidArgument),
            }
        }

        if dirty_tlb {
            self.backend.vm_tlb_flush(state.hw_vas)?;
        }
        Ok(touched_bos)
    }

    fn insert_sparse(&self, state: &mut VmState, start: u64, end: u64) -> Result<(), VfsError> {
        let mut merged_start = start;
        let mut merged_end = end;
        let overlapping: Vec<(u64, u64)> = state
            .sparse
            .iter()
            .filter(|(s, r)| **s <= end && r.end >= start)
            .map(|(s, r)| (*s, r.end))
            .collect();
        for (s, e) in overlapping {
            state.sparse.remove(&s);
            merged_start = merged_start.min(s);
            merged_end = merged_end.max(e);
        }
        self.backend
            .vm_map_sparse(state.hw_vas, start, end - start)?;
        state
            .sparse
            .insert(merged_start, SparseRange { end: merged_end });
        Ok(())
    }

    fn remove_sparse(&self, state: &mut VmState, start: u64, end: u64) -> Result<(), VfsError> {
        let overlapping: Vec<(u64, u64)> = state
            .sparse
            .iter()
            .filter(|(s, r)| **s < end && r.end > start)
            .map(|(s, r)| (*s, r.end))
            .collect();
        for (s, e) in overlapping {
            state.sparse.remove(&s);
            if s < start {
                state.sparse.insert(s, SparseRange { end: start });
            }
            if e > end {
                state.sparse.insert(end, SparseRange { end: e });
            }
            let un_s = s.max(start);
            let un_e = e.min(end);
            self.backend.vm_unmap(state.hw_vas, un_s, un_e - un_s)?;
        }
        Ok(())
    }

    fn remove_mappings(
        &self,
        state: &mut VmState,
        start: u64,
        end: u64,
        restore_sparse: bool,
    ) -> Result<(), VfsError> {
        let overlapping: Vec<(u64, Mapping)> = state
            .mappings
            .iter()
            .filter(|(s, m)| **s < end && m.end > start)
            .map(|(s, m)| (*s, m.clone()))
            .collect();
        for (s, m) in overlapping {
            state.mappings.remove(&s);
            if s < start {
                state.mappings.insert(
                    s,
                    Mapping {
                        end: start,
                        bo: m.bo.clone(),
                        bo_offset: m.bo_offset,
                    },
                );
            }
            if m.end > end {
                let delta = end - s;
                state.mappings.insert(
                    end,
                    Mapping {
                        end: m.end,
                        bo: m.bo.clone(),
                        bo_offset: m.bo_offset + delta,
                    },
                );
            }
            let un_s = s.max(start);
            let un_e = m.end.min(end);
            self.backend.vm_unmap(state.hw_vas, un_s, un_e - un_s)?;
            if restore_sparse {
                for (&ss, sr) in state.sparse.iter() {
                    if ss >= un_e {
                        break;
                    }
                    if sr.end > un_s {
                        let sp_s = ss.max(un_s);
                        let sp_e = sr.end.min(un_e);
                        self.backend
                            .vm_map_sparse(state.hw_vas, sp_s, sp_e - sp_s)?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for NouveauVm {
    fn drop(&mut self) {
        let hw_vas = self.state.lock().hw_vas;
        self.backend.vm_destroy(hw_vas);
    }
}

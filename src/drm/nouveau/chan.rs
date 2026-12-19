/*
 *
 *       src/drm/nouveau/chan.rs
 *       Nouveau hardware channels and EXEC pushbuf submission
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{NouveauBackend, abi, vmm::NouveauVm};
use crate::{drm::syncobj::Fence, vfs::VfsError};
use alloc::sync::Arc;

pub struct NouveauChannel {
    pub id: i32,
    pub hw_handle: u64,
    pub engine: u32,
    pub vm: Arc<NouveauVm>,
    backend: Arc<dyn NouveauBackend>,
}

impl NouveauChannel {
    pub fn alloc(
        backend: Arc<dyn NouveauBackend>,
        vm: Arc<NouveauVm>,
        id: i32,
        engine_mask: u32,
    ) -> Result<(Self, abi::ChannelAlloc), VfsError> {
        let info = backend.info();
        let engine = if engine_mask == 0 || engine_mask & abi::FIFO_ENGINE_GR != 0 {
            abi::FIFO_ENGINE_GR
        } else if engine_mask & abi::FIFO_ENGINE_CE != 0 {
            abi::FIFO_ENGINE_CE
        } else {
            return Err(VfsError::NotSupported);
        };
        let hw_handle = backend.channel_alloc(vm.hw_vas(), engine)?;
        let mut resp = abi::ChannelAlloc {
            fb_ctxdma_handle: 0,
            tt_ctxdma_handle: 0,
            channel: id,
            pushbuf_domains: abi::GEM_DOMAIN_VRAM | abi::GEM_DOMAIN_GART,
            notifier_handle: 0,
            subchan: [abi::Subchan::default(); 8],
            nr_subchan: 0,
        };
        // Populate standard NVIDIA subchannel assignments expected by NVK/libdrm.
        let mut n = 0usize;
        if engine == abi::FIFO_ENGINE_GR {
            if info.class_3d != 0 {
                resp.subchan[n] = abi::Subchan {
                    handle: info.class_3d,
                    grclass: info.class_3d,
                };
                n += 1;
            }
            if info.class_compute != 0 {
                resp.subchan[n] = abi::Subchan {
                    handle: info.class_compute,
                    grclass: info.class_compute,
                };
                n += 1;
            }
        }
        if info.class_copy != 0 {
            resp.subchan[n] = abi::Subchan {
                handle: info.class_copy,
                grclass: info.class_copy,
            };
            n += 1;
        }
        resp.nr_subchan = n as u32;
        Ok((
            Self {
                id,
                hw_handle,
                engine,
                vm,
                backend,
            },
            resp,
        ))
    }

    pub fn exec(&self, pushes: &[abi::ExecPush]) -> Result<Arc<Fence>, VfsError> {
        let info = self.backend.info();
        if pushes.len() > info.exec_push_max as usize {
            return Err(VfsError::InvalidArgument);
        }
        for push in pushes {
            if push.va_len == 0 || push.va % 4 != 0 || push.va_len % 4 != 0 {
                return Err(VfsError::InvalidArgument);
            }
            if push.flags & !abi::EXEC_PUSH_NO_PREFETCH != 0 {
                return Err(VfsError::InvalidArgument);
            }
            if !self.vm.is_mapped(push.va, u64::from(push.va_len)) {
                return Err(VfsError::Fault);
            }
        }
        let source = self.backend.channel_exec(self.hw_handle, pushes)?;
        let fence = Fence::from_source(source);
        // Attach the fence to every BO holding submitted push buffers so CPU_PREP
        // observes completion automatically.
        for push in pushes {
            for bo in self.vm.objects_in_range(push.va, u64::from(push.va_len)) {
                if let Some(nbo) = bo.backing::<super::bo::NouveauBo>() {
                    nbo.add_fence(fence.clone());
                }
            }
        }
        Ok(fence)
    }
}

impl Drop for NouveauChannel {
    fn drop(&mut self) {
        self.backend.channel_free(self.hw_handle);
    }
}

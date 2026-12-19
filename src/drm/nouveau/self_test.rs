/*
 *
 *       src/drm/nouveau/self_test.rs
 *       Boot self-test for the Linux-ABI nouveau DRM stack
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use super::{
    NouveauBackend, NouveauDevice, NouveauFile, NouveauInfo, abi,
    bo::PAGE,
    chan::NouveauChannel,
    vmm::NouveauVm,
};
use crate::{
    drm::{self, Driver, GemObject, syncobj::FenceSource},
    sync::SpinLock,
    vfs::VfsError,
};
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

struct MockFence {
    signaled: AtomicBool,
}

impl FenceSource for MockFence {
    fn status(&self) -> i32 {
        if self.signaled.load(Ordering::Acquire) {
            1
        } else {
            0
        }
    }

    fn wait(&self) -> Result<(), VfsError> {
        self.signaled.store(true, Ordering::Release);
        Ok(())
    }
}

#[derive(Default)]
struct MockState {
    next_vas: u64,
    next_chan: u64,
    next_vram: u64,
    vram_used: u64,
    vram_allocs: BTreeMap<u64, u64>,
    mapped: BTreeMap<(u64, u64), (u64, bool, bool)>, // (vas, va) -> (phys, is_vram, sparse)
    tlb_flushes: u64,
    exec_pushes: Vec<(u64, u32)>,
}

struct MockBackend {
    info: NouveauInfo,
    state: SpinLock<MockState>,
}

impl MockBackend {
    fn new() -> Self {
        Self {
            info: NouveauInfo {
                name: String::from("TU117 mock"),
                pci_address: String::from("0000:01:00.0"),
                pci_vendor: 0x10de,
                pci_device: 0x1f82,
                chipset_id: 0x167,
                fb_size: 4u64 << 30,
                vram_bar_size: 256u64 << 20,
                agp_size: 256u64 << 20,
                graph_units: 0x0001_0001,
                exec_push_max: 64,
                va_bits: 49,
                class_3d: abi::TU102_3D,
                class_compute: abi::TU102_COMPUTE,
                class_copy: abi::TU102_DMA_COPY_A,
                has_vma_tilemode: true,
                zcull: abi::GetZcullInfo {
                    width_align_pixels: 32,
                    height_align_pixels: 32,
                    ..Default::default()
                },
            },
            state: SpinLock::new(MockState {
                next_vas: 1,
                next_chan: 1,
                next_vram: 0x10_0000,
                ..Default::default()
            }),
        }
    }
}

impl NouveauBackend for MockBackend {
    fn info(&self) -> &NouveauInfo {
        &self.info
    }

    fn vram_used(&self) -> u64 {
        self.state.lock().vram_used
    }

    fn vram_alloc(&self, size: u64, align: u64) -> Result<(u64, Option<u64>), VfsError> {
        let mut st = self.state.lock();
        let addr = (st.next_vram + align - 1) & !(align - 1);
        st.next_vram = addr + size;
        st.vram_used += size;
        st.vram_allocs.insert(addr, size);
        Ok((addr, None))
    }

    fn vram_free(&self, offset: u64) {
        let mut st = self.state.lock();
        if let Some(sz) = st.vram_allocs.remove(&offset) {
            st.vram_used = st.vram_used.saturating_sub(sz);
        }
    }

    fn vm_create(&self, _kernel_addr: u64, _kernel_size: u64) -> Result<u64, VfsError> {
        let mut st = self.state.lock();
        let id = st.next_vas;
        st.next_vas += 1;
        Ok(id)
    }

    fn vm_destroy(&self, hw_vas: u64) {
        self.state.lock().mapped.retain(|&(v, _), _| v != hw_vas);
    }

    fn vm_map(
        &self,
        hw_vas: u64,
        va: u64,
        phys: u64,
        size: u64,
        is_vram: bool,
        _tile_flags: u32,
    ) -> Result<(), VfsError> {
        let mut st = self.state.lock();
        for off in (0..size).step_by(PAGE as usize) {
            st.mapped
                .insert((hw_vas, va + off), (phys + off, is_vram, false));
        }
        Ok(())
    }

    fn vm_map_sparse(&self, hw_vas: u64, va: u64, size: u64) -> Result<(), VfsError> {
        let mut st = self.state.lock();
        for off in (0..size).step_by(PAGE as usize) {
            st.mapped.insert((hw_vas, va + off), (0, false, true));
        }
        Ok(())
    }

    fn vm_unmap(&self, hw_vas: u64, va: u64, size: u64) -> Result<(), VfsError> {
        let mut st = self.state.lock();
        for off in (0..size).step_by(PAGE as usize) {
            st.mapped.remove(&(hw_vas, va + off));
        }
        Ok(())
    }

    fn vm_tlb_flush(&self, _hw_vas: u64) -> Result<(), VfsError> {
        self.state.lock().tlb_flushes += 1;
        Ok(())
    }

    fn channel_alloc(&self, _hw_vas: u64, _engine: u32) -> Result<u64, VfsError> {
        let mut st = self.state.lock();
        let id = st.next_chan;
        st.next_chan += 1;
        Ok(id)
    }

    fn channel_free(&self, _hw_chan: u64) {}

    fn channel_exec(
        &self,
        _hw_chan: u64,
        pushes: &[abi::ExecPush],
    ) -> Result<Arc<dyn FenceSource>, VfsError> {
        let mut st = self.state.lock();
        for p in pushes {
            st.exec_pushes.push((p.va, p.va_len));
        }
        Ok(Arc::new(MockFence {
            signaled: AtomicBool::new(true),
        }))
    }
}

pub fn run() {
    let backend: Arc<dyn NouveauBackend> = Arc::new(MockBackend::new());
    let dev = NouveauDevice::new(backend.clone());
    assert_eq!(dev.ioctl_descriptor(abi::NR_VM_BIND), Some((40, 3)));
    assert_eq!(dev.ioctl_descriptor(abi::NR_EXEC), Some((40, 3)));
    assert_eq!(dev.ioctl_descriptor(abi::NR_GET_ZCULL_INFO), Some((48, 2)));
    assert_eq!(dev.ioctl_descriptor(abi::NR_GEM_NEW), Some((48, 3)));

    // 1. Create a VM with a kernel-managed region and verify overlap rejection.
    let vm = Arc::new(NouveauVm::new(backend.clone(), 0x1_0000_0000, 0x20_0000).expect("vm init"));
    let bo_gart = Arc::new(
        super::bo::NouveauBo::new(
            &backend,
            8192,
            4096,
            abi::GEM_DOMAIN_GART | abi::GEM_DOMAIN_MAPPABLE,
            0,
            0,
        )
        .expect("gart bo"),
    );
    let bo_vram = Arc::new(
        super::bo::NouveauBo::new(&backend, 4096, 4096, abi::GEM_DOMAIN_VRAM, 0, 0)
            .expect("vram bo"),
    );
    assert_eq!(backend.vram_used(), 4096);
    let obj_gart = GemObject::new(bo_gart.clone());
    let obj_vram = GemObject::new(bo_vram.clone());

    // Sparse region -> map BO inside -> unmap BO -> sparse restored underneath.
    let base = 0x20_0000u64;
    vm.apply_ops(&[(
        abi::VmBindOp {
            op: abi::VM_BIND_OP_MAP,
            flags: abi::VM_BIND_SPARSE,
            addr: base,
            range: 4 * PAGE,
            ..Default::default()
        },
        None,
    )])
    .expect("map sparse");
    assert!(!vm.is_mapped(base, PAGE));

    vm.apply_ops(&[(
        abi::VmBindOp {
            op: abi::VM_BIND_OP_MAP,
            addr: base + PAGE,
            range: 2 * PAGE,
            ..Default::default()
        },
        Some(obj_gart.clone()),
    )])
    .expect("map gart inside sparse");
    assert!(vm.is_mapped(base + PAGE, 2 * PAGE));

    // Unmapping inside sparse region restores sparse PTEs.
    vm.apply_ops(&[(
        abi::VmBindOp {
            op: abi::VM_BIND_OP_UNMAP,
            addr: base + PAGE,
            range: PAGE,
            ..Default::default()
        },
        None,
    )])
    .expect("unmap middle page");
    assert!(!vm.is_mapped(base + PAGE, PAGE));
    assert!(vm.is_mapped(base + 2 * PAGE, PAGE));

    // Map VRAM BO over kernel-managed region must fail.
    assert_eq!(
        vm.apply_ops(&[(
            abi::VmBindOp {
                op: abi::VM_BIND_OP_MAP,
                addr: 0x1_0000_0000,
                range: PAGE,
                ..Default::default()
            },
            Some(obj_vram.clone()),
        )])
        .err(),
        Some(VfsError::InvalidArgument)
    );

    // 2. Allocate GR channel and verify subchannel classes match TU117.
    let (chan, resp) =
        NouveauChannel::alloc(backend.clone(), vm.clone(), 1, abi::FIFO_ENGINE_GR)
            .expect("channel alloc");
    assert_eq!(resp.nr_subchan, 3);
    assert_eq!(resp.subchan[0].grclass, abi::TU102_3D);
    assert_eq!(resp.subchan[1].grclass, abi::TU102_COMPUTE);
    assert_eq!(resp.subchan[2].grclass, abi::TU102_DMA_COPY_A);

    // Unmapped pushbuf fails with EFAULT; mapped pushbuf submits and fences BO.
    assert_eq!(
        chan.exec(&[abi::ExecPush {
            va: 0x99_0000,
            va_len: 16,
            flags: 0,
        }])
        .err(),
        Some(VfsError::Fault)
    );
    let fence = chan
        .exec(&[abi::ExecPush {
            va: base + 2 * PAGE,
            va_len: 16,
            flags: abi::EXEC_PUSH_NO_PREFETCH,
        }])
        .expect("exec");
    fence.wait().expect("fence wait");
    bo_gart.cpu_prep(false).expect("cpu prep");

    // 3. Drop VRAM BO and verify VRAM is returned to backend free-list.
    drop(obj_vram);
    drop(bo_vram);
    assert_eq!(backend.vram_used(), 0);
    // Keep unused imports clean in case of config changes.
    let _: fn(&NouveauFile, u64) -> Result<u64, VfsError> = NouveauFile::getparam;
    let _ = drm::fourcc::XRGB8888;
    crate::kinfo!("drm: nouveau uAPI self-test passed");
}

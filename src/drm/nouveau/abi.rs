/*
 *
 *       src/drm/nouveau/abi.rs
 *       Linux include/uapi/drm/nouveau_drm.h constants, ioctls and wire structs
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Exact ABI definitions matching Linux `include/uapi/drm/nouveau_drm.h`.
//! Verified against the host kernel headers by `tools/nouveau_abi_probe.c` and
//! `tools/check_nouveau_abi.py`.

use crate::drm::ioctl::{READ, WRITE};

pub const DRM_COMMAND_BASE: u8 = 0x40;

// ioctl numbers relative to DRM_COMMAND_BASE.
pub const NR_GETPARAM: u8 = DRM_COMMAND_BASE + 0x00; // 0x40
pub const NR_CHANNEL_ALLOC: u8 = DRM_COMMAND_BASE + 0x02; // 0x42
pub const NR_CHANNEL_FREE: u8 = DRM_COMMAND_BASE + 0x03; // 0x43
pub const NR_SVM_INIT: u8 = DRM_COMMAND_BASE + 0x08; // 0x48
pub const NR_SVM_BIND: u8 = DRM_COMMAND_BASE + 0x09; // 0x49
pub const NR_VM_INIT: u8 = DRM_COMMAND_BASE + 0x10; // 0x50
pub const NR_VM_BIND: u8 = DRM_COMMAND_BASE + 0x11; // 0x51
pub const NR_EXEC: u8 = DRM_COMMAND_BASE + 0x12; // 0x52
pub const NR_GET_ZCULL_INFO: u8 = DRM_COMMAND_BASE + 0x13; // 0x53
pub const NR_GEM_NEW: u8 = DRM_COMMAND_BASE + 0x40; // 0x80
pub const NR_GEM_PUSHBUF: u8 = DRM_COMMAND_BASE + 0x41; // 0x81
pub const NR_GEM_CPU_PREP: u8 = DRM_COMMAND_BASE + 0x42; // 0x82
pub const NR_GEM_CPU_FINI: u8 = DRM_COMMAND_BASE + 0x43; // 0x83
pub const NR_GEM_INFO: u8 = DRM_COMMAND_BASE + 0x44; // 0x84

pub fn ioctl_descriptor(nr: u8) -> Option<(usize, u32)> {
    let rw = READ | WRITE;
    Some(match nr {
        0x40 => (16, rw),
        0x42 => (88, rw),
        0x43 => (4, READ),
        0x48 => (16, rw),
        0x49 => (64, rw),
        0x50 => (16, rw),
        0x51 => (40, rw),
        0x52 => (40, rw),
        0x53 => (48, WRITE),
        0x80 => (48, rw),
        0x81 => (64, rw),
        0x82 => (8, READ),
        0x83 => (4, READ),
        0x84 => (40, rw),
        _ => return None,
    })
}

// NOUVEAU_GETPARAM_*
pub const GETPARAM_PCI_VENDOR: u64 = 3;
pub const GETPARAM_PCI_DEVICE: u64 = 4;
pub const GETPARAM_BUS_TYPE: u64 = 5;
pub const GETPARAM_FB_SIZE: u64 = 8;
pub const GETPARAM_AGP_SIZE: u64 = 9;
pub const GETPARAM_CHIPSET_ID: u64 = 11;
pub const GETPARAM_VM_VRAM_BASE: u64 = 12;
pub const GETPARAM_GRAPH_UNITS: u64 = 13;
pub const GETPARAM_PTIMER_TIME: u64 = 14;
pub const GETPARAM_HAS_BO_USAGE: u64 = 15;
pub const GETPARAM_HAS_PAGEFLIP: u64 = 16;
pub const GETPARAM_EXEC_PUSH_MAX: u64 = 17;
pub const GETPARAM_VRAM_BAR_SIZE: u64 = 18;
pub const GETPARAM_VRAM_USED: u64 = 19;
pub const GETPARAM_HAS_VMA_TILEMODE: u64 = 20;

// Bus types returned by GETPARAM_BUS_TYPE.
pub const NV_PCIE: u64 = 2;

// NOUVEAU_FIFO_ENGINE_*
pub const FIFO_ENGINE_GR: u32 = 0x01;
pub const FIFO_ENGINE_VP: u32 = 0x02;
pub const FIFO_ENGINE_PPP: u32 = 0x04;
pub const FIFO_ENGINE_BSP: u32 = 0x08;
pub const FIFO_ENGINE_CE: u32 = 0x30;
pub const FIFO_ENGINE_NVDEC: u32 = 0x300;

// NOUVEAU_GEM_DOMAIN_*
pub const GEM_DOMAIN_CPU: u32 = 1 << 0;
pub const GEM_DOMAIN_VRAM: u32 = 1 << 1;
pub const GEM_DOMAIN_GART: u32 = 1 << 2;
pub const GEM_DOMAIN_MAPPABLE: u32 = 1 << 3;
pub const GEM_DOMAIN_COHERENT: u32 = 1 << 4;
pub const GEM_DOMAIN_NO_SHARE: u32 = 1 << 5;

pub const GEM_DOMAIN_MASK: u32 = GEM_DOMAIN_CPU
    | GEM_DOMAIN_VRAM
    | GEM_DOMAIN_GART
    | GEM_DOMAIN_MAPPABLE
    | GEM_DOMAIN_COHERENT
    | GEM_DOMAIN_NO_SHARE;

// NOUVEAU_GEM_CPU_PREP_*
pub const GEM_CPU_PREP_NOWAIT: u32 = 0x01;
pub const GEM_CPU_PREP_WRITE: u32 = 0x04;

// Limits matching include/uapi/drm/nouveau_drm.h.
pub const GEM_MAX_BUFFERS: usize = 1024;
pub const GEM_MAX_RELOCS: usize = 1024;
pub const GEM_MAX_PUSH: usize = 512;

// DRM_NOUVEAU_SYNC_*
pub const SYNC_SYNCOBJ: u32 = 0x0;
pub const SYNC_TIMELINE_SYNCOBJ: u32 = 0x1;
pub const SYNC_TYPE_MASK: u32 = 0xf;

// DRM_NOUVEAU_VM_BIND_*
pub const VM_BIND_OP_MAP: u32 = 0x0;
pub const VM_BIND_OP_UNMAP: u32 = 0x1;
pub const VM_BIND_SPARSE: u32 = 1 << 8;
pub const VM_BIND_RUN_ASYNC: u32 = 0x1;

// DRM_NOUVEAU_EXEC_PUSH_*
pub const EXEC_PUSH_NO_PREFETCH: u32 = 0x1;

// Hardware class IDs (Turing TU10x/TU11x, Ampere GA10x, Ada AD10x).
pub const TURING_CHANNEL_GPFIFO_A: u32 = 0xc56f;
pub const AMPERE_CHANNEL_GPFIFO_A: u32 = 0xc76f;
pub const ADA_CHANNEL_GPFIFO_A: u32 = 0xc96f;
pub const TU102_3D: u32 = 0xc597;
pub const TU102_COMPUTE: u32 = 0xc5c0;
pub const TU102_DMA_COPY_A: u32 = 0xc5b5;
pub const GA102_3D: u32 = 0xc797;
pub const GA102_COMPUTE: u32 = 0xc7c0;
pub const AMPERE_DMA_COPY_B: u32 = 0xc7b5;
pub const AD102_3D: u32 = 0xc997;
pub const AD102_COMPUTE: u32 = 0xc9c0;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Subchan {
    pub handle: u32,
    pub grclass: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ChannelAlloc {
    pub fb_ctxdma_handle: u32,
    pub tt_ctxdma_handle: u32,
    pub channel: i32,
    pub pushbuf_domains: u32,
    pub notifier_handle: u32,
    pub subchan: [Subchan; 8],
    pub nr_subchan: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GemInfo {
    pub handle: u32,
    pub domain: u32,
    pub size: u64,
    pub offset: u64,
    pub map_handle: u64,
    pub tile_mode: u32,
    pub tile_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GemNew {
    pub info: GemInfo,
    pub channel_hint: u32,
    pub align: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Sync {
    pub flags: u32,
    pub handle: u32,
    pub timeline_value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmBindOp {
    pub op: u32,
    pub flags: u32,
    pub handle: u32,
    pub pad: u32,
    pub addr: u64,
    pub bo_offset: u64,
    pub range: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ExecPush {
    pub va: u64,
    pub va_len: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GetZcullInfo {
    pub width_align_pixels: u32,
    pub height_align_pixels: u32,
    pub pixel_squares_by_aliquots: u32,
    pub aliquot_total: u32,
    pub zcull_region_byte_multiplier: u32,
    pub zcull_region_header_size: u32,
    pub zcull_subregion_header_size: u32,
    pub subregion_count: u32,
    pub subregion_width_align_pixels: u32,
    pub subregion_height_align_pixels: u32,
    pub ctxsw_size: u32,
    pub ctxsw_align: u32,
}

const _: () = {
    assert!(core::mem::size_of::<ChannelAlloc>() == 88);
    assert!(core::mem::offset_of!(ChannelAlloc, subchan) == 20);
    assert!(core::mem::offset_of!(ChannelAlloc, nr_subchan) == 84);
    assert!(core::mem::size_of::<GemInfo>() == 40);
    assert!(core::mem::size_of::<GemNew>() == 48);
    assert!(core::mem::size_of::<Sync>() == 16);
    assert!(core::mem::size_of::<VmBindOp>() == 40);
    assert!(core::mem::size_of::<ExecPush>() == 16);
    assert!(core::mem::size_of::<GetZcullInfo>() == 48);
};

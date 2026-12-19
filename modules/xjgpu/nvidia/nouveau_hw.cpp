// SPDX-License-Identifier: Apache-2.0
//
// Real Turing/Ampere/Ada/Blackwell GSP-RM R570.190 hardware backend for
// SpaceKernel's Linux-ABI nouveau DRM stack (VM_BIND / EXEC / GEM / channels).
//
// Register & wire-format references verified against:
//   - NVIDIA open-gpu-kernel-modules 570.190 (tu102/dev_vm.h, clc46f.h)
//   - Linux drivers/gpu/drm/nouveau/nvkm/subdev/mmu/{vmmgp100,vmmtu102}.c
//   - SpaceKernel modules/xjgpu/nvidia/{rm.h,copy_engine.cpp,gr_channel.cpp}

#include "nouveau_hw.h"

#include <errno.h>
#include <stddef.h>
#include <spk_hal.h>

#ifndef ETIMEDOUT
#define ETIMEDOUT 110
#endif

#include "compute_engine.h"
#include "copy_engine.h"
#include "rm.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);
extern "C" void *memset(void *, int, __SIZE_TYPE__);

extern "C" {
typedef void *(*spk_nouveau_register_fn)(const struct spk_nouveau_info *info,
                                         const struct spk_nouveau_ops *ops, void *priv_data,
                                         unsigned int width, unsigned int height);
typedef void (*spk_nouveau_unregister_fn)(void *handle);

__attribute__((weak)) void *spk_nouveau_register(const struct spk_nouveau_info *info,
                                                 const struct spk_nouveau_ops *ops, void *priv_data,
                                                 unsigned int width, unsigned int height);
__attribute__((weak)) void  spk_nouveau_unregister(void *handle);
}

namespace gpu::nvidia {
namespace {

// Store optional weak exports in volatile pointers so clang emits R_X86_64_64
// relocations instead of PC32 (which overflows from high-half kernel VA to 0).
spk_nouveau_register_fn const volatile   g_opt_nouveau_register   = spk_nouveau_register;
spk_nouveau_unregister_fn const volatile g_opt_nouveau_unregister = spk_nouveau_unregister;

inline constexpr uint32_t kPageSize   = 4096U;
inline constexpr uint32_t kPtEntries  = 512U;
inline constexpr uint32_t kPd0Entries = 256U; // 16-byte dual entries covering 2 MiB each

// nouveau_drm.h engine constants (must match src/drm/nouveau/abi.rs).
inline constexpr uint32_t kEngineGr = 0x01U;
inline constexpr uint32_t kEngineCe = 0x30U;

// RM object classes & controls not already in rm.h.
inline constexpr uint32_t kGraphicsEngine   = 1U;
inline constexpr uint32_t kClassSubdevice   = 0x2080U;
inline constexpr uint32_t kContextBuffers   = 0x20800a32U;
inline constexpr uint32_t kCopyPhysicalCaps = 0x20802a07U;
inline constexpr uint32_t kRmInvalidCommand = 0x24U;
inline constexpr uint32_t kRmNotSupported   = 0x56U;
inline constexpr uint32_t kReservePdes      = 116U;
inline constexpr uint32_t kPromoteContext   = 111U;
inline constexpr uint32_t kPromoteVideo     = 4U;
inline constexpr uint32_t kPromoteCohSys    = 5U;
inline constexpr uint32_t kFecsEventId      = 9U;
inline constexpr uint32_t kPdeCoherent      = 4U;

inline constexpr uint32_t kTuring3dClass    = 0xc597U;
inline constexpr uint32_t kAmpere3dClass    = 0xc797U;
inline constexpr uint32_t kAda3dClass       = 0xc997U;
inline constexpr uint32_t kBlackwell3dClass = 0xce97U; // GB20x BLACKWELL_B

// Dedicated RM client namespaces distinct from CopyChannel (0xc1220000) and
// GrChannel (0xc1e00004 / 0xc1230000).
inline constexpr uint32_t kNvGoldenRoot = 0xc1e00010U;
inline constexpr uint32_t kNvMemClient  = 0xc2000000U;
inline constexpr uint32_t kNvChanBase   = 0xc2100000U;
inline constexpr uint32_t kHandleDev    = 1U;
inline constexpr uint32_t kHandleSubdev = 2U;
inline constexpr uint32_t kHandleVas    = 3U;
inline constexpr uint32_t kHandleChan   = 4U;
inline constexpr uint32_t kHandle3d     = 5U;
inline constexpr uint32_t kHandleComp   = 6U;
inline constexpr uint32_t kHandleCopy   = 7U;
inline constexpr uint32_t kGoldenChid   = 19U;
inline constexpr uint32_t kLiveChidBase = 24U;

// TU102/GA10x/AD10x/GB20x BAR0 virtual-function MMU invalidate registers
// (tu102/dev_vm.h, base 0xb80000, inside kCopyBarBytes = 0xbb1000).
inline constexpr uint32_t kMmuInvPdbLo = 0xb830a0U;
inline constexpr uint32_t kMmuInvPdbHi = 0xb830a4U;
inline constexpr uint32_t kMmuInvTrig  = 0xb830b0U;
inline constexpr uint32_t kMmuInvBar   = 0xb830b4U;

// GMMU PTE/PDE flags (vmmgp100.c & copy_engine.cpp).
inline constexpr uint64_t kVer2PdeCohSys = (2ULL << 1) | (1ULL << 3);
inline constexpr uint64_t kVer2PteValid  = 1ULL;
inline constexpr uint64_t kVer2PteCohSys = (2ULL << 1) | (1ULL << 3);
inline constexpr uint64_t kVer2PteSparse = 1ULL << 3; // VALID=0, VOL=1 (gp100_vmm_pgt_sparse)
inline constexpr uint64_t kVer3PdeCohSys = (2ULL << 1) | (2ULL << 3);
inline constexpr uint64_t kVer3PteValid  = 1ULL;
inline constexpr uint64_t kVer3PteCohSys = (2ULL << 1) | (1ULL << 3);
inline constexpr uint64_t kVer3PteSparse = 1ULL << 3;
inline constexpr uint64_t kDefaultKind   = 6ULL; // NV_MMU_PTE_KIND_GENERIC_MEMORY

// Reserved VA ranges inside each client VAS (when kernel window isn't given).
inline constexpr uint64_t kDefaultInternalVa = 0xfc00000000ULL;
inline constexpr uint64_t kGrSharedVa        = kGrVideoVa;      // 0x5000100000 (shared with golden)
inline constexpr uint64_t kGrLiveCtxVa       = 0x5010000000ULL; // live main/pm/patch slice mapping
inline constexpr uint64_t kGrFecsVa          = 0x5020000000ULL;
inline constexpr uint64_t kServerVa          = 4ULL << 30;
inline constexpr uint64_t kServerCoverage    = 512ULL << 20;

// GPFIFO & semaphore release constants (clc46f.h).
inline constexpr uint64_t kDeviceTimeoutNs = 2000000000ULL;
inline constexpr uint32_t kMaxExecPush    = 32U;
inline constexpr uint32_t kRingEntries    = 128U; // power of 2; fits max pushes + sem release
inline constexpr uint32_t kSemSlots       = 64U;
inline constexpr uint32_t kSemAddrLo      = 0x5cU;
inline constexpr uint32_t kSemOpRelease   = 0x1U;
inline constexpr uint32_t kSemReleaseWfi  = 1U << 20;
inline constexpr uint32_t kSemPayload64   = 1U << 24;
inline constexpr uint32_t kUserdGetOffset = 0x88U;
inline constexpr uint32_t kChanCmdStride  = 0x10000U; // 64 KiB internal VA slice per channel
inline constexpr uint32_t kMaxVramRecords = 4096U;
inline constexpr uint32_t kMaxChannels    = 64U;

constexpr uint32_t class_3d_for(GspArchitecture arch)
{
    switch (arch)
    {
    case GspArchitecture::Turing: return kTuring3dClass;
    case GspArchitecture::Ampere: return kAmpere3dClass;
    case GspArchitecture::Ada: return kAda3dClass;
    case GspArchitecture::Blackwell: return kBlackwell3dClass;
    }
    return 0;
}

constexpr uint64_t align_up(uint64_t value, uint64_t align)
{
    return (value + align - 1ULL) & ~(align - 1ULL);
}

constexpr bool is_pow2(uint64_t value)
{
    return value != 0 && (value & (value - 1ULL)) == 0;
}

// Cooperative mutex safe to hold across spk_msleep / GSP RPC waits.
struct CoopLock
{
    volatile uint32_t state;

    void lock()
    {
        while (__atomic_exchange_n(&state, 1U, __ATOMIC_ACQUIRE) != 0U)
            spk_msleep(1);
    }

    void unlock()
    {
        __atomic_store_n(&state, 0U, __ATOMIC_RELEASE);
    }
};

struct LockGuard
{
    CoopLock &m;
    explicit LockGuard(CoopLock &lock) : m(lock) { m.lock(); }
    ~LockGuard() { m.unlock(); }
};

struct ContextRequirement
{
    uint32_t bytes, alignment;
    bool available() const { return bytes && bytes != __UINT32_MAX__; }
};

struct ContextRequirements
{
    ContextRequirement engine[8][26];
};
static_assert(sizeof(ContextRequirements) == 1664);

struct ReservePdesRpc
{
    uint32_t client, vas, subdevice, subdevice_index;
    uint64_t coverage, first, last;
    uint32_t count, reserved;
    struct Level
    {
        uint64_t physical, bytes;
        uint32_t aperture;
        uint8_t shift, reserved[3];
    } levels[6];
};
static_assert(sizeof(ReservePdesRpc) == 192 && __builtin_offsetof(ReservePdesRpc, levels) == 48);

struct PromoteRpc
{
    uint32_t client, subdevice;
    uint32_t engine, memory_client, chid, channel_client, channel, virtual_memory;
    uint64_t address, bytes;
    uint32_t count, reserved;
    struct Entry
    {
        uint64_t physical, address, bytes;
        uint32_t physical_attributes;
        uint16_t id;
        uint8_t initialize, nonmapped;
    } entries[16];
};
static_assert(sizeof(PromoteRpc) == 568 && __builtin_offsetof(PromoteRpc, entries) == 56);

struct CopyEngineCaps
{
    uint32_t engine;
    uint8_t caps[2], reserved[2];
};

struct VramSlice
{
    uint64_t offset;
    uint64_t size;
    uint32_t rm_handle;
    bool used;
};

struct PtNode
{
    GpuDmaBuffer dma;
    uint64_t *virt;
    PtNode *children[kPtEntries];
};

struct NvVas
{
    uint64_t id;
    bool ver3;
    PtNode *root;
    uint64_t internal_base;
    uint64_t internal_limit;
    uint32_t next_slot;
    bool gr_shared_mapped;
    CoopLock lock;
};

struct alignas(kPageSize) ChanCmdMem
{
    uint64_t gpfifo[kRingEntries];
    alignas(256) uint32_t sem_push[kSemSlots][8];
    alignas(256) uint64_t sem_value;
    uint64_t pad[7];
};
static_assert(sizeof(ChanCmdMem) <= kChanCmdStride);

struct NvChannel
{
    bool in_use;
    uint32_t slot;
    uint32_t rm_client;
    uint32_t engine_type; // kEngineGr or kEngineCe
    uint32_t hw_engine;
    uint32_t runlist;
    uint32_t chid;
    uint32_t token;
    NvVas *vas;
    uint64_t cmd_va;
    GpuDmaBuffer cmd_dma;
    GpuDmaBuffer userd_dma;
    GpuDmaBuffer methods_dma;
    VramSlice instance_vram;
    VramSlice ctx_vram[3]; // live GR main, pm, patch
    uint32_t put;
    uint64_t next_fence;
    uint32_t sem_idx;
    CoopLock lock;
};

struct GrTemplateState
{
    bool queried;
    bool available;
    bool golden_ready;
    uint32_t runlist;
    uint32_t methods_bytes;
    uint32_t fecs_bytes;
    uint32_t fecs_alignment;
    uint64_t golden_offsets[12];
    uint64_t golden_sizes[12];
    uint64_t live_offsets[3];
    uint64_t live_sizes[3];
    uint64_t instance_offset[2];
    uint64_t method_offset[2];
    uint64_t arena_bytes;
    VramSlice arena_vram;
    GpuDmaBuffer golden_cmd;
    GpuDmaBuffer golden_fecs;
    GpuDmaBuffer golden_tables;
    uint64_t fecs_phys;
};

struct NouveauHwState
{
    void *drm_handle;
    GpuPciDevice pci;
    GspSession *session;
    BootRegisters io;
    bool ver3;
    bool mem_client_ready;
    uint32_t next_mem_handle;
    uint32_t next_vas_id;
    uint64_t vram_used_bytes;
    uint32_t ce_engine;
    uint32_t ce_runlist;
    bool ce_ready;
    char name_buf[96];
    char bdf_buf[32];
    CoopLock rm_lock;
    CoopLock vram_lock;
    VramSlice *vram_records;
    uint32_t vram_cap;
    NvChannel channels[kMaxChannels];
    GrTemplateState gr;
};

NouveauHwState g_hw{};

// ---- Formatting helper for PCI BDF & GPU name ------------------------------

void hex_byte(char *out, uint8_t v)
{
    static const char hex[] = "0123456789abcdef";
    out[0] = hex[(v >> 4) & 0xf];
    out[1] = hex[v & 0xf];
}

void hex_u16(char *out, uint16_t v)
{
    hex_byte(out, uint8_t(v >> 8));
    hex_byte(out + 2, uint8_t(v & 0xff));
}

void format_bdf(const GpuPciDevice &pci, char *out)
{
    hex_u16(out, pci.segment);
    out[4] = ':';
    hex_byte(out + 5, pci.bus);
    out[7] = ':';
    hex_byte(out + 8, pci.slot);
    out[10] = '.';
    out[11] = char('0' + (pci.function & 7U));
    out[12] = '\0';
}

void append_str(char *dst, size_t cap, size_t &len, const char *s)
{
    while (s && *s && len + 1 < cap)
        dst[len++] = *s++;
    dst[len] = '\0';
}

void append_u32(char *dst, size_t cap, size_t &len, uint32_t v)
{
    char tmp[16];
    size_t n = 0;
    if (v == 0) tmp[n++] = '0';
    while (v && n < sizeof(tmp))
    {
        tmp[n++] = char('0' + (v % 10U));
        v /= 10U;
    }
    while (n && len + 1 < cap)
        dst[len++] = tmp[--n];
    dst[len] = '\0';
}

uint32_t status_to_errno(G2DStatus st)
{
    switch (st)
    {
    case G2D_OK: return 0;
    case G2D_NO_MEMORY: return uint32_t(-ENOMEM);
    case G2D_BUSY: return uint32_t(-EBUSY);
    case G2D_INVALID: return uint32_t(-EINVAL);
    case G2D_UNSUPPORTED: return uint32_t(-ENOSYS);
    case G2D_TIMED_OUT: return uint32_t(-ETIMEDOUT);
    default: return uint32_t(-EIO);
    }
}

// ---- RM VRAM allocator (caller does NOT hold rm_lock) ----------------------

bool ensure_mem_client_locked()
{
    if (g_hw.mem_client_ready) return true;
    if (!g_hw.session || !g_hw.session->can_submit()) return false;
    GspRm rm(*g_hw.session, g_hw.io, kNvMemClient);
    RootParams root{};
    root.client = kNvMemClient;
    root.pid    = 0xffffffffU;
    memcpy(root.name, "SPK Nouveau VRAM", 17);
    BootResult r = rm.allocate("nv-mem-client", 0, kNvMemClient, kClassRoot, &root, sizeof(root));
    if (r.status != G2D_OK) return false;
    DeviceParams dev{};
    dev.share = kNvMemClient;
    r = rm.allocate("nv-mem-dev", kNvMemClient, kNvMemClient + kHandleDev, kClassDevice, &dev, sizeof(dev));
    if (r.status != G2D_OK)
    {
        rm.free_client("nv-mem-free");
        return false;
    }
    g_hw.mem_client_ready = true;
    g_hw.next_mem_handle  = kNvMemClient + 0x10U;
    return true;
}

int rm_vram_alloc_internal(uint64_t size, uint64_t align, VramSlice &out)
{
    out = {};
    const uint64_t aligned_size  = align_up(size, kPageSize);
    const uint64_t aligned_align = align < kPageSize ? kPageSize : align;
    if (!aligned_size || !is_pow2(aligned_align)) return -EINVAL;

    uint32_t handle = 0;
    VideoAllocation alloc{};
    {
        LockGuard rg(g_hw.rm_lock);
        if (!ensure_mem_client_locked()) return -EIO;
        handle = g_hw.next_mem_handle++;
        alloc.type      = 6U;        // NVOS32_TYPE_DMA
        alloc.flags     = 0x100U;    // enforce requested alignment
        alloc.attr      = 2U << 27;  // contiguous VRAM, pitch layout
        alloc.size      = aligned_size;
        alloc.alignment = aligned_align;
        alloc.numa_node = 0xffffffffU;
        GspRm rm(*g_hw.session, g_hw.io, kNvMemClient);
        BootResult r = rm.allocate("nv-vram-alloc", kNvMemClient + kHandleDev, handle, kClassVideoMemory,
                                   &alloc, sizeof(alloc), true);
        if (r.status != G2D_OK) return int(status_to_errno(r.status));
    }

    if (alloc.offset >= g_hw.session->vram_bytes || alloc.size < aligned_size ||
        alloc.size > g_hw.session->vram_bytes - alloc.offset)
    {
        LockGuard rg(g_hw.rm_lock);
        uint32_t params[4]{kNvMemClient, kNvMemClient + kHandleDev, handle, 0};
        uint32_t recv = 0;
        GspRm(*g_hw.session, g_hw.io, kNvMemClient).request("nv-vram-bad-free", kGspRmFree, params, sizeof(params), recv);
        return -EIO;
    }

    out = {alloc.offset, alloc.size, handle, true};
    return 0;
}

void rm_vram_free_internal(const VramSlice &slice)
{
    if (!slice.used || !slice.rm_handle) return;
    LockGuard rg(g_hw.rm_lock);
    if (!g_hw.mem_client_ready || !g_hw.session || g_hw.session->transport_failed) return;
    uint32_t params[4]{kNvMemClient, kNvMemClient + kHandleDev, slice.rm_handle, 0};
    uint32_t recv = 0;
    GspRm(*g_hw.session, g_hw.io, kNvMemClient).request("nv-vram-free", kGspRmFree, params, sizeof(params), recv);
}

// ---- Dynamic 4/5-level GMMU page table manager -----------------------------

PtNode *alloc_pt_node()
{
    auto *node = static_cast<PtNode *>(spk_kzalloc(sizeof(PtNode)));
    if (!node) return nullptr;
    if (gpu_dma_allocate(kPageSize, &node->dma) != G2D_OK)
    {
        spk_kfree(node);
        return nullptr;
    }
    memset(node->dma.data, 0, kPageSize);
    node->virt = static_cast<uint64_t *>(node->dma.data);
    return node;
}

void free_pt_tree(PtNode *node)
{
    if (!node) return;
    for (uint32_t i = 0; i < kPtEntries; ++i)
    {
        if (node->children[i])
            free_pt_tree(node->children[i]);
    }
    gpu_dma_release(&node->dma);
    spk_kfree(node);
}

uint64_t encode_pde(uint64_t child_phys, bool ver3)
{
    if (ver3) return child_phys | kVer3PdeCohSys;
    return (child_phys >> 4) | kVer2PdeCohSys;
}

uint64_t encode_pte(uint64_t phys, bool is_vram, uint32_t tile_flags, bool ver3)
{
    const uint64_t kind = (tile_flags & 0xffU) ? uint64_t(tile_flags & 0xffU) : kDefaultKind;
    if (ver3)
        return phys | kVer3PteValid | (is_vram ? 0ULL : kVer3PteCohSys) | (kind << 8);
    return (phys >> 4) | kVer2PteValid | (is_vram ? 0ULL : kVer2PteCohSys) | (kind << 56);
}

uint64_t encode_sparse_pte(bool ver3)
{
    return ver3 ? kVer3PteSparse : kVer2PteSparse;
}

// Walks PDE4 (ver3 only) -> PDE3 -> PDE2 -> PDE1 -> PDE0 (dual 16B) -> SPT.
PtNode *ensure_spt_locked(NvVas *vas, uint64_t va, bool create)
{
    static constexpr uint32_t kShiftsVer3[] = {56U, 47U, 38U, 29U};
    static constexpr uint32_t kShiftsVer2[] = {47U, 38U, 29U};
    const uint32_t *shifts = vas->ver3 ? kShiftsVer3 : kShiftsVer2;
    const uint32_t upper   = vas->ver3 ? 4U : 3U;

    PtNode *cur = vas->root;
    if (!cur) return nullptr;

    for (uint32_t lvl = 0; lvl < upper; ++lvl)
    {
        const uint32_t idx = uint32_t((va >> shifts[lvl]) & 511U);
        if (lvl == 0 && !vas->ver3 && idx >= 4U) return nullptr;
        if (lvl == 0 && vas->ver3 && idx >= 2U) return nullptr;

        if (!cur->children[idx])
        {
            if (!create) return nullptr;
            PtNode *child = alloc_pt_node();
            if (!child) return nullptr;
            cur->children[idx] = child;
            __atomic_store_n(&cur->virt[idx], encode_pde(child->dma.physical, vas->ver3), __ATOMIC_RELEASE);
        }
        cur = cur->children[idx];
    }

    // Dual-entry PDE0 covers bits 28:21 (256 x 16-byte entries = 4 KiB).
    const uint32_t pd0_idx = uint32_t((va >> 21) & (kPd0Entries - 1U));
    if (!cur->children[pd0_idx])
    {
        if (!create) return nullptr;
        PtNode *spt = alloc_pt_node();
        if (!spt) return nullptr;
        cur->children[pd0_idx] = spt;
        __atomic_store_n(&cur->virt[pd0_idx * 2U + 0U], 0ULL, __ATOMIC_RELEASE);
        __atomic_store_n(&cur->virt[pd0_idx * 2U + 1U], encode_pde(spt->dma.physical, vas->ver3), __ATOMIC_RELEASE);
    }
    return cur->children[pd0_idx];
}

int vas_write_range_locked(NvVas *vas, uint64_t va, uint64_t phys, uint64_t size, int mode,
                           bool is_vram, uint32_t tile_flags)
{
    // mode: 0 = unmap, 1 = map, 2 = sparse
    if (!vas || (va & (kPageSize - 1U)) || (size & (kPageSize - 1U)) || !size) return -EINVAL;
    const uint64_t limit = vas->ver3 ? (1ULL << 57) : (1ULL << 49);
    if (va >= limit || size > limit - va) return -EINVAL;

    uint64_t off = 0;
    while (off < size)
    {
        const uint64_t cur_va = va + off;
        const uint32_t ptei   = uint32_t((cur_va >> 12) & (kPtEntries - 1U));
        const uint64_t chunk  = (uint64_t(kPtEntries - ptei) * kPageSize < (size - off))
                                    ? (uint64_t(kPtEntries - ptei) * kPageSize)
                                    : (size - off);
        const uint32_t count  = uint32_t(chunk / kPageSize);
        PtNode *spt = ensure_spt_locked(vas, cur_va, mode != 0);
        if (!spt)
        {
            if (mode == 0)
            {
                off += chunk;
                continue;
            }
            return -ENOMEM;
        }
        for (uint32_t i = 0; i < count; ++i)
        {
            uint64_t pte = 0ULL;
            if (mode == 1)
                pte = encode_pte(phys + off + uint64_t(i) * kPageSize, is_vram, tile_flags, vas->ver3);
            else if (mode == 2)
                pte = encode_sparse_pte(vas->ver3);
            __atomic_store_n(&spt->virt[ptei + i], pte, __ATOMIC_RELEASE);
        }
        off += chunk;
    }
    return 0;
}

int vas_tlb_flush_hw(NvVas *vas)
{
    if (!vas || !vas->root) return -EINVAL;
    if (!g_hw.io.read32 || !g_hw.io.write32 || g_hw.io.bar_bytes < kMmuInvBar)
        return -ENOSYS;

    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    LockGuard rg(g_hw.rm_lock);
    const uint64_t pdb = vas->root->dma.physical;
    // NV_VIRTUAL_FUNCTION_PRIV_MMU_INVALIDATE_PDB: APERTURE_SYS_MEM=1 (bit 1), ADDR=pdb[39:12] at bits 31:4.
    const uint32_t lo = uint32_t((pdb >> 8) & 0xfffffff0ULL) | 0x2U;
    const uint32_t hi = uint32_t((pdb >> 40) & 0xfffffULL);
    g_hw.io.write32(g_hw.io.context, kMmuInvPdbLo, lo);
    g_hw.io.write32(g_hw.io.context, kMmuInvPdbHi, hi);
    // TRIGGER (bit 31) | SYS_MEMBAR (bit 6) | ALL_VA (bit 0).
    g_hw.io.write32(g_hw.io.context, kMmuInvTrig, 0x80000000U | (1U << 6) | 1U);

    const uint64_t start = gpu_now_ns();
    while (g_hw.io.read32(g_hw.io.context, kMmuInvTrig) & 0x80000000U)
    {
        if (gpu_now_ns() - start > 100000000ULL) // 100 ms
            return -ETIMEDOUT;
        spk_udelay(5);
    }
    return 0;
}

// ---- Engine discovery & GR golden template ---------------------------------

int query_ce_topology_locked()
{
    if (g_hw.ce_ready) return 0;
    GspRm rm(*g_hw.session, g_hw.io, g_hw.session->internal_client);
    FifoTopology topo{};
    BootResult r = rm.fifo_topology("nv-ce-topo", topo);
    if (r.status != G2D_OK) return int(status_to_errno(r.status));

    const uint32_t graphics_mask = g_hw.session->architecture == GspArchitecture::Blackwell
                                       ? g_hw.io.read32(g_hw.io.context, 0x1040d8U)
                                       : (g_hw.session->architecture == GspArchitecture::Turing ? 0U : 3U);
    if (graphics_mask == 0xffffffffU) return -EIO;

    bool first = true;
    for (uint32_t i = 0; i < topo.count; ++i)
    {
        const auto &[type, runlist, host_driven] = topo.routes[i];
        if (!host_driven || type < 9U || type > 28U || runlist >= 0x7fU) continue;
        const uint32_t index = type - 9U;
        if (graphics_mask & (1U << index)) continue;
        bool shared_gr = false;
        for (uint32_t j = 0; j < topo.count; ++j)
        {
            const auto &peer = topo.routes[j];
            shared_gr |= peer.runlist == runlist && peer.engine_type >= 1U && peer.engine_type <= 8U;
        }
        if (shared_gr) continue;
        const uint32_t cand = index < 10U ? 9U + index : 0x34U + index - 10U;
        CopyEngineCaps caps{cand, {}, {}};
        const auto phys = rm.control("nv-ce-caps", g_hw.session->internal_client,
                                     g_hw.session->internal_subdevice, kCopyPhysicalCaps,
                                     &caps, sizeof(caps), true);
        const bool legacy = first && phys.rpc_acknowledged && phys.detail == kRmInvalidCommand;
        first = false;
        if (!legacy)
        {
            if (phys.status != G2D_OK)
            {
                if (phys.rpc_acknowledged && phys.detail == kRmNotSupported) continue;
                return int(status_to_errno(phys.status));
            }
            if ((caps.caps[0] & 0x21U) != 0x20U) continue; // SYSMEM without GR-only flag
        }
        g_hw.ce_engine  = cand;
        g_hw.ce_runlist = runlist;
        g_hw.ce_ready   = true;
        return 0;
    }
    return -ENOSYS;
}

bool valid_ctx_align(uint32_t align)
{
    return align != 0 && align <= (2U << 20) && (align & (align - 1U)) == 0;
}

bool reserve_gr_slice(uint64_t &end, uint64_t bytes, uint32_t align, uint64_t &off, uint64_t &sz)
{
    const uint64_t start = align_up(kGrSharedVa + end, align) - kGrSharedVa;
    if (!bytes || start >= kCopyMaxVideoBytes || bytes > kCopyMaxVideoBytes - start) return false;
    off = start;
    sz  = bytes;
    end = start + bytes;
    return true;
}

int query_gr_layout_locked()
{
    auto &gr = g_hw.gr;
    if (gr.queried) return gr.available ? 0 : -ENOSYS;
    gr.queried = true;

    GspRm rm(*g_hw.session, g_hw.io, g_hw.session->internal_client);
    FifoTopology topo{};
    if (rm.fifo_topology("nv-gr-topo", topo).status != G2D_OK) return -ENOSYS;
    gr.runlist = 0x7fU;
    for (uint32_t i = 0; i < topo.count; ++i)
    {
        const auto &[type, runlist, host_driven] = topo.routes[i];
        if (!host_driven || type != kGraphicsEngine) continue;
        if (gr.runlist != 0x7fU || runlist >= 0x7fU) return -ENOSYS;
        gr.runlist = runlist;
    }
    if (gr.runlist == 0x7fU) return -ENOSYS;

    ContextRequirements reqs{};
    if (rm.control("nv-gr-ctx-sizes", g_hw.session->internal_client,
                   g_hw.session->internal_subdevice, kContextBuffers,
                   &reqs, sizeof(reqs), true).status != G2D_OK)
        return -ENOSYS;
    uint32_t methods = 0;
    if (rm.control("nv-gr-methods", g_hw.session->internal_client,
                   g_hw.session->internal_subdevice, kMethodBufferBytes,
                   &methods, sizeof(methods), true).status != G2D_OK)
        return -ENOSYS;
    if (!methods || methods > (1U << 20)) return -ENOSYS;
    gr.methods_bytes = methods;

    const auto &r = reqs.engine[0];
    constexpr uint32_t kMain = 0, kPm = 9, kPatch = 16, kFecs = 23, kPrivMap = 24;
    uint64_t end = 0;
    uint64_t dummy_sz = 0;
    if (!reserve_gr_slice(end, kPageSize, kPageSize, gr.instance_offset[0], dummy_sz) ||
        !reserve_gr_slice(end, methods, kPageSize, gr.method_offset[0], dummy_sz))
        return -ENOSYS;
    if (!r[kMain].available() || !valid_ctx_align(r[kMain].alignment) ||
        !reserve_gr_slice(end, align_up(uint64_t(r[kMain].bytes) + 0x40000ULL, r[kMain].alignment),
                          r[kMain].alignment > kPageSize ? r[kMain].alignment : kPageSize,
                          gr.golden_offsets[0], gr.golden_sizes[0]))
        return -ENOSYS;
    if (!r[kPatch].available() || !valid_ctx_align(r[kPatch].alignment) ||
        !reserve_gr_slice(end, align_up(r[kPatch].bytes, r[kPatch].alignment),
                          r[kPatch].alignment > kPageSize ? r[kPatch].alignment : kPageSize,
                          gr.golden_offsets[2], gr.golden_sizes[2]))
        return -ENOSYS;
    if (r[kPrivMap].available())
    {
        if (!valid_ctx_align(r[kPrivMap].alignment)) return -ENOSYS;
        const uint32_t a = r[kPrivMap].alignment > kPageSize ? r[kPrivMap].alignment : kPageSize;
        const uint64_t s = align_up(r[kPrivMap].bytes, r[kPrivMap].alignment);
        if (!reserve_gr_slice(end, s, a, gr.golden_offsets[10], gr.golden_sizes[10]) ||
            !reserve_gr_slice(end, s, a, gr.golden_offsets[11], gr.golden_sizes[11]))
            return -ENOSYS;
    }
    constexpr uint32_t kSharedIds[] = {3, 4, 5, 6};
    for (uint32_t id : kSharedIds)
    {
        const auto &rq = r[id + 14];
        if (!rq.available()) continue;
        if (!valid_ctx_align(rq.alignment)) return -ENOSYS;
        const uint32_t min_a = id == 5U ? (2U << 20) : kPageSize;
        const uint32_t a     = rq.alignment > min_a ? rq.alignment : min_a;
        if (!reserve_gr_slice(end, align_up(rq.bytes, rq.alignment), a,
                              gr.golden_offsets[id], gr.golden_sizes[id]))
            return -ENOSYS;
    }
    if (r[kFecs].available())
    {
        if (!valid_ctx_align(r[kFecs].alignment) || r[kFecs].bytes > kMaxCopyTransferBytes)
            return -ENOSYS;
        gr.fecs_bytes     = r[kFecs].bytes;
        gr.fecs_alignment = r[kFecs].alignment;
    }
    gr.live_sizes[0] = align_up(uint64_t(r[kMain].bytes) + 0x40000ULL, r[kMain].alignment);
    if (r[kPm].available())
        gr.live_sizes[1] = align_up(r[kPm].bytes, r[kPm].alignment);
    gr.live_sizes[2] = align_up(r[kPatch].bytes, r[kPatch].alignment);
    gr.arena_bytes   = align_up(end, kPageSize);
    gr.available     = true;
    return 0;
}

int ensure_golden_template()
{
    {
        LockGuard rg(g_hw.rm_lock);
        if (g_hw.gr.golden_ready) return 0;
        const int qr = query_gr_layout_locked();
        if (qr != 0) return qr;
    }

    auto &gr = g_hw.gr;
    // Align the arena base to kChannelVideoOffset mod 2 MiB so GR shared buffers
    // match kGrSharedVa (0x5000100000) modulo 2 MiB (matches gr_channel.cpp).
    int vr = rm_vram_alloc_internal(gr.arena_bytes + kChannelVideoOffset, 2U << 20, gr.arena_vram);
    if (vr != 0) return vr;
    const uint64_t arena_phys = gr.arena_vram.offset + kChannelVideoOffset;
    if (gpu_dma_allocate(kPageSize * 2, &gr.golden_cmd) != G2D_OK)
    {
        rm_vram_free_internal(gr.arena_vram);
        gr.arena_vram = {};
        return -ENOMEM;
    }
    memset(gr.golden_cmd.data, 0, gr.golden_cmd.bytes);

    CopyPages fecs_pages{};
    if (gr.fecs_bytes)
    {
        const uint32_t align = gr.fecs_alignment > kPageSize ? gr.fecs_alignment : kPageSize;
        const uint64_t bytes = align_up(gr.fecs_bytes, kPageSize);
        if (gpu_dma_allocate(bytes + align - kPageSize, &gr.golden_fecs) != G2D_OK)
        {
            gpu_dma_release(&gr.golden_cmd);
            rm_vram_free_internal(gr.arena_vram);
            gr.arena_vram = {};
            return -ENOMEM;
        }
        gr.fecs_phys = align_up(gr.golden_fecs.physical, align);
        fecs_pages   = {gr.fecs_phys, bytes};
    }

    const CopyPageFormat fmt = g_hw.ver3 ? CopyPageFormat::Ver3 : CopyPageFormat::Ver2;
    const uint32_t tbl_bytes = copy_page_table_bytes(gr.arena_bytes, 0, fmt, fecs_pages.bytes);
    if (gpu_dma_allocate(tbl_bytes, &gr.golden_tables) != G2D_OK)
    {
        gpu_dma_release(&gr.golden_fecs);
        gpu_dma_release(&gr.golden_cmd);
        rm_vram_free_internal(gr.arena_vram);
        gr.arena_vram = {};
        return -ENOMEM;
    }
    if (!build_copy_page_tables(static_cast<uint64_t *>(gr.golden_tables.data),
                                gr.golden_tables.physical, tbl_bytes,
                                {gr.golden_cmd.physical, gr.golden_cmd.bytes},
                                {arena_phys, gr.arena_bytes},
                                kGrSystemVa, {}, fmt,
                                fecs_pages.bytes ? &fecs_pages : nullptr,
                                fecs_pages.bytes ? 1U : 0U))
    {
        gpu_dma_release(&gr.golden_tables);
        gpu_dma_release(&gr.golden_fecs);
        gpu_dma_release(&gr.golden_cmd);
        rm_vram_free_internal(gr.arena_vram);
        gr.arena_vram = {};
        return -EINVAL;
    }

    LockGuard rg(g_hw.rm_lock);
    if (gr.golden_ready) return 0;
    GspRm golden(*g_hw.session, g_hw.io, kNvGoldenRoot);
    RootParams root{};
    root.client = kNvGoldenRoot;
    root.pid    = 0xffffffffU;
    memcpy(root.name, "SPK NVK template", 17);
    BootResult r = golden.allocate("nv-gr-g-client", 0, kNvGoldenRoot, kClassRoot, &root, sizeof(root));
    if (r.status != G2D_OK) return int(status_to_errno(r.status));
    DeviceParams dev{};
    dev.share = kNvGoldenRoot;
    r = golden.allocate("nv-gr-g-dev", kNvGoldenRoot, kNvGoldenRoot + kHandleDev, kClassDevice, &dev, sizeof(dev));
    if (r.status != G2D_OK) return int(status_to_errno(r.status));
    uint32_t sub = 0;
    r = golden.allocate("nv-gr-g-sub", kNvGoldenRoot + kHandleDev, kNvGoldenRoot + kHandleSubdev,
                        kClassSubdevice, &sub, sizeof(sub));
    if (r.status != G2D_OK) return int(status_to_errno(r.status));
    VasParams vp{};
    r = golden.allocate("nv-gr-g-vas", kNvGoldenRoot + kHandleDev, kNvGoldenRoot + kHandleVas,
                        kClassVas, &vp, sizeof(vp));
    if (r.status != G2D_OK) return int(status_to_errno(r.status));

    constexpr uint32_t kShifts[] = {56U, 47U, 38U};
    const uint32_t branches = g_hw.ver3 ? 3U : 2U;
    const uint32_t root_ent = g_hw.ver3 ? 2U : 4U;
    ReservePdesRpc pdes{};
    pdes.client   = kNvGoldenRoot;
    pdes.vas      = kNvGoldenRoot + kHandleVas;
    pdes.coverage = kServerCoverage;
    pdes.first    = kServerVa;
    pdes.last     = kServerVa + kServerCoverage - 1ULL;
    pdes.count    = branches;
    const uint32_t first = 3U - branches;
    for (uint32_t i = 0; i < branches; ++i)
        pdes.levels[i] = {gr.golden_tables.physical + uint64_t(i) * kPageSize,
                          i ? kPageSize : root_ent * sizeof(uint64_t),
                          kPdeCoherent, uint8_t(kShifts[first + i]), {}};
    uint32_t recv = 0;
    r = golden.request("nv-gr-g-pdes", kReservePdes, &pdes, sizeof(pdes), recv);
    if (r.status != G2D_OK) return int(status_to_errno(r.status));

    ChannelParams cp{};
    cp.gpfifo         = kGrSystemVa;
    cp.entries        = kFifoEntries;
    cp.flags          = 0x200320U;
    cp.internal_flags = 0x1aU;
    cp.vas            = kNvGoldenRoot + kHandleVas;
    cp.engine         = kGraphicsEngine;
    cp.channel_id     = kGoldenChid;
    cp.instance       = {arena_phys + gr.instance_offset[0], kPageSize, kVideoAperture, 0};
    cp.ramfc          = {arena_phys + gr.instance_offset[0], 0x200U, kVideoAperture, 0};
    cp.userd          = {gr.golden_cmd.physical + kPageSize, 0x200U, kSystemAperture, 0};
    cp.methods        = {arena_phys + gr.method_offset[0], gr.methods_bytes, kVideoAperture, 0};
    r = golden.allocate("nv-gr-g-chan", kNvGoldenRoot + kHandleDev, kNvGoldenRoot + kHandleChan,
                        fifo_object_class(g_hw.session->architecture), &cp, sizeof(cp));
    if (r.status != G2D_OK) return int(status_to_errno(r.status));

    PromoteRpc prom{};
    prom.client         = kNvGoldenRoot;
    prom.subdevice      = kNvGoldenRoot + kHandleSubdev;
    prom.engine         = kGraphicsEngine;
    prom.channel_client = kNvGoldenRoot;
    prom.channel        = kNvGoldenRoot + kHandleChan;
    for (uint32_t id = 0; id < 12U; ++id)
    {
        if (id == kFecsEventId)
        {
            if (gr.fecs_phys)
                prom.entries[prom.count++] = {gr.fecs_phys, kGrFecsVa, gr.fecs_bytes, kPromoteCohSys,
                                              uint16_t(kFecsEventId), 1, 0};
            continue;
        }
        if (!gr.golden_sizes[id]) continue;
        const bool phys   = (id < 3U || id >= 9U);
        const bool mapped = (id != 10U);
        prom.entries[prom.count++] = {
            phys ? arena_phys + gr.golden_offsets[id] : 0ULL,
            mapped ? kGrSharedVa + gr.golden_offsets[id] : 0ULL,
            phys ? gr.golden_sizes[id] : 0ULL,
            phys ? kPromoteVideo : 0U,
            uint16_t(id), uint8_t(phys), uint8_t(phys && !mapped)};
    }
    r = golden.request("nv-gr-g-promote", kPromoteContext, &prom, sizeof(prom), recv);
    if (r.status != G2D_OK) return int(status_to_errno(r.status));

    const uint32_t c3d = class_3d_for(g_hw.session->architecture);
    const uint32_t ccp = compute_object_class(g_hw.session->architecture);
    const uint32_t cce = copy_object_class(g_hw.session->architecture);
    r = golden.allocate("nv-gr-g-3d", kNvGoldenRoot + kHandleChan, kNvGoldenRoot + kHandle3d, c3d);
    if (r.status != G2D_OK) return int(status_to_errno(r.status));
    r = golden.allocate("nv-gr-g-comp", kNvGoldenRoot + kHandleChan, kNvGoldenRoot + kHandleComp, ccp);
    if (r.status != G2D_OK) return int(status_to_errno(r.status));
    r = golden.allocate("nv-gr-g-copy", kNvGoldenRoot + kHandleChan, kNvGoldenRoot + kHandleCopy, cce);
    if (r.status != G2D_OK) return int(status_to_errno(r.status));

    gr.golden_ready = true;
    return 0;
}

// ---- spk_nouveau_ops callbacks ---------------------------------------------

unsigned long long op_vram_used(void *)
{
    return __atomic_load_n(&g_hw.vram_used_bytes, __ATOMIC_RELAXED);
}

unsigned long long op_ptimer_ns(void *)
{
    return gpu_now_ns();
}

int op_vram_alloc(void *, unsigned long long size, unsigned long long align,
                  unsigned long long *offset_out, unsigned long long *bar1_phys_out,
                  int *has_bar1_out)
{
    if (!offset_out || !bar1_phys_out || !has_bar1_out) return -EINVAL;
    VramSlice slice{};
    int rc = rm_vram_alloc_internal(size, align, slice);
    if (rc != 0) return rc;

    {
        LockGuard vg(g_hw.vram_lock);
        int slot = -1;
        for (uint32_t i = 0; i < g_hw.vram_cap; ++i)
        {
            if (!g_hw.vram_records[i].used)
            {
                slot = int(i);
                break;
            }
        }
        if (slot < 0)
        {
            if (g_hw.vram_cap >= kMaxVramRecords)
            {
                rm_vram_free_internal(slice);
                return -ENOMEM;
            }
            const uint32_t new_cap = g_hw.vram_cap ? g_hw.vram_cap * 2U : 64U;
            auto *grown = static_cast<VramSlice *>(
                spk_krealloc(g_hw.vram_records, size_t(new_cap) * sizeof(VramSlice)));
            if (!grown)
            {
                rm_vram_free_internal(slice);
                return -ENOMEM;
            }
            memset(grown + g_hw.vram_cap, 0, size_t(new_cap - g_hw.vram_cap) * sizeof(VramSlice));
            g_hw.vram_records = grown;
            slot = int(g_hw.vram_cap);
            g_hw.vram_cap = new_cap;
        }
        g_hw.vram_records[slot] = slice;
    }

    __atomic_add_fetch(&g_hw.vram_used_bytes, slice.size, __ATOMIC_RELAXED);
    *offset_out = slice.offset;
    const auto &bar1 = g_hw.pci.bars[1];
    if (bar1.memory && bar1.address && slice.offset < bar1.bytes &&
        slice.size <= bar1.bytes - slice.offset)
    {
        *bar1_phys_out = bar1.address + slice.offset;
        *has_bar1_out  = 1;
    }
    else
    {
        *bar1_phys_out = 0;
        *has_bar1_out  = 0;
    }
    return 0;
}

void op_vram_free(void *, unsigned long long offset)
{
    VramSlice slice{};
    {
        LockGuard vg(g_hw.vram_lock);
        for (uint32_t i = 0; i < g_hw.vram_cap; ++i)
        {
            if (g_hw.vram_records[i].used && g_hw.vram_records[i].offset == offset)
            {
                slice = g_hw.vram_records[i];
                g_hw.vram_records[i] = {};
                break;
            }
        }
    }
    if (!slice.used) return;
    __atomic_sub_fetch(&g_hw.vram_used_bytes, slice.size, __ATOMIC_RELAXED);
    rm_vram_free_internal(slice);
}

int op_vm_create(void *, unsigned long long kernel_addr, unsigned long long kernel_size,
                 unsigned long long *hw_vas_out)
{
    if (!hw_vas_out) return -EINVAL;
    auto *vas = static_cast<NvVas *>(spk_kzalloc(sizeof(NvVas)));
    if (!vas) return -ENOMEM;
    vas->root = alloc_pt_node();
    if (!vas->root)
    {
        spk_kfree(vas);
        return -ENOMEM;
    }
    vas->id   = __atomic_add_fetch(&g_hw.next_vas_id, 1U, __ATOMIC_RELAXED);
    vas->ver3 = g_hw.ver3;
    if (kernel_size >= 0x200000ULL)
    {
        vas->internal_base  = align_up(kernel_addr, kPageSize);
        vas->internal_limit = kernel_addr + kernel_size;
    }
    else
    {
        vas->internal_base  = kDefaultInternalVa;
        vas->internal_limit = kDefaultInternalVa + (1ULL << 30);
    }
    *hw_vas_out = reinterpret_cast<uintptr_t>(vas);
    return 0;
}

void op_vm_destroy(void *, unsigned long long hw_vas)
{
    auto *vas = reinterpret_cast<NvVas *>(uintptr_t(hw_vas));
    if (!vas) return;
    free_pt_tree(vas->root);
    spk_kfree(vas);
}

int op_vm_map(void *, unsigned long long hw_vas, unsigned long long va, unsigned long long phys,
              unsigned long long size, int is_vram, unsigned int tile_flags)
{
    auto *vas = reinterpret_cast<NvVas *>(uintptr_t(hw_vas));
    if (!vas) return -EINVAL;
    LockGuard vg(vas->lock);
    return vas_write_range_locked(vas, va, phys, size, 1, is_vram != 0, tile_flags);
}

int op_vm_map_sparse(void *, unsigned long long hw_vas, unsigned long long va,
                     unsigned long long size)
{
    auto *vas = reinterpret_cast<NvVas *>(uintptr_t(hw_vas));
    if (!vas) return -EINVAL;
    LockGuard vg(vas->lock);
    return vas_write_range_locked(vas, va, 0, size, 2, false, 0);
}

int op_vm_unmap(void *, unsigned long long hw_vas, unsigned long long va, unsigned long long size)
{
    auto *vas = reinterpret_cast<NvVas *>(uintptr_t(hw_vas));
    if (!vas) return -EINVAL;
    LockGuard vg(vas->lock);
    return vas_write_range_locked(vas, va, 0, size, 0, false, 0);
}

int op_vm_tlb_flush(void *, unsigned long long hw_vas)
{
    auto *vas = reinterpret_cast<NvVas *>(uintptr_t(hw_vas));
    return vas_tlb_flush_hw(vas);
}

uint64_t encode_gp_entry(uint64_t va, uint32_t dwords, uint32_t flags)
{
    const uint32_t lo = uint32_t(va);
    const uint32_t hi = uint32_t((va >> 32) & 0xffULL) | (dwords << 10) |
                        ((flags & 1U) ? (1U << 31) : 0U);
    return (uint64_t(hi) << 32) | lo;
}

void cleanup_channel_resources(NvChannel *ch)
{
    if (!ch) return;
    if (ch->rm_client && g_hw.session && !g_hw.session->transport_failed)
    {
        LockGuard rg(g_hw.rm_lock);
        GspRm(*g_hw.session, g_hw.io, ch->rm_client).free_client("nv-chan-free");
    }
    if (ch->vas && ch->cmd_va)
    {
        LockGuard vg(ch->vas->lock);
        vas_write_range_locked(ch->vas, ch->cmd_va, 0, kChanCmdStride, 0, false, 0);
    }
    for (int i = 0; i < 3; ++i)
        rm_vram_free_internal(ch->ctx_vram[i]);
    rm_vram_free_internal(ch->instance_vram);
    gpu_dma_release(&ch->methods_dma);
    gpu_dma_release(&ch->userd_dma);
    gpu_dma_release(&ch->cmd_dma);
    *ch = {};
}

int op_channel_alloc(void *, unsigned long long hw_vas, unsigned int engine,
                     unsigned long long *hw_chan_out)
{
    if (!hw_chan_out || !hw_vas) return -EINVAL;
    if (engine != kEngineGr && engine != kEngineCe) return -ENOSYS;
    auto *vas = reinterpret_cast<NvVas *>(uintptr_t(hw_vas));
    const bool is_gr = (engine == kEngineGr);

    uint32_t hw_engine = 0, runlist = 0, methods_bytes = 0;
    if (is_gr)
    {
        const int gr_rc = ensure_golden_template();
        if (gr_rc != 0) return gr_rc;
        hw_engine     = kGraphicsEngine;
        runlist       = g_hw.gr.runlist;
        methods_bytes = g_hw.gr.methods_bytes;
    }
    else
    {
        LockGuard rg(g_hw.rm_lock);
        const int ce_rc = query_ce_topology_locked();
        if (ce_rc != 0) return ce_rc;
        hw_engine = g_hw.ce_engine;
        runlist   = g_hw.ce_runlist;
        BootResult mr = GspRm(*g_hw.session, g_hw.io, g_hw.session->internal_client)
                            .control("nv-ce-methods", g_hw.session->internal_client,
                                     g_hw.session->internal_subdevice, kMethodBufferBytes,
                                     &methods_bytes, sizeof(methods_bytes), true);
        if (mr.status != G2D_OK || !methods_bytes || methods_bytes > (1U << 20))
            return -EIO;
    }

    NvChannel *ch = nullptr;
    uint32_t slot = 0;
    {
        LockGuard rg(g_hw.rm_lock);
        for (uint32_t i = 0; i < kMaxChannels; ++i)
        {
            if (!g_hw.channels[i].in_use)
            {
                ch = &g_hw.channels[i];
                ch->in_use = true;
                slot = i;
                break;
            }
        }
    }
    if (!ch) return -EBUSY;

    ch->slot        = slot;
    ch->engine_type = engine;
    ch->hw_engine   = hw_engine;
    ch->runlist     = runlist;
    ch->chid        = kLiveChidBase + slot;
    ch->vas         = vas;

    if (gpu_dma_allocate(sizeof(ChanCmdMem), &ch->cmd_dma) != G2D_OK ||
        gpu_dma_allocate(kPageSize, &ch->userd_dma) != G2D_OK ||
        gpu_dma_allocate(methods_bytes, &ch->methods_dma) != G2D_OK)
    {
        cleanup_channel_resources(ch);
        return -ENOMEM;
    }
    memset(ch->cmd_dma.data, 0, ch->cmd_dma.bytes);
    memset(ch->userd_dma.data, 0, ch->userd_dma.bytes);

    int vr = rm_vram_alloc_internal(kPageSize, kPageSize, ch->instance_vram);
    if (vr != 0)
    {
        cleanup_channel_resources(ch);
        return vr;
    }

    uint64_t live_va_off = 0;
    if (is_gr)
    {
        for (uint32_t i = 0; i < 3U; ++i)
        {
            if (!g_hw.gr.live_sizes[i]) continue;
            vr = rm_vram_alloc_internal(g_hw.gr.live_sizes[i], kPageSize, ch->ctx_vram[i]);
            if (vr != 0)
            {
                cleanup_channel_resources(ch);
                return vr;
            }
        }
    }

    // Map per-channel command ring + semaphore page (and GR shared/live context
    // buffers on graphics channels) into the client VAS.
    {
        LockGuard vg(vas->lock);
        const uint64_t cmd_va = vas->internal_base + uint64_t(slot) * kChanCmdStride;
        if (cmd_va + sizeof(ChanCmdMem) > vas->internal_limit)
        {
            cleanup_channel_resources(ch);
            return -ENOMEM;
        }
        int mr = vas_write_range_locked(vas, cmd_va, ch->cmd_dma.physical,
                                        align_up(sizeof(ChanCmdMem), kPageSize), 1, false, 0);
        if (mr != 0)
        {
            cleanup_channel_resources(ch);
            return mr;
        }
        ch->cmd_va = cmd_va;

        if (is_gr && !vas->gr_shared_mapped)
        {
            mr = vas_write_range_locked(vas, kGrSharedVa, g_hw.gr.arena_vram.offset + kChannelVideoOffset,
                                        g_hw.gr.arena_bytes, 1, true, 0);
            if (mr == 0 && g_hw.gr.fecs_phys)
                mr = vas_write_range_locked(vas, kGrFecsVa, g_hw.gr.fecs_phys,
                                            align_up(g_hw.gr.fecs_bytes, kPageSize), 1, false, 0);
            if (mr != 0)
            {
                cleanup_channel_resources(ch);
                return mr;
            }
            vas->gr_shared_mapped = true;
        }
        if (is_gr)
        {
            uint64_t cursor = uint64_t(slot) * (16ULL << 20);
            for (uint32_t i = 0; i < 3U; ++i)
            {
                if (!ch->ctx_vram[i].used) continue;
                mr = vas_write_range_locked(vas, kGrLiveCtxVa + cursor, ch->ctx_vram[i].offset,
                                            align_up(ch->ctx_vram[i].size, kPageSize), 1, true, 0);
                if (mr != 0)
                {
                    cleanup_channel_resources(ch);
                    return mr;
                }
                if (i == 0) live_va_off = cursor;
                cursor += align_up(ch->ctx_vram[i].size, kPageSize);
            }
        }
    }
    vas_tlb_flush_hw(vas);

    const uint32_t client = kNvChanBase + slot * 0x100U;
    int rm_rc = 0;
    {
        LockGuard rg(g_hw.rm_lock);
        GspRm rm(*g_hw.session, g_hw.io, client);
        RootParams root{};
        root.client = client;
        root.pid    = 0xffffffffU;
        memcpy(root.name, is_gr ? "SPK NVK GR" : "SPK NVK CE", 11);
        BootResult r = rm.allocate("nv-ch-client", 0, client, kClassRoot, &root, sizeof(root));
        if (r.status != G2D_OK)
        {
            rm_rc = int(status_to_errno(r.status));
        }
        else
        {
            ch->rm_client = client;
            DeviceParams dev{};
            dev.share = client;
            r = rm.allocate("nv-ch-dev", client, client + kHandleDev, kClassDevice, &dev, sizeof(dev));
            if (r.status == G2D_OK && is_gr)
            {
                uint32_t sub = 0;
                r = rm.allocate("nv-ch-sub", client + kHandleDev, client + kHandleSubdev,
                                kClassSubdevice, &sub, sizeof(sub));
            }
            if (r.status == G2D_OK)
            {
                VasParams vp{};
                vp.flags = 1U << 3; // externally owned page directory
                r = rm.allocate("nv-ch-vas", client + kHandleDev, client + kHandleVas, kClassVas, &vp, sizeof(vp));
            }
            if (r.status == G2D_OK)
            {
                r = rm.set_page_directory("nv-ch-pdb", client + kHandleDev, client + kHandleVas,
                                          vas->root->dma.physical, g_hw.ver3 ? 2U : 4U);
            }
            if (r.status == G2D_OK)
            {
                ChannelParams cp{};
                cp.gpfifo  = ch->cmd_va;
                cp.entries = kRingEntries;
                cp.flags   = (1U << 6) | (1U << 7) | (1U << 21) |
                             ((ch->chid / kChannelsPerUserdPage) << 12) |
                             ((ch->chid % kChannelsPerUserdPage) << 8);
                cp.vas            = client + kHandleVas;
                cp.engine         = hw_engine;
                cp.channel_id     = ch->chid;
                cp.instance       = {ch->instance_vram.offset, kPageSize, kVideoAperture, is_gr ? 0U : 1U};
                cp.ramfc          = {ch->instance_vram.offset, 0x200U, kVideoAperture, is_gr ? 0U : 1U};
                cp.userd          = {ch->userd_dma.physical, 0x200U, kSystemAperture, 0U};
                cp.methods        = {ch->methods_dma.physical, methods_bytes, kSystemAperture, 0U};
                cp.internal_flags = (1U << 2) | (1U << 4);
                r = rm.allocate("nv-ch-alloc", client + kHandleDev, client + kHandleChan,
                                fifo_object_class(g_hw.session->architecture), &cp, sizeof(cp));
            }
            if (r.status == G2D_OK && is_gr)
            {
                const uint32_t c3d = class_3d_for(g_hw.session->architecture);
                const uint32_t ccp = compute_object_class(g_hw.session->architecture);
                const uint32_t cce = copy_object_class(g_hw.session->architecture);
                r = rm.allocate("nv-ch-3d", client + kHandleChan, client + kHandle3d, c3d);
                if (r.status == G2D_OK)
                    r = rm.allocate("nv-ch-comp", client + kHandleChan, client + kHandleComp, ccp);
                if (r.status == G2D_OK)
                    r = rm.allocate("nv-ch-copy", client + kHandleChan, client + kHandleCopy, cce);
                for (int phase = 0; r.status == G2D_OK && phase < 2; ++phase)
                {
                    PromoteRpc prom{};
                    prom.client         = client;
                    prom.subdevice      = client + kHandleSubdev;
                    prom.engine         = kGraphicsEngine;
                    prom.channel_client = client;
                    prom.channel        = client + kHandleChan;
                    uint64_t cursor     = live_va_off;
                    for (uint32_t i = 0; i < 3U; ++i)
                    {
                        if (!ch->ctx_vram[i].used) continue;
                        const bool is_init = (phase == 0);
                        prom.entries[prom.count++] = {
                            is_init ? ch->ctx_vram[i].offset : 0ULL,
                            is_init ? 0ULL : (kGrLiveCtxVa + cursor),
                            is_init ? ch->ctx_vram[i].size : 0ULL,
                            is_init ? kPromoteVideo : 0U,
                            uint16_t(i), uint8_t(is_init), uint8_t(is_init)};
                        cursor += align_up(ch->ctx_vram[i].size, kPageSize);
                    }
                    uint32_t recv = 0;
                    r = rm.request(phase == 0 ? "nv-ch-init" : "nv-ch-bindctx",
                                   kPromoteContext, &prom, sizeof(prom), recv);
                }
            }
            if (r.status == G2D_OK)
            {
                uint32_t bind_eng = hw_engine;
                r = rm.control("nv-ch-bind", client, client + kHandleChan, kBind, &bind_eng, sizeof(bind_eng));
            }
            if (r.status == G2D_OK && !is_gr)
            {
                r = rm.allocate("nv-ce-obj", client + kHandleChan, client + kHandleCopy,
                                copy_object_class(g_hw.session->architecture));
            }
            if (r.status == G2D_OK)
            {
                uint32_t vector = 0xffffffffU;
                r = rm.control("nv-ch-token", client, client + kHandleChan, kGetSubmitToken,
                               &vector, sizeof(vector), true);
                if (r.status == G2D_OK)
                {
                    ch->token = channel_submit_token(g_hw.session->architecture, runlist, ch->chid);
                    if (vector != ch->chid && vector != ch->token)
                        rm_rc = -EIO;
                }
            }
            if (r.status == G2D_OK && rm_rc == 0)
            {
                uint8_t sched[2]{1, 0};
                r = rm.control("nv-ch-sched", client, client + kHandleChan, kSchedule, sched, sizeof(sched));
            }
            if (r.status != G2D_OK && rm_rc == 0)
                rm_rc = int(status_to_errno(r.status));
        }
    }
    if (rm_rc != 0)
    {
        cleanup_channel_resources(ch);
        return rm_rc;
    }

    *hw_chan_out = reinterpret_cast<uintptr_t>(ch);
    return 0;
}

void op_channel_free(void *, unsigned long long hw_chan)
{
    auto *ch = reinterpret_cast<NvChannel *>(uintptr_t(hw_chan));
    if (!ch || !ch->in_use) return;
    // Wait briefly for the last fence to retire before freeing DMA pages.
    const uint64_t pending = ch->next_fence;
    if (pending && ch->cmd_dma.data)
    {
        auto *cmd = static_cast<ChanCmdMem *>(ch->cmd_dma.data);
        const uint64_t deadline = gpu_now_ns() + 200000000ULL;
        while (__atomic_load_n(&cmd->sem_value, __ATOMIC_ACQUIRE) < pending &&
               gpu_now_ns() < deadline)
            spk_udelay(50);
    }
    cleanup_channel_resources(ch);
}

int op_channel_exec(void *, unsigned long long hw_chan,
                    const struct spk_nouveau_exec_push *pushes, unsigned int count,
                    unsigned long long *fence_id_out)
{
    auto *ch = reinterpret_cast<NvChannel *>(uintptr_t(hw_chan));
    if (!ch || !ch->in_use || !fence_id_out || !pushes || count == 0 || count > kMaxExecPush)
        return -EINVAL;
    if (!g_hw.session || !g_hw.session->can_submit()) return -EIO;

    LockGuard cl(ch->lock);
    {
        LockGuard rg(g_hw.rm_lock);
        const BootResult ev = gsp_drain_events(*g_hw.session, g_hw.io, "nv-exec-events");
        if (ev.status != G2D_OK && ev.status != G2D_PENDING)
            return int(status_to_errno(ev.status));
    }

    auto *cmd   = static_cast<ChanCmdMem *>(ch->cmd_dma.data);
    auto *userd = static_cast<uint8_t *>(ch->userd_dma.data);
    const uint32_t need = count + 1U;
    const uint64_t deadline = gpu_now_ns() + kDeviceTimeoutNs;
    for (;;)
    {
        const uint32_t get  = __atomic_load_n(reinterpret_cast<uint32_t *>(userd + kUserdGetOffset), __ATOMIC_ACQUIRE);
        const uint32_t used = (ch->put - get) & (kRingEntries - 1U);
        if (kRingEntries - 1U - used >= need) break;
        if (gpu_now_ns() >= deadline) return -ETIMEDOUT;
        spk_udelay(20);
    }

    const uint32_t mask = kRingEntries - 1U;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &p = pushes[i];
        const uint32_t dwords = p.va_len / 4U;
        if (!dwords || dwords > 0x1fffffU || (p.va & 3ULL)) return -EINVAL;
        cmd->gpfifo[(ch->put + i) & mask] = encode_gp_entry(p.va, dwords, p.flags);
    }

    // Append a host semaphore release (RELEASE | WFI_EN | 64BIT) to signal completion.
    const uint64_t fence_id = ++ch->next_fence;
    const uint32_t sem_slot = ch->sem_idx;
    ch->sem_idx = (ch->sem_idx + 1U) & (kSemSlots - 1U);
    uint32_t *pb = cmd->sem_push[sem_slot];
    const uint64_t sem_va = ch->cmd_va + __builtin_offsetof(ChanCmdMem, sem_value);
    pb[0] = (2U << 28) | (5U << 16) | (kSemAddrLo >> 2); // INCR, subchan 0 (host), 5 words
    pb[1] = uint32_t(sem_va);
    pb[2] = uint32_t(sem_va >> 32);
    pb[3] = uint32_t(fence_id);
    pb[4] = uint32_t(fence_id >> 32);
    pb[5] = kSemOpRelease | kSemReleaseWfi | kSemPayload64;
    const uint64_t pb_va = ch->cmd_va + __builtin_offsetof(ChanCmdMem, sem_push) + uint64_t(sem_slot) * sizeof(cmd->sem_push[0]);
    cmd->gpfifo[(ch->put + count) & mask] = encode_gp_entry(pb_va, 6U, 0U);

    ch->put = (ch->put + need) & mask;
    __atomic_store_n(reinterpret_cast<uint32_t *>(userd + kUserdPutOffset), ch->put, __ATOMIC_RELEASE);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    g_hw.io.write32(g_hw.io.context, kSubmitDoorbell, ch->token);
    *fence_id_out = fence_id;
    return 0;
}

int op_fence_status(void *, unsigned long long hw_chan, unsigned long long fence_id)
{
    auto *ch = reinterpret_cast<NvChannel *>(uintptr_t(hw_chan));
    if (!ch || !ch->in_use || !ch->cmd_dma.data) return -ENODEV;
    if (!g_hw.session || !g_hw.session->can_submit()) return -EIO;
    const auto *cmd = static_cast<const ChanCmdMem *>(ch->cmd_dma.data);
    return __atomic_load_n(&cmd->sem_value, __ATOMIC_ACQUIRE) >= fence_id ? 1 : 0;
}

int op_fence_wait(void *, unsigned long long hw_chan, unsigned long long fence_id)
{
    const uint64_t start = gpu_now_ns();
    for (;;)
    {
        const int st = op_fence_status(nullptr, hw_chan, fence_id);
        if (st > 0) return 0;
        if (st < 0) return st;
        if (g_hw.session)
        {
            LockGuard rg(g_hw.rm_lock);
            const BootResult ev = gsp_drain_events(*g_hw.session, g_hw.io, "nv-fence-events");
            if (ev.status != G2D_OK && ev.status != G2D_PENDING)
                return int(status_to_errno(ev.status));
        }
        if (gpu_now_ns() - start >= kDeviceTimeoutNs) return -ETIMEDOUT;
        spk_udelay(50);
    }
}

void op_kick(void *)
{
    if (!g_hw.session || !g_hw.session->can_submit()) return;
    LockGuard rg(g_hw.rm_lock);
    gsp_drain_events(*g_hw.session, g_hw.io, "nv-kick");
}

static const struct spk_nouveau_ops g_nouveau_ops = {
    op_vram_used,
    op_ptimer_ns,
    op_vram_alloc,
    op_vram_free,
    op_vm_create,
    op_vm_destroy,
    op_vm_map,
    op_vm_map_sparse,
    op_vm_unmap,
    op_vm_tlb_flush,
    op_channel_alloc,
    op_channel_free,
    op_channel_exec,
    op_fence_status,
    op_fence_wait,
    op_kick,
};

} // namespace

bool nouveau_hw_register(const GpuPciDevice &pci, GspSession &session, const BootRegisters &io,
                         uint32_t width, uint32_t height)
{
    const spk_nouveau_register_fn reg_fn = g_opt_nouveau_register;
    if (!reg_fn || g_hw.drm_handle || !session.can_submit()) return false;

    const GspArchitecture arch = session.architecture;
    g_hw.pci     = pci;
    g_hw.session = &session;
    g_hw.io      = io;
    g_hw.ver3    = (arch == GspArchitecture::Blackwell);

    format_bdf(pci, g_hw.bdf_buf);
    const char *prefix = arch == GspArchitecture::Turing   ? "NVIDIA TU" :
                         arch == GspArchitecture::Ampere   ? "NVIDIA GA" :
                         arch == GspArchitecture::Ada      ? "NVIDIA AD" : "NVIDIA GB";
    size_t len = 0;
    append_str(g_hw.name_buf, sizeof(g_hw.name_buf), len, prefix);
    append_u32(g_hw.name_buf, sizeof(g_hw.name_buf), len, session.chip_model);
    append_str(g_hw.name_buf, sizeof(g_hw.name_buf), len, " (GSP-RM 570.190)");

    // Exact Linux/nouveau chipset IDs (e.g. TU117=0x167, TU116=0x168, TU102=0x162).
    uint32_t chipset = 0;
    if (arch == GspArchitecture::Turing)
    {
        chipset = (session.chip_model == 116U) ? 0x168U :
                  (session.chip_model == 117U) ? 0x167U :
                                                 0x160U + (session.chip_model % 10U);
    }
    else if (arch == GspArchitecture::Ampere)
        chipset = 0x170U + (session.chip_model % 10U);
    else if (arch == GspArchitecture::Ada)
        chipset = 0x190U + (session.chip_model % 10U);
    else
        chipset = 0x1b0U + (session.chip_model % 10U);

    struct spk_nouveau_info info{};
    info.name             = g_hw.name_buf;
    info.pci_address      = g_hw.bdf_buf;
    info.pci_vendor       = pci.vendor;
    info.pci_device       = pci.device;
    info.chipset_id       = chipset;
    info.fb_size          = session.vram_bytes;
    info.vram_bar_size    = pci.bars[1].memory ? pci.bars[1].bytes : 0ULL;
    info.agp_size         = 4ULL << 30;
    info.graph_units      = 1U;
    info.exec_push_max    = kMaxExecPush;
    info.va_bits          = g_hw.ver3 ? 57U : 49U;
    info.class_3d         = class_3d_for(arch);
    info.class_compute    = compute_object_class(arch);
    info.class_copy       = copy_object_class(arch);
    info.has_vma_tilemode = 1;
    // Standard Turing+/Ampere+ ZCULL alignment geometry (matches nouveau defaults).
    info.zcull.width_align_pixels           = 64U;
    info.zcull.height_align_pixels          = 64U;
    info.zcull.pixel_squares_by_aliquots    = 64U * 64U;
    info.zcull.aliquot_total                = 1024U;
    info.zcull.zcull_region_byte_multiplier = 64U;
    info.zcull.zcull_region_header_size     = 32U;
    info.zcull.zcull_subregion_header_size  = 16U;
    info.zcull.subregion_count              = 16U;
    info.zcull.subregion_width_align_pixels = 32U;
    info.zcull.subregion_height_align_pixels = 32U;
    info.zcull.ctxsw_size                   = 4096U;
    info.zcull.ctxsw_align                  = 256U;

    g_hw.drm_handle = reg_fn(&info, &g_nouveau_ops, &g_hw, width, height);
    if (!g_hw.drm_handle) return false;
    spk_printk("xjgpu: registered nouveau DRM node (%s, class3d=0x%x, comp=0x%x, copy=0x%x, vram=%llu MiB)\n",
               g_hw.name_buf, info.class_3d, info.class_compute, info.class_copy,
               (unsigned long long)(session.vram_bytes >> 20));
    return true;
}

void nouveau_hw_unregister()
{
    const spk_nouveau_unregister_fn unreg_fn = g_opt_nouveau_unregister;
    if (g_hw.drm_handle && unreg_fn)
    {
        unreg_fn(g_hw.drm_handle);
        g_hw.drm_handle = nullptr;
    }
    for (uint32_t i = 0; i < kMaxChannels; ++i)
    {
        if (g_hw.channels[i].in_use)
            cleanup_channel_resources(&g_hw.channels[i]);
    }
    if (g_hw.gr.golden_ready && g_hw.session && !g_hw.session->transport_failed)
    {
        LockGuard rg(g_hw.rm_lock);
        GspRm(*g_hw.session, g_hw.io, kNvGoldenRoot).free_client("nv-gr-g-free");
        g_hw.gr.golden_ready = false;
    }
    gpu_dma_release(&g_hw.gr.golden_tables);
    gpu_dma_release(&g_hw.gr.golden_fecs);
    gpu_dma_release(&g_hw.gr.golden_cmd);
    rm_vram_free_internal(g_hw.gr.arena_vram);
    g_hw.gr.arena_vram = {};

    if (g_hw.vram_records)
    {
        for (uint32_t i = 0; i < g_hw.vram_cap; ++i)
        {
            if (g_hw.vram_records[i].used)
                rm_vram_free_internal(g_hw.vram_records[i]);
        }
        spk_kfree(g_hw.vram_records);
        g_hw.vram_records = nullptr;
        g_hw.vram_cap     = 0;
    }
    if (g_hw.mem_client_ready && g_hw.session && !g_hw.session->transport_failed)
    {
        LockGuard rg(g_hw.rm_lock);
        GspRm(*g_hw.session, g_hw.io, kNvMemClient).free_client("nv-mem-exit");
        g_hw.mem_client_ready = false;
    }
    g_hw.vram_used_bytes = 0;
    g_hw.session         = nullptr;
}

} // namespace gpu::nvidia

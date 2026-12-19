#include "intel_compute.h"
#include "intel_pixel_programs.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu {
namespace {
// Intel Haswell PRM Vol. 2b: STATE_BASE_ADDRESS pp. 381-387,
// PIPELINE_SELECT pp. 396-397, VFE pp. 406-414, descriptor load pp. 423-424,
// MEDIA_STATE_FLUSH pp. 447-449, GPGPU_WALKER pp. 545-547, PC pp. 960-967.
// Vol. 2d: interface descriptor pp. 195-199, RAW surface pp. 231-252.
constexpr uint32_t kDescriptor = 0, kCurbe = 0x40, kBinding = 0x80;
constexpr uint32_t kSource = 0x100, kTarget = 0x140, kKernel = 0x400;
constexpr uint32_t kPc = 0x7a000003, kStall = 1U << 20, kRenderFlush = 1U << 12;
constexpr uint32_t kWriteFlush     = kStall | kRenderFlush | (1U << 5) | 1U;
constexpr uint32_t kReadInvalidate = (1U << 11) | (1U << 10) | (1U << 4) | (1U << 3) | (1U << 2);

struct Kernel
{
    const uint32_t *data;
    uint32_t        bytes;
};

template <uint32_t N>
Kernel kernel(const uint32_t (&words)[N])
{
    return {words, N * 4};
}

Kernel select(const IntelPixelDispatch &dispatch)
{
    if (dispatch.type == G2D_OP_FILL && !dispatch.mode) return kernel(kIntelPixel_haswell_fill);
    if (dispatch.type == G2D_OP_COMPOSITE) switch (dispatch.mode)
        {
        case G2D_BLEND_SOURCE_OVER: return kernel(kIntelPixel_haswell_source_over);
        case G2D_BLEND_LEGACY_SHEET: return kernel(kIntelPixel_haswell_sheet);
        case G2D_BLEND_LEGACY_COVERAGE: return kernel(kIntelPixel_haswell_coverage);
        case G2D_BLEND_LEGACY_PEEK: return kernel(kIntelPixel_haswell_peek);
        case G2D_BLEND_LEGACY_SHEET_MASK: return kernel(kIntelPixel_haswell_sheet_mask);
        case G2D_BLEND_LEGACY_PEEK_RESOLVE: return kernel(kIntelPixel_haswell_peek_resolve);
        default: return {};
        }
    if (dispatch.type == G2D_OP_BLIT) switch (dispatch.mode)
        {
        case G2D_COPY_RGBA: return kernel(kIntelPixel_haswell_copy);
        case G2D_COPY_ALPHA_TEST: return kernel(kIntelPixel_haswell_alpha_test);
        case G2D_COPY_RGB_ZERO_ALPHA: return kernel(kIntelPixel_haswell_rgb_zero_alpha);
        case G2D_COPY_RGB_OPAQUE: return kernel(kIntelPixel_haswell_copy_opaque);
        default: return {};
        }
    return {};
}

bool buffer(const IntelLinearSurface &surface)
{
    if (!surface.width || !surface.height || surface.width > 8192 || surface.height > 32767 ||
        (surface.format != G2D_RGBA8888 && surface.format != G2D_BGRA8888) || (surface.address & 63) ||
        surface.address >= (1ULL << 32) || !surface.bytes || (surface.bytes & 3) || surface.bytes > 32U * 1024 * 1024 ||
        surface.bytes > (1ULL << 32) - surface.address || surface.pitch < uint64_t(surface.width) * 4 ||
        (surface.pitch & 3))
        return false;
    return uint64_t(surface.height - 1) * surface.pitch + uint64_t(surface.width) * 4 <= surface.bytes;
}

bool intersects(uint64_t a, uint64_t a_bytes, uint64_t b, uint64_t b_bytes)
{
    return a < b + b_bytes && b < a + a_bytes;
}

void surface(uint32_t *state, const IntelLinearSurface &source)
{
    const uint32_t size = uint32_t(source.bytes) - 1;
    state[0]            = (4U << 29) | (0x1ffU << 18); // SURFTYPE_BUFFER, RAW, linear, PTE/UC/L3 uncached.
    state[1]            = uint32_t(source.address);
    state[2]            = (size & 127) | (((size >> 7) & 0x3fff) << 16);
    state[3]            = ((size >> 21) & 0x3ff) << 21; // Byte-sized elements, pitch = 1 byte.
}
} // namespace

G2DStatus intel_haswell_compute(const IntelComputeStorage &storage, const IntelPixelDispatch &dispatch,
                                uint32_t *commands, uint32_t capacity, uint32_t *count, uint32_t max_root_threads)
{
    if (!count || !max_root_threads || max_root_threads > 280) return G2D_INVALID;
    const Kernel program = select(dispatch);
    if (!program.data) return G2D_UNSUPPORTED;
    const bool fill = dispatch.type == G2D_OP_FILL;
    if (!commands || !storage.data || (uintptr_t(storage.data) & 3) || storage.bytes < 4096 ||
        (storage.address & 4095) || storage.address >= (1ULL << 32) - 4096 || (!fill && !buffer(dispatch.src)) ||
        !buffer(dispatch.dst) || dispatch.alpha_threshold > 255 || dispatch.rect.x < 0 || dispatch.rect.y < 0 ||
        !dispatch.rect.width || !dispatch.rect.height || (fill && (dispatch.rect.x || dispatch.rect.y)) ||
        (!fill && (uint64_t(dispatch.rect.x) + dispatch.rect.width > dispatch.src.width ||
                   uint64_t(dispatch.rect.y) + dispatch.rect.height > dispatch.src.height)) ||
        uint64_t(dispatch.dst_x) + dispatch.rect.width > dispatch.dst.width ||
        uint64_t(dispatch.dst_y) + dispatch.rect.height > dispatch.dst.height || program.bytes > 4096 - kKernel)
        return G2D_INVALID;
    if ((!fill && intersects(dispatch.src.address, dispatch.src.bytes, dispatch.dst.address, dispatch.dst.bytes)) ||
        (!fill && intersects(storage.address, 4096, dispatch.src.address, dispatch.src.bytes)) ||
        intersects(storage.address, 4096, dispatch.dst.address, dispatch.dst.bytes))
        return G2D_UNSUPPORTED;
    const uintptr_t words_begin = uintptr_t(commands), state_begin = uintptr_t(storage.data);
    const uint64_t  words_bytes = uint64_t(capacity) * 4;
    if (words_begin > ~uintptr_t(0) - words_bytes || state_begin > ~uintptr_t(0) - 4096 ||
        intersects(words_begin, words_bytes, state_begin, 4096))
        return G2D_INVALID;

    uint32_t   stream[96]{}, n = 0;
    const auto pipe_control = [&](uint32_t flags) {
        stream[n++]  = kPc;
        stream[n++]  = flags;
        n           += 3;
    };
    // Required write-drain then read-invalidate pair before changing pipelines
    // or reusing instruction/descriptor/CURBE state at a previously used address.
    pipe_control(kWriteFlush);
    pipe_control(kReadInvalidate);
    // A direct ring never enables the batch-only Resource Streamer. Disable
    // firmware's hardware binding pool explicitly; DW1[6:5] are must-be-one.
    stream[n++] = 0x79190001;
    stream[n++] = 0x60;
    stream[n++] = 0;
    stream[n++] = 0x69040002; // PIPELINE_SELECT GPGPU; caller proves Resource Streamer is disabled.
    stream[n++] = 0x61010008; // STATE_BASE_ADDRESS, ten DWords, all heaps private.
    for (uint32_t i = 0; i < 5; ++i)
        stream[n++] = uint32_t(storage.address) | 1;
    stream[n++] = uint32_t(storage.address + 4096) | 1; // Exclusive general-state bound.
    stream[n++] = uint32_t(storage.address + 4096) | 1; // Exclusive dynamic-state bound.
    stream[n++] = uint32_t(storage.address + 4096) | 1; // Exclusive indirect bound.
    stream[n++] = uint32_t(storage.address) | 1;        // Inclusive instruction page bound.
    stream[n++] = 0x70000006;                           // MEDIA_VFE_STATE, no scratch or URB output.
    stream[n++] = 0;
    // PRM Vol. 2b p. 407: without child threads, admit the SKU's complete root
    // thread capacity. A single-thread workgroup must not serialize the VFE.
    stream[n++] = ((max_root_threads - 1) << 16) | (1U << 6) | (1U << 2);
    stream[n++] = 0;
    stream[n++] = 1;        // One GRF CURBE allocation, no URB output entries.
    stream[n++] = 1U << 31; // HSW scoreboard enable with zero mask is mandatory even when unused.
    stream[n++] = 0;
    stream[n++] = 0;
    stream[n++] = 0x70040000; // MEDIA_STATE_FLUSH before updating interface descriptors.
    stream[n++] = 0;
    stream[n++] = 0x70010002; // MEDIA_CURBE_LOAD, one GRF of immutable parameters.
    stream[n++] = 0;
    stream[n++] = 32;
    stream[n++] = kCurbe;
    stream[n++] = 0x70020002; // MEDIA_INTERFACE_DESCRIPTOR_LOAD, descriptor zero.
    stream[n++] = 0;
    stream[n++] = 32;
    stream[n++] = kDescriptor;
    stream[n++] = 0x71050009; // Gen7.5 GPGPU_WALKER, one SIMD8 thread per group.
    stream[n++] = 0;
    stream[n++] = 0; // SIMD8, all per-group thread counters are one.
    stream[n++] = 0;
    stream[n++] = (dispatch.rect.width + 7) / 8;
    stream[n++] = 0;
    stream[n++] = dispatch.rect.height;
    stream[n++] = 0;
    stream[n++] = 1;
    stream[n++] = 0xffffffffU; // HSW requires all-ones masks; the kernel masks the last X group.
    stream[n++] = 0xffffffffU;
    stream[n++] = 0x70040000;
    stream[n++] = 1U << 7; // MEDIA_STATE_FLUSH to global observation before following work.
    pipe_control(kWriteFlush);
    if (n & 1) stream[n++] = 0;
    if (capacity < n) return G2D_NO_MEMORY;

    // State is assembled only after every address, mode and command bound has
    // passed. No allocation, dispatch or partial caller write can occur earlier.
    uint32_t page[1024]{};
    page[kDescriptor / 4]     = kKernel;
    page[kDescriptor / 4 + 1] = 1U << 18;     // SIMD single program flow.
    page[kDescriptor / 4 + 3] = kBinding | 3; // Three binding entries.
    page[kDescriptor / 4 + 4] = 1U << 16;     // One per-thread CURBE GRF, delivered at R1.
    page[kDescriptor / 4 + 5] = 1;            // One hardware thread, no barriers/SLM/child spawning.
    page[kCurbe / 4]          = fill ? 0 : dispatch.src.pitch;
    page[kCurbe / 4 + 1] = uint32_t(uint64_t(dispatch.rect.y) * dispatch.src.pitch + uint64_t(dispatch.rect.x) * 4);
    page[kCurbe / 4 + 2] = dispatch.dst.pitch;
    page[kCurbe / 4 + 3] = uint32_t(uint64_t(dispatch.dst_y) * dispatch.dst.pitch + uint64_t(dispatch.dst_x) * 4);
    page[kCurbe / 4 + 4] = dispatch.rect.width;
    page[kCurbe / 4 + 5] = dispatch.rect.height;
    page[kCurbe / 4 + 6] = !fill && dispatch.src.format != dispatch.dst.format;
    const G2DColor color = dispatch.color;
    page[kCurbe / 4 + 7] =
        fill ? uint32_t(dispatch.dst.format == G2D_BGRA8888 ? color.b : color.r) | (uint32_t(color.g) << 8) |
                   (uint32_t(dispatch.dst.format == G2D_BGRA8888 ? color.r : color.b) << 16) | (uint32_t(color.a) << 24)
             : dispatch.alpha_threshold;
    page[kBinding / 4]     = kSource;
    page[kBinding / 4 + 1] = page[kBinding / 4 + 2] = kTarget;
    surface(page + kSource / 4, fill ? dispatch.dst : dispatch.src);
    surface(page + kTarget / 4, dispatch.dst);
    memcpy(page + kKernel / 4, program.data, program.bytes);
    memcpy(storage.data, page, 4096);
    memcpy(commands, stream, n * 4);
    *count = n;
    return G2D_OK;
}

G2DStatus intel_haswell_render_fence(uint64_t address, uint64_t value, uint32_t *commands, uint32_t capacity)
{
    if (!commands || (address & 63) || address > (1ULL << 32) - 8) return G2D_INVALID;
    if (capacity < 6) return G2D_NO_MEMORY;
    // DC writes must reach global observation before the QWord status write.
    const uint32_t words[6]{kPc,
                            kWriteFlush | (1U << 24) | (1U << 18) | (1U << 14),
                            uint32_t(address),
                            uint32_t(value),
                            uint32_t(value >> 32),
                            0};
    memcpy(commands, words, sizeof(words));
    return G2D_OK;
}
} // namespace gpu

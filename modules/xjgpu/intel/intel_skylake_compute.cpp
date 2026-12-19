#include "intel_skylake_compute.h"
#include "intel_gen95.h"
#include "intel_pixel_programs.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu {
namespace {
// Original encoding from SKL PRM Vol. 2a: PIPELINE_SELECT pp. 1047-1049,
// STATE_BASE_ADDRESS pp. 1148-1155, MEDIA_VFE_STATE pp. 606-611,
// CURBE/descriptor loads pp. 583-586, GPGPU_WALKER pp. 469-472 and
// PIPE_CONTROL pp. 1039-1046. Vol. 2d: descriptor pp. 298-303,
// MOCS p. 321 and RAW RENDER_SURFACE_STATE pp. 415-451.
constexpr uint32_t kDescriptor = 0, kCurbe = 0x40, kBinding = 0x80;
constexpr uint32_t kSource = 0x100, kTarget = 0x140, kKernel = 0x400;
constexpr uint32_t kPc = 0x7a000004, kStall = 1U << 20;
constexpr uint32_t kWriteFlush = kStall | (1U << 12) | (1U << 5) | 1U;
// No VF invalidation: Gen9 requires a null PC and a real post-sync destination
// for that bit. This GPGPU-only stream never fetches vertex buffers.
constexpr uint32_t kReadInvalidate = kStall | (1U << 5) | (1U << 11) | (1U << 10) | (1U << 3) | (1U << 2);
constexpr uint32_t kMocs           = 1U << 1; // Table index is MOCS[6:1], not the seven-bit field value.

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
    if (dispatch.type == G2D_OP_FILL && !dispatch.mode) return kernel(kIntelPixel_skylake_fill);
    if (dispatch.type == G2D_OP_COMPOSITE) switch (dispatch.mode)
        {
        case G2D_BLEND_SOURCE_OVER: return kernel(kIntelPixel_skylake_source_over);
        case G2D_BLEND_LEGACY_SHEET: return kernel(kIntelPixel_skylake_sheet);
        case G2D_BLEND_LEGACY_COVERAGE: return kernel(kIntelPixel_skylake_coverage);
        case G2D_BLEND_LEGACY_PEEK: return kernel(kIntelPixel_skylake_peek);
        case G2D_BLEND_LEGACY_SHEET_MASK: return kernel(kIntelPixel_skylake_sheet_mask);
        case G2D_BLEND_LEGACY_PEEK_RESOLVE: return kernel(kIntelPixel_skylake_peek_resolve);
        default: return {};
        }
    if (dispatch.type == G2D_OP_BLIT) switch (dispatch.mode)
        {
        case G2D_COPY_RGBA: return kernel(kIntelPixel_skylake_copy);
        case G2D_COPY_ALPHA_TEST: return kernel(kIntelPixel_skylake_alpha_test);
        case G2D_COPY_RGB_ZERO_ALPHA: return kernel(kIntelPixel_skylake_rgb_zero_alpha);
        case G2D_COPY_RGB_OPAQUE: return kernel(kIntelPixel_skylake_copy_opaque);
        default: return {};
        }
    return {};
}

bool buffer(const IntelLinearSurface &surface)
{
    if (!surface.width || !surface.height || surface.width > 8176 || surface.height > 32767 ||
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
    state[0]            = (4U << 29) | (0x1ffU << 18); // Linear RAW byte buffer, no auxiliary surface.
    state[1]            = kMocs << 24;
    state[2]            = (size & 127) | (((size >> 7) & 0x3fff) << 16);
    state[3]            = ((size >> 21) & 0x3ff) << 21; // Byte-sized elements, pitch = 1.
    state[8]            = uint32_t(source.address);     // Gen9 base address moved to DW8/DW9.
    state[9]            = 0;
}
} // namespace

G2DStatus intel_skylake_compute(const IntelComputeStorage &storage, const IntelPixelDispatch &dispatch,
                                uint32_t *commands, uint32_t capacity, uint32_t *count, uint32_t page_index,
                                uint32_t max_threads)
{
    if (!count || !max_threads || max_threads > kGen95MaxThreads) return G2D_INVALID;
    const Kernel program = select(dispatch);
    if (!program.data) return G2D_UNSUPPORTED;
    const bool fill = dispatch.type == G2D_OP_FILL;
    const uint32_t heap_bytes = uint32_t(storage.bytes < 65536 ? storage.bytes : 65536) & ~4095U;
    const uint32_t offset = page_index * 4096U;
    if (!commands || !storage.data || (uintptr_t(storage.data) & 3) || storage.bytes < 4096 ||
        page_index >= 16 || uint64_t(offset) + 4096 > heap_bytes ||
        (storage.address & 4095) || storage.address >= (1ULL << 32) - 4096 ||
        heap_bytes > (1ULL << 32) - storage.address || (!fill && !buffer(dispatch.src)) ||
        !buffer(dispatch.dst) || dispatch.alpha_threshold > 255 || dispatch.rect.x < 0 || dispatch.rect.y < 0 ||
        !dispatch.rect.width || !dispatch.rect.height || (fill && (dispatch.rect.x || dispatch.rect.y)) ||
        (!fill && (uint64_t(dispatch.rect.x) + dispatch.rect.width > dispatch.src.width ||
                   uint64_t(dispatch.rect.y) + dispatch.rect.height > dispatch.src.height)) ||
        uint64_t(dispatch.dst_x) + dispatch.rect.width > dispatch.dst.width ||
        uint64_t(dispatch.dst_y) + dispatch.rect.height > dispatch.dst.height || program.bytes > 4096 - kKernel)
        return G2D_INVALID;
    if ((!fill && intersects(dispatch.src.address, dispatch.src.bytes, dispatch.dst.address, dispatch.dst.bytes)) ||
        (!fill && intersects(storage.address, heap_bytes, dispatch.src.address, dispatch.src.bytes)) ||
        intersects(storage.address, heap_bytes, dispatch.dst.address, dispatch.dst.bytes))
        return G2D_UNSUPPORTED;
    const uintptr_t words_begin = uintptr_t(commands), state_begin = uintptr_t(storage.data);
    const uint64_t  words_bytes = uint64_t(capacity) * 4;
    if (words_begin > ~uintptr_t(0) - words_bytes || state_begin > ~uintptr_t(0) - heap_bytes ||
        intersects(words_begin, words_bytes, state_begin, heap_bytes))
        return G2D_INVALID;

    uint32_t   stream[128]{}, n = 0;
    const auto pipe_control = [&](uint32_t flags) {
        stream[n++]  = kPc;
        stream[n++]  = flags;
        n           += 4;
    };
    pipe_control(kWriteFlush);
    pipe_control(kReadInvalidate);
    if (!page_index)
    {
        // Select 3D before its state commands, including on subsequent dispatches
        // where the preceding kernel left the pipeline in GPGPU mode.
        stream[n++] = 0x69040300; // Gen9 needs BOTH pipeline selection mask bits.
        stream[n++] = 0x780e0000;
        stream[n++] = 0;          // Clear Color Calc State Pointer Valid before selecting GPGPU.
        stream[n++] = 0x79190002; // Gen9 binding pool disable is four DWords.
        stream[n++] = kMocs;
        stream[n++] = 0;
        stream[n++] = 0;
        pipe_control(kWriteFlush);
        pipe_control(kReadInvalidate);
        stream[n++] = 0x69040302;
        pipe_control(kWriteFlush); // Required before SBA and before replacing VFE state.
        stream[n++] = 0x61010011;  // Gen9 STATE_BASE_ADDRESS is nineteen DWords.
        stream[n++] = uint32_t(storage.address) | (kMocs << 4) | 1;
        stream[n++] = 0;
        stream[n++] = kMocs << 16;
        for (uint32_t i = 0; i < 4; ++i)
        {
            stream[n++] = uint32_t(storage.address) | (kMocs << 4) | 1;
            stream[n++] = 0;
        }
        for (uint32_t i = 0; i < 4; ++i)
            stream[n++] = heap_bytes | 1; // Page-aligned size, not Haswell's inclusive/exclusive end address.
        stream[n++] = uint32_t(storage.address) | (kMocs << 4) | 1;
        stream[n++] = 0;
        stream[n++] = 0;          // Bindless maximum SSO = zero; no bindless accesses.
        stream[n++] = 0x70000007; // Gen9 VFE is nine DWords; HSW GPGPU/gateway bits are reserved.
        stream[n++] = 0;
        stream[n++] = 0;
        stream[n++] = ((max_threads - 1) << 16) | (1U << 8); // One required URB entry.
        stream[n++] = 0;
        stream[n++] = 2; // Two CURBE GRFs for the 64-byte-aligned load; only R1 is delivered.
        stream[n++] = 0;
        stream[n++] = 0;
        stream[n++] = 0;
    }
    // SKL PRM Vol. 2a pp. 583-585, 604-605: after a non-watermarked
    // MEDIA_STATE_FLUSH, CURBE and descriptor loads may replace the prior
    // dispatch's data. Keep the write drain/read invalidation above and the
    // mandatory no-options post-WALKER flush below for ordered dependent draws.
    // Pipeline selection, heap bases and VFE state stay unchanged in this group.
    stream[n++] = 0x70040000;
    stream[n++] = 0;
    stream[n++] = 0x70010002;
    stream[n++] = 0;
    stream[n++] = 64;
    stream[n++] = offset + kCurbe;
    stream[n++] = 0x70020002;
    stream[n++] = 0;
    stream[n++] = 32;
    stream[n++] = offset + kDescriptor;
    stream[n++] = 0x7105000d; // Gen9 GPGPU_WALKER is fifteen DWords.
    stream[n++] = 0;
    stream[n++] = 0;
    stream[n++] = 0;
    stream[n++] = 0; // SIMD8 and one thread per group, no indirect parameters.
    stream[n++] = 0;
    stream[n++] = 0;
    stream[n++] = (dispatch.rect.width + 7) / 8;
    stream[n++] = 0;
    stream[n++] = 0;
    stream[n++] = dispatch.rect.height;
    stream[n++] = 0;
    stream[n++] = 1;
    stream[n++] = 0xff; // Kernel also masks partial X groups before every surface access.
    stream[n++] = 0xff;
    stream[n++] = 0x70040000;
    stream[n++] = 0; // Gen9 no-SLM/no-barrier workaround requires a flush with no options.
    pipe_control(kWriteFlush);
    if (n & 1) stream[n++] = 0;
    if (capacity < n) return G2D_NO_MEMORY;

    uint32_t page[1024]{};
    page[kDescriptor / 4]     = offset + kKernel;
    page[kDescriptor / 4 + 2] = 1U << 18; // Gen9 Single Program Flow moved to DW2.
    page[kDescriptor / 4 + 4] = (offset + kBinding) | 3;
    page[kDescriptor / 4 + 5] = 1U << 16;
    page[kDescriptor / 4 + 6] = 1; // One thread per group, no barrier, SLM or global barrier.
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
    page[kBinding / 4]     = offset + kSource;
    page[kBinding / 4 + 1] = page[kBinding / 4 + 2] = offset + kTarget;
    surface(page + kSource / 4, fill ? dispatch.dst : dispatch.src);
    surface(page + kTarget / 4, dispatch.dst);
    memcpy(page + kKernel / 4, program.data, program.bytes);
    memcpy(static_cast<uint8_t *>(storage.data) + offset, page, sizeof(page));
    memcpy(commands, stream, n * 4);
    *count = n;
    return G2D_OK;
}

G2DStatus intel_skylake_render_fence(uint64_t address, uint64_t value, uint32_t *commands, uint32_t capacity)
{
    if (!commands || (address & 63) || address > (1ULL << 32) - 8) return G2D_INVALID;
    if (capacity < 12) return G2D_NO_MEMORY;
    const uint32_t words[12]{kPc,
                             kWriteFlush,
                             0,
                             0,
                             0,
                             0,
                             kPc,
                             kWriteFlush | (1U << 24) | (1U << 18) | (1U << 14),
                             uint32_t(address),
                             0,
                             uint32_t(value),
                             uint32_t(value >> 32)};
    memcpy(commands, words, sizeof(words));
    return G2D_OK;
}
} // namespace gpu

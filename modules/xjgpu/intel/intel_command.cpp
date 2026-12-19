#include "intel_command.h"

namespace gpu {
namespace {
bool inside(const IntelLinearSurface &surface, const G2DRect &rect)
{
    return rect.x >= 0 && rect.y >= 0 && rect.width && rect.height && uint64_t(rect.x) + rect.width <= surface.width &&
           uint64_t(rect.y) + rect.height <= surface.height;
}

uint32_t coordinate(uint32_t x, uint32_t y)
{
    return x | (y << 16);
}
} // namespace

bool IntelBltEncoder::generation_supported() const
{
    return generation_ == IntelGeneration::Haswell || generation_ == IntelGeneration::Skylake;
}

uint64_t IntelBltEncoder::address_limit() const
{
    return generation_ == IntelGeneration::Haswell ? 1ULL << 32 : 1ULL << 48;
}

bool IntelBltEncoder::valid_surface(const IntelLinearSurface &surface) const
{
    // BLT coordinates and linear pitch are signed 16-bit quantities. Do not
    // truncate a large pitch into a negative stride or encode a tiled descriptor.
    if (!surface.width || !surface.height || surface.width > 32767 || surface.height > 32767 ||
        surface.pitch < uint64_t(surface.width) * 4 || surface.pitch > 32767 || (surface.pitch & 3) ||
        (surface.address & 63) || surface.address >= address_limit() ||
        (surface.format != G2D_RGBA8888 && surface.format != G2D_BGRA8888))
        return false;
    const uint64_t span = uint64_t(surface.height - 1) * surface.pitch + uint64_t(surface.width) * 4;
    return surface.bytes >= span && surface.bytes <= address_limit() - surface.address;
}

bool IntelBltEncoder::room(uint32_t count) const
{
    return words_ && count_ <= capacity_ && count <= capacity_ - count_;
}

G2DStatus IntelBltEncoder::fill(const IntelLinearSurface &dst, const G2DRect &rect, G2DColor color)
{
    if (finished_) return G2D_INVALID;
    if (!generation_supported()) return G2D_UNSUPPORTED;
    if (!valid_surface(dst) || !inside(dst, rect)) return G2D_INVALID;
    const bool wide = generation_ == IntelGeneration::Skylake;
    if (!room(wide ? 7 : 6)) return G2D_NO_MEMORY;
    const uint32_t red  = dst.format == G2D_RGBA8888 ? color.r : color.b;
    const uint32_t blue = dst.format == G2D_RGBA8888 ? color.b : color.r;
    auto          *out  = words_ + count_;
    *out++              = (2U << 29) | (0x50U << 22) | (3U << 20) | (wide ? 5 : 4);
    *out++              = (3U << 24) | (0xf0U << 16) | dst.pitch;
    *out++              = coordinate(uint32_t(rect.x), uint32_t(rect.y));
    *out++              = coordinate(uint32_t(rect.x) + rect.width, uint32_t(rect.y) + rect.height);
    *out++              = uint32_t(dst.address);
    if (wide) *out++ = uint32_t(dst.address >> 32);
    *out++  = red | uint32_t(color.g) << 8 | blue << 16 | uint32_t(color.a) << 24;
    count_ += wide ? 7 : 6;
    return G2D_OK;
}

G2DStatus IntelBltEncoder::copy(const IntelLinearSurface &dst, uint32_t x, uint32_t y, const IntelLinearSurface &src,
                                const G2DRect &rect)
{
    if (finished_) return G2D_INVALID;
    if (!generation_supported()) return G2D_UNSUPPORTED;
    if (!valid_surface(src) || !valid_surface(dst) || !inside(src, rect) || uint64_t(x) + rect.width > dst.width ||
        uint64_t(y) + rect.height > dst.height)
        return G2D_INVALID;
    if (src.format != dst.format || (src.address < dst.address + dst.bytes && dst.address < src.address + src.bytes))
        return G2D_UNSUPPORTED;
    const bool wide = generation_ == IntelGeneration::Skylake;
    if (!room(wide ? 10 : 8)) return G2D_NO_MEMORY;
    auto *out = words_ + count_;
    *out++    = (2U << 29) | (0x53U << 22) | (3U << 20) | (wide ? 8 : 6);
    *out++    = (3U << 24) | (0xccU << 16) | dst.pitch;
    *out++    = coordinate(x, y);
    *out++    = coordinate(x + rect.width, y + rect.height);
    *out++    = uint32_t(dst.address);
    if (wide) *out++ = uint32_t(dst.address >> 32);
    *out++ = coordinate(uint32_t(rect.x), uint32_t(rect.y));
    *out++ = src.pitch;
    *out++ = uint32_t(src.address);
    if (wide) *out++ = uint32_t(src.address >> 32);
    count_ += wide ? 10 : 8;
    return G2D_OK;
}

G2DStatus IntelBltEncoder::blt_barrier()
{
    if (finished_) return G2D_INVALID;
    if (!generation_supported()) return G2D_UNSUPPORTED;
    const uint32_t length = generation_ == IntelGeneration::Skylake ? 5 : 4;
    if (!room(length)) return G2D_NO_MEMORY;
    // MI_FLUSH_DW pauses the parser until pending drawing operations complete.
    // No post-sync write, no TLB invalidation (which would require a write).
    words_[count_++] = (0x26U << 23) | (length - 2);
    for (uint32_t i = 1; i < length; ++i)
        words_[count_++] = 0;
    return G2D_OK;
}

G2DStatus IntelBltEncoder::flush(uint64_t status_address, uint64_t value, bool invalidate_tlb)
{
    if (finished_) return G2D_INVALID;
    if (!generation_supported()) return G2D_UNSUPPORTED;
    if ((status_address & 63) || status_address > address_limit() - 8) return G2D_INVALID;
    const bool wide = generation_ == IntelGeneration::Skylake;
    if (!room(wide ? 5 : 4)) return G2D_NO_MEMORY;
    auto *out = words_ + count_;
    *out++    = (0x26U << 23) | (1U << 14) | (invalidate_tlb ? 1U << 18 : 0) | (wide ? 3 : 2);
    *out++    = uint32_t(status_address) | 4U; // GGTT destination, not the context's PPGTT.
    if (wide) *out++ = uint32_t(status_address >> 32);
    *out++  = uint32_t(value);
    *out++  = uint32_t(value >> 32);
    count_ += wide ? 5 : 4;
    return G2D_OK;
}

G2DStatus IntelBltEncoder::finish(bool batch_buffer_end)
{
    if (finished_) return G2D_INVALID;
    if (!generation_supported()) return G2D_UNSUPPORTED;
    const uint32_t end     = batch_buffer_end ? 1 : 0;
    const uint32_t padding = (count_ + end) & 1;
    if (!room(end + padding)) return G2D_NO_MEMORY;
    if (end) words_[count_++] = 0x0aU << 23; // MI_BATCH_BUFFER_END, never a ring tail acknowledgement.
    if (padding) words_[count_++] = 0;       // MI_NOOP for QWord-aligned command sequences.
    finished_ = true;
    return G2D_OK;
}
} // namespace gpu

#pragma once

#include <graphics/accel2d.h>

namespace gpu {
enum class IntelGeneration : uint32_t
{
    Haswell = 75,
    Skylake = 90,
};

struct IntelLinearSurface
{
    uint64_t address, bytes; // Private GPU virtual allocation, never a CPU pointer.
    uint32_t width, height, pitch, format;
};

// Original PRM encoders. Coordinates must already be clipped. The two generations
// have different address/packet widths; no register submission is implied here.
// Rejection preserves the complete caller buffer and cursor. The device owner
// must flush/invalidate, submit and fence the resulting stream separately.
class IntelBltEncoder {
  public:
    IntelBltEncoder(IntelGeneration generation, uint32_t *words, uint32_t capacity)
        : generation_(generation), words_(words), capacity_(capacity)
    {
    }
    G2DStatus fill(const IntelLinearSurface &dst, const G2DRect &rect, G2DColor color);
    // Aliased allocations are rejected: the adapter must use independent scratch.
    // This also avoids Haswell's documented same-cacheline left-copy erratum.
    G2DStatus copy(const IntelLinearSurface &dst, uint32_t x, uint32_t y, const IntelLinearSurface &src,
                   const G2DRect &rect);
    // Drain prior BLT reads/writes before a dependent operation, without publishing a fence value.
    G2DStatus blt_barrier();
    // QWord post-sync to a private GGTT status slot. Require 64-byte alignment to
    // avoid the documented QWord-write address-bit-5 erratum on both generations.
    G2DStatus flush(uint64_t status_address, uint64_t value, bool invalidate_tlb);
    G2DStatus finish(bool batch_buffer_end);
    uint32_t  count() const
    {
        return count_;
    }

  private:
    IntelGeneration generation_;
    uint32_t       *words_;
    uint32_t        capacity_, count_{};
    bool            finished_{};
    bool            generation_supported() const;
    bool            valid_surface(const IntelLinearSurface &) const;
    bool            room(uint32_t count) const;
    uint64_t        address_limit() const;
};
} // namespace gpu

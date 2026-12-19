#pragma once

#include "vega_io.h"

namespace gpu::amd {
inline constexpr uint32_t kVegaSdmaRingBytes = 64U * 1024;
inline constexpr uint32_t kVegaSdmaMaxBytes  = 4U << 20;

struct VegaSdmaTransfer
{
    enum class Kind : uint8_t
    {
        Copy,
        Fill
    };
    Kind     kind;
    uint64_t target;
    uint64_t source;
    uint32_t bytes, color;
};

class VegaSdma {
  public:
    static VegaStatus available(const VegaIo &io, unsigned instance);
    VegaStatus        start(const VegaIo &io, unsigned instance, VegaVram ring, VegaVram fence, VegaVram pixels);
    G2DStatus         submit(const VegaSdmaTransfer *transfers, uint32_t count);
    G2DStatus         wait();
    VegaStatus        park();
    bool              published() const
    {
        return published_;
    }

  private:
    void     put(uint32_t word);
    void     put_address(uint64_t addr);
    uint32_t get(uint32_t reg) const
    {
        return io_.get(base_ + reg);
    }
    void set(uint32_t reg, uint32_t value) const
    {
        io_.set(base_ + reg, value);
    }

    VegaIo   io_{};
    VegaVram ring_{}, fence_{}, pixels_{};
    uint64_t produced_{};
    uint32_t base_{}, sequence_{};
    bool     published_{}, active_{}, accepted_{};
};
} // namespace gpu::amd

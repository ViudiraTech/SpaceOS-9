#pragma once

#include <graphics/accel2d.h>

namespace gpu {
// Single device-owner FIFO. Command bytes are copied before NEXT_CMD is published;
// the host never retains the caller's stream. MMIO mappings live for the boot.
class SvgaFifo {
  public:
    G2DStatus initialize(volatile uint32_t *memory, uint32_t bytes, uint32_t header_bytes);
    G2DStatus write(const uint32_t *stream, uint32_t count);
    G2DStatus progress() const;
    uint32_t  capabilities() const;
    uint32_t  fence() const;
    void      reset();

  private:
    volatile uint32_t *memory_{};
    uint32_t           bytes_{}, header_bytes_{};
};
} // namespace gpu

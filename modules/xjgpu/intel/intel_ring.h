#pragma once

#include "intel_memory.h"
#include <graphics/accel2d_driver.h>

namespace gpu {
struct IntelRegisterIo
{
    void *context;
    uint32_t (*read)(void *context, uint32_t offset);
    void (*write)(void *context, uint32_t offset, uint32_t value);
    uint64_t (*now)(void *context);
    void (*sleep)(void *context, uint64_t ns);
};

// Gen7.5 BCS ring submission. The device owner must hold acknowledged forcewake,
// own the MMIO aperture and GGTT allocations, disable prior BCS users and keep
// their mappings alive. This does not initialize an RCS or a Gen9 logical context.
// A failed start/submit/stop can retain hardware references: never release the
// allocations until stop() succeeds or the owner acknowledges a full engine reset.
class HaswellBltRing {
  public:
    G2DStatus start(const IntelRegisterIo &io, const IntelGttAllocation &ring, const IntelGttAllocation &status);
    // Trusted, already encoded, QWord-aligned ring commands without BATCH_END.
    // Appends its own ordered MI_FLUSH_DW completion write. One frame in flight;
    // large frames must be split before admission, never after publication.
    // OK accepts normally; PENDING accepts an ambiguous tail publication and
    // the fence then reports DEVICE_LOST. Other returns publish nothing.
    G2DStatus submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket);
    G2DStatus poll(G2DDriverFence ticket);
    G2DStatus wait(G2DDriverFence ticket);
    G2DStatus stop();
    bool      healthy() const
    {
        return started_ && !fault_;
    }

  private:
    IntelRegisterIo    io_{};
    uint32_t          *ring_{};
    volatile uint64_t *status_{};
    uint64_t           ring_address_{}, status_address_{}, sequence_{}, submitted_at_{};
    uint32_t           bytes_{}, tail_{};
    G2DDriverFence     pending_{}, completed_{}, last_ticket_{};
    bool               started_{}, fault_{};
    uint32_t           read(uint32_t offset) const;
    void               write(uint32_t offset, uint32_t value) const;
    G2DStatus          wait_register(uint32_t offset, uint32_t mask, uint32_t expected);
    G2DStatus          lose(G2DStatus status);
};
} // namespace gpu

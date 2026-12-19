#pragma once

#include "intel_compute.h"
#include "intel_ring.h"

namespace gpu {
// Gen7.5 RCS transport for owner-prepared GPGPU streams. The owner supplies
// acknowledged GT/render forcewake and pinned private GGTT ring/status storage.
// This class does not acquire PCI, reset an engine, or switch PPGTT contexts.
// Once a tail may have reached hardware, an error retains all DMA references;
// only successful stop (or a separate acknowledged hardware reset) can retire them.
class HaswellRenderRing {
  public:
    G2DStatus start(const IntelRegisterIo &io, const IntelGttAllocation &ring, const IntelGttAllocation &status);
    G2DStatus submit(const uint32_t *commands, uint32_t count, G2DDriverFence ticket);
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
    G2DStatus          lose(G2DStatus status);
    G2DStatus          idle_after_stop_request();
};
} // namespace gpu

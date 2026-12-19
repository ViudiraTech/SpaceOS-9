#pragma once

#include "intel_ring.h"

namespace gpu {
// Gen9 BCS ring-buffer-mode transport. Skylake supports direct ring-register
// programming when Execlists are not configured; this owner admits only the
// disabled BCS with Execlists and PPGTT both off. It never builds or submits
// an Execlist context. A failed submission retains its allocations until a
// separate hardware reset proves DMA has stopped.
class SkylakeBltRing {
  public:
    // KBL PRM Vol. 2c part 2, p. 768: the BCS ring start consumes only
    // a 4 KiB-aligned address with bits 31:29 clear.
    static constexpr uint32_t address_limit = 1U << 29;

    G2DStatus start(const IntelRegisterIo &io, const IntelGttAllocation &ring, const IntelGttAllocation &status);
    // Trusted Gen9 BLT packets without BATCH_END. The transport appends its
    // own ordered QWord completion write and NOOP alignment before one tail write.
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
    uint32_t           bytes_{}, tail_{}, mode_bits_{};
    G2DDriverFence     pending_{}, completed_{}, last_ticket_{};
    bool               started_{}, fault_{};
    uint32_t           read(uint32_t offset) const;
    void               write(uint32_t offset, uint32_t value) const;
    G2DStatus          wait_register(uint32_t offset, uint32_t mask, uint32_t expected);
    G2DStatus          lose(G2DStatus status);
};
} // namespace gpu

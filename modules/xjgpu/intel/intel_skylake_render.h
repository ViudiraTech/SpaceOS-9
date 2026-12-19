#pragma once

#include "intel_gen95.h"
#include "intel_ring.h"
#include "intel_skylake_compute.h"

namespace gpu {
// Gen9 RCS Execlists transport. The device owner supplies acknowledged Render
// and GTI forcewake and pinned GGTT allocations. Admission requires a disabled
// firmware RCS and no valid/pending Execlist. A Render-only ready/reset handshake
// precedes selecting Execlists; it never resets BCS or any display domain.
//
// One context and one batch may be in flight. A GPU QWord fence alone does not
// retire the context: the matching CSB context-complete/active-to-idle report and
// empty Execlists queue are also required. Faults quarantine all DMA references.
class SkylakeRenderQueue {
  public:
    G2DStatus start(const IntelRegisterIo &io, const IntelGttAllocation &ring, const IntelGttAllocation &context,
                    const IntelGttAllocation &status, const IntelGen95Render *gen95 = nullptr);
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
    uint32_t          *ring_{}, *context_{};
    volatile uint64_t *status_{};
    uint64_t           ring_address_{}, context_address_{}, status_address_{}, sequence_{}, submitted_at_{};
    uint32_t           bytes_{}, tail_{}, csb_read_{5}, sqc_{}, mocs_pair_{};
    uint32_t           rpcs_{};
    bool               gen95_context_{};
    struct GtWorkaround { uint32_t offset, added; } gen95_gt_[3]{};
    G2DDriverFence     pending_{}, completed_{}, last_ticket_{};
    bool               started_{}, fault_{}, csb_seen_{}, context_complete_{};
    uint32_t           read(uint32_t offset) const;
    void               write(uint32_t offset, uint32_t value) const;
    G2DStatus          lose(G2DStatus status);
    G2DStatus          wait_bits(uint32_t offset, uint32_t mask, uint32_t value);
    G2DStatus          reset_idle();
    G2DStatus          consume_status();
    G2DStatus          configure_gen95_gt(const IntelGen95Render &profile);
    G2DStatus          restore_gen95_gt();
    bool               mode_valid() const;
    bool               queue_idle() const;
    void               initialize_context(uint32_t tail);
};
} // namespace gpu

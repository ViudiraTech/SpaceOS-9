#pragma once

#include <stdint.h>

namespace gpu {
// Diagnostic ABA schedule. The backend latches the requested policy only at
// the next mixed submission; this clock never mutates an in-flight batch.
class CadenceSchedule
{
  public:
    unsigned update(uint64_t now, bool desktop)
    {
        if (!started_ && desktop) { started_ = true; began_ = now; }
        if (!started_ || now < began_) return phase_;
        const uint64_t elapsed = now - began_;
        const unsigned next = elapsed < 5000000000ULL ? 0 : elapsed < 25000000000ULL ? 1 :
                              elapsed < 45000000000ULL ? 2 : elapsed < 65000000000ULL ? 3 : 4;
        // A backward clock cannot repeat an already finished experimental phase.
        if (next > phase_) phase_ = next;
        return phase_;
    }
    static uint8_t policy(unsigned phase) { return phase == 1 || phase == 3 ? 1 : 0; }
  private:
    uint64_t began_{};
    unsigned phase_{};
    bool started_{};
};
} // namespace gpu

uint8_t graphics_cadence_policy_requested();
// One atomic snapshot: low bit is applied mode, upper bits count mode changes.
// A -> B -> A with no input still has a different identity.
uint64_t graphics_cadence_policy_identity();
uint8_t graphics_cadence_policy_applied();
void graphics_cadence_policy_latched(uint8_t policy, uint64_t fence);
void graphics_cadence_service(uint64_t now, bool desktop);
void graphics_cadence_callback_record(uint64_t begin, uint64_t end, bool submit, uint8_t policy);

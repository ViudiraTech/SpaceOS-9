#pragma once

#include "intel_ring.h"

namespace gpu {
// A separate Gen9 pipe-A cursor. Images are immutable after publication. Closing
// withdraws update leases before retiring display DMA; uncertainty pins GGTT.
class SkylakeCursor {
  public:
    G2DStatus configure(const IntelRegisterIo &io, IntelGgtt &arena, uint32_t width, uint32_t height);
    G2DStatus update(const uint32_t *rgba, uint32_t width, uint32_t height, int32_t x, int32_t y, bool visible);
    G2DStatus validate() const;
    G2DStatus stop();
    bool      available() const
    {
        return __atomic_load_n(&state_, __ATOMIC_ACQUIRE) == 1 && !__atomic_load_n(&closing_, __ATOMIC_ACQUIRE);
    }
    bool configured() const
    {
        return __atomic_load_n(&state_, __ATOMIC_ACQUIRE) != 0;
    }
    void close_after_stop();

  private:
    static constexpr uint32_t kSlots = 8, kSlotBytes = 65536, kPixels = 64 * 64;
    IntelRegisterIo           io_{};
    IntelGttAllocation       *allocation_{};
    uint32_t  saved_control_{}, saved_base_{}, saved_position_{}, saved_fbc_{}, saved_buffer_{}, saved_wm_[9]{};
    uint32_t  buffer_{}, watermark_{}, screen_width_{}, screen_height_{}, used_{}, current_{~0U};
    int32_t   x_{}, y_{};
    uint32_t  state_{}, updaters_{};
    uint64_t  epoch_{};
    bool      closing_{true}, stopping_{}, published_{}, visible_{};
    bool      enter();
    void      leave();
    bool      powered() const;
    bool      owned_base(uint32_t value) const;
    G2DStatus validate_owned() const;
};
} // namespace gpu

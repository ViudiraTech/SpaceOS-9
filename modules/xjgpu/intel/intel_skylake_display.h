#pragma once

#include "intel_ring.h"
#include "intel_skylake_cursor.h"

namespace gpu {
void log_gen95_boot_display(const IntelRegisterIo &io);

// Gen9 firmware-mode primary-plane handoff. It validates the active linear
// scanout and its 64-bit GGTT PTEs, then uses two aligned private scanouts and
// primary-plane flips. It never modesets or reclaims firmware mappings.
class SkylakeBootDisplay {
  public:
    G2DStatus configure(const GpuPciDevice &pci, const IntelRegisterIo &io, volatile uint64_t *table,
                        uint32_t table_bytes, IntelGgtt &arena,
                        const G2DSurfaceDesc &desc, uint64_t aperture_physical, bool owned_render = false,
                        bool gen95 = false);
    G2DStatus validate() const;
    G2DStatus flip_to_scanout(uint32_t index);
    G2DStatus restore_firmware();
    bool cursor_available() const { return cursor_.available(); }
    G2DStatus update_cursor(const uint32_t *rgba, uint32_t width, uint32_t height, int32_t x, int32_t y, bool visible)
    { return cursor_.update(rgba, width, height, x, y, visible); }
    G2DStatus stop_cursor() { return cursor_.stop(); }
    bool      has_private_front() const
    {
        return front_ < 2;
    }
    bool needs_firmware_restore() const
    {
        return front_ < 2 || flip_uncertain_;
    }
    const IntelLinearSurface &active_scanout() const
    {
        return scanouts_[front_];
    }
    void      close_after_stop();
    bool      configured() const
    {
        return entries_ != nullptr;
    }
    const IntelLinearSurface &target() const
    {
        return target_;
    }
    const IntelLinearSurface &scanout(uint32_t index) const
    {
        return scanouts_[index];
    }
    const GpuDmaBuffer &scanout_memory(uint32_t index) const
    {
        return scanout_allocations_[index]->memory;
    }
    uint32_t back_scanout_index() const
    {
        return front_ == 0 ? 1 : 0;
    }
    bool needs_initial_copy(uint32_t index) const
    {
        return !scanout_initialized_[index];
    }
    void mark_scanout_initialized(uint32_t index)
    {
        scanout_initialized_[index] = true;
    }

  private:
    struct Register
    {
        uint32_t offset, value, mask;
    };
    SkylakeCursor      cursor_;
    IntelRegisterIo    io_{};
    IntelLinearSurface target_{};
    IntelLinearSurface scanouts_[2]{};
    IntelGttAllocation *scanout_allocations_[2]{};
    IntelGgtt         *arena_{};
    volatile uint64_t *table_{};
    uint64_t          *entries_{};
    uint32_t           first_{}, pages_{}, pipe_offset_{}, register_count_{}, front_{~uint32_t(0)};
    bool               flip_uncertain_{};
    mutable bool       psr2_change_reported_{};
    bool               scanout_initialized_[2]{};
    Register           registers_[40]{};
    void               remember(uint32_t offset, uint32_t value, uint32_t mask = ~uint32_t(0));
    G2DStatus          validate_static() const;
};
} // namespace gpu

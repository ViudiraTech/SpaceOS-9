#pragma once

#include "intel_ring.h"

namespace gpu {
// Haswell handoff for a single firmware primary. It validates the firmware mode
// and allocates two private linear scanouts in the driver's GGTT arena.
// Only the selected primary's surface base is written. PLANE_SURFLIVE confirms it.
class HaswellBootDisplay {
  public:
    G2DStatus configure(const GpuPciDevice &pci, const IntelRegisterIo &io, volatile uint32_t *table,
                        uint32_t table_bytes, uint32_t private_first, uint32_t private_pages, IntelGgtt &arena,
                        const G2DSurfaceDesc &desc, uint64_t aperture_physical, bool owned_render = false);
    G2DStatus validate() const;
    G2DStatus flip_to_scanout(uint32_t index);
    G2DStatus restore_firmware();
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
    // Only after BLT DMA stopped. Firmware mappings/storage are never freed or changed.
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
    IntelRegisterIo    io_{};
    IntelLinearSurface target_{};
    IntelLinearSurface scanouts_[2]{};
    IntelGttAllocation *scanout_allocations_[2]{};
    IntelGgtt         *arena_{};
    volatile uint32_t *table_{};
    uint32_t          *entries_{};
    uint32_t           first_{}, pages_{}, register_count_{}, pipe_offset_{}, front_{~uint32_t(0)};
    bool               flip_uncertain_{};
    bool               scanout_initialized_[2]{};
    Register           registers_[24]{};
    void               remember(uint32_t offset, uint32_t value, uint32_t mask = ~uint32_t(0));
    G2DStatus          validate_static() const;
    G2DStatus          flip_and_wait(uint32_t address);
};
} // namespace gpu

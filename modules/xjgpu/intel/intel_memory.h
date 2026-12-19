#pragma once

#include "intel_command.h"
#include <graphics/gpu_platform.h>

namespace gpu {
G2DStatus intel_ggtt_pte(IntelGeneration generation, uint64_t physical, uint64_t *entry);

struct IntelGttAllocation
{
    GpuDmaBuffer        memory;
    uint64_t            address;
    uint32_t            first, pages;
    IntelGttAllocation *next;
};

// Single device-owner arena in an initially invalid GGTT range. The caller
// chooses the range and owns MMIO/table/callback lifetime. Gen9.5 limits
// teardown to allocations actually published by this owner.
class IntelGgtt {
  public:
    using Invalidate = G2DStatus (*)(void *);
    G2DStatus initialize(IntelGeneration generation, volatile void *table, uint32_t table_bytes, uint32_t first,
                         uint32_t pages, Invalidate invalidate, void *context, bool restore_allocations_only = false);
    uint32_t first_page() const { return first_; }
    bool overlaps(uint64_t address, uint64_t bytes) const;
    G2DStatus allocate(uint32_t bytes, IntelGttAllocation **allocation);
    // Allocate a contiguous range whose GGTT address satisfies the requested
    // power-of-two alignment. Used for scanout bases with display-specific
    // alignment and trailing-PTE requirements.
    G2DStatus allocate_aligned(uint32_t bytes, uint32_t alignment_bytes, IntelGttAllocation **allocation);
    // Call only after every fence using this allocation has completed. Restore
    // PTEs and acknowledge TLB invalidation BEFORE private DMA can be freed.
    G2DStatus release(IntelGttAllocation *allocation);
    // Mandatory precondition: the hardware owner has acknowledged that every
    // engine which could use this arena is stopped. A timeout is not sufficient.
    // Restore mappings and drain the journal, including failed publications.
    // A future owner must invalidate retained TLBs before enabling any engine.
    G2DStatus close_after_stop();
    bool      healthy() const
    {
        return table_ && !fault_;
    }

  private:
    IntelGeneration     generation_{};
    volatile void      *table_{};
    uint64_t           *original_{};
    uint8_t            *used_{};
    uint32_t            first_{}, pages_{};
    IntelGttAllocation *allocations_{};
    Invalidate          invalidate_{};
    void               *context_{};
    bool                fault_{}, restore_allocations_only_{};
    uint64_t            read_entry(uint32_t index) const;
    void                write_entry(uint32_t index, uint64_t value);
    void                restore(const IntelGttAllocation &allocation);
    bool                original_matches(uint32_t first, uint32_t pages) const;
};
} // namespace gpu

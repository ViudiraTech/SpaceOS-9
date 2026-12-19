#pragma once

#include "boot.h"
#include "compute_engine.h"
#include "copy_engine.h"

namespace gpu::nvidia {
inline constexpr uint32_t kGrArenaAlignment = 2U << 20;

struct GrSlice
{
    uint32_t offset, bytes;
};

struct GrContextLayout
{
    GrSlice golden[12], live[3];
    GrSlice instance[2], methods[2];
    GrSlice program;
    uint32_t surfaces, arena_bytes, runlist;
    uint32_t fecs_bytes, fecs_alignment;
};

// Query R570 before publishing a page table. The layout separates resident
// surfaces from the GR buffers the firmware can write through physical addresses.
BootResult query_gr_context(const BootRegisters &io, GspSession &session, uint32_t surface_bytes,
                            GrContextLayout &layout);

class GrChannel
{
public:
    // The CE owner keeps arena alive and prepares its reserved tail before open.
    BootResult open(const BootRegisters &io, GspSession &session, const GrContextLayout &layout, CopyPages arena);
    BootResult close();
    BootResult submit(const PixelDispatch *operations, uint32_t count);
    BootResult poll();
    BootResult wait();
    bool usable() const { return active_ && failure_.status == G2D_OK && session_->can_submit(); }
    bool published() const { return published_; }

private:
    void publish_batch();
    bool retired() const;

    BootRegisters io_{};
    GspSession *session_{};
    GpuDmaBuffer memory_{}, tables_{}, fecs_{};
    BootResult failure_{"gr-channel", G2D_OK};
    uint64_t program_{}, deferred_since_{};
    uint32_t token_{}, put_{}, next_{}, pending_{};
    bool active_{}, golden_{}, live_{}, published_{}, waiting_for_gsp_{};
};
} // namespace gpu::nvidia

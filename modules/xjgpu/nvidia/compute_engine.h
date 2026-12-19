#pragma once

#include "boot.h"
#include "compute_pixels.h"

namespace gpu::nvidia {
inline constexpr uint32_t kBlackwellComputeClass = 0xcec0;
inline constexpr uint32_t kAdaComputeClass = 0xc9c0;
inline constexpr uint32_t kAmpereComputeClass = 0xc7c0;
inline constexpr uint32_t kTuringComputeClass = 0xc5c0;
inline constexpr uint32_t kPixelQmdWords = 96;
inline constexpr uint32_t kComputePushWords = 12;
inline constexpr uint32_t kPixelBank2Offset = 16384 + 4096;
inline constexpr uint32_t kPixelProgramBytes = kPixelBank2Offset + 4096;

constexpr uint32_t compute_object_class(GspArchitecture architecture)
{
    switch (architecture)
    {
    case GspArchitecture::Turing: return kTuringComputeClass;
    case GspArchitecture::Ampere: return kAmpereComputeClass;
    case GspArchitecture::Ada: return kAdaComputeClass;
    case GspArchitecture::Blackwell: return kBlackwellComputeClass;
    }
    return 0;
}

// One device-visible QMD, its own constant bank, and its own immutable
// arguments. Chained jobs retain every slot through the terminal semaphore.
struct alignas(256) PixelSlot
{
    uint32_t qmd[kPixelQmdWords];
    alignas(256) uint32_t bank0[256];
    alignas(64) PixelDispatch arguments;
};
static_assert(sizeof(PixelSlot) == 1792);

struct PixelCompletion
{
    uint64_t address;
    uint32_t value;
};

void initialize_pixel_program(void *storage, GspArchitecture architecture = GspArchitecture::Blackwell);

// The host-visible slots belong to one GR channel. gpu_program names its
// immutable VRAM image, uploaded from initialize_pixel_program before admission.
// Does not publish the GPFIFO or write any pixels; the caller can reject
// the entire batch before advancing USERD.
G2DStatus encode_pixel_batch(PixelSlot *slots, uint64_t gpu_slots, uint64_t gpu_program,
                             const PixelDispatch *jobs, uint32_t count, PixelCompletion completion,
                             uint32_t (&push)[kComputePushWords],
                             GspArchitecture architecture = GspArchitecture::Blackwell);
} // namespace gpu::nvidia

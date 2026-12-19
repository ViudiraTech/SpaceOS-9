#pragma once

#include <graphics/gpu_platform.h>

namespace gpu {
// A private coherent allocation plus the SVGA 32-bit-PFN page-table graph.
// It is not a host object until an OTable/MOB command publishes root_pfn.
struct SvgaMemory
{
    GpuDmaBuffer data{}, tables{};
    uint32_t     bytes{}, depth{}, root_pfn{};
};
G2DStatus svga_memory_allocate(uint32_t bytes, SvgaMemory *memory);
// Only before publication, or after acknowledged detach/destroy and GPU completion.
void      svga_memory_release(SvgaMemory *memory);
} // namespace gpu

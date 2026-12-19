#pragma once

#include <efi/fbc.h>
#include <graphics/gpu_platform.h>

namespace gpu::amd {
inline constexpr uint16_t kVendor = 0x1002;
enum class VegaMode
{
    Copy,
    Compute,
    Desktop
};
class VegaBackend;
bool      start_vega_probe(const FrameBufferConfig &framebuffer, uint64_t physical, VegaMode mode);
// Return the tested backend without exposing its callbacks to the G2D executor.
G2DStatus take_vega_renderer(GpuPciDevice &pci, VegaBackend *&renderer);
bool      start_vega_restart();
G2DStatus vega_restart_status();
} // namespace gpu::amd

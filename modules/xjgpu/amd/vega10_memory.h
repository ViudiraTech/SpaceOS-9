#pragma once

#include <graphics/gpu_platform.h>

#include "vega_io.h"

namespace gpu::amd {
inline constexpr uint64_t kVegaWorkspaceBytes = 8U << 20;
inline constexpr uint64_t kVegaDesktopBytes   = kVegaWorkspaceBytes + (128U << 20);
inline constexpr uint64_t kVegaVramPageBytes  = 4096;

struct VegaVramRange
{
    uint64_t offset, bytes;
};

struct VegaVbios
{
    VegaVramRange firmware, driver;
};

struct VegaWorkspace
{
    uint64_t offset, gpu_address, physical_address, vram_bytes, bytes;
};

struct VegaScanout
{
    uint64_t address, bytes;
    uint32_t heads;
};

struct VegaOutputBuffer
{
    uint64_t address, bytes;
};

bool       parse_vega_vbios(const uint8_t *rom, uint32_t bytes, uint16_t device, VegaVbios &result);
VegaStatus read_vega_vbios(const VegaIo &io, const GpuPciDevice &pci, VegaVramRange gop, VegaVbios &bios);
VegaStatus plan_vega_workspace(const VegaIo &io, uint64_t aperture_bytes, VegaVramRange gop, const VegaVbios &bios,
                               VegaWorkspace &workspace, const G2DSurfaceDesc *desktop = nullptr);
VegaStatus recheck_vega_workspace(const VegaIo &io, uint64_t aperture_bytes, VegaVramRange gop, const VegaVbios &bios,
                                 const VegaWorkspace &workspace);
VegaStatus find_vega_scanout(const VegaIo &io, const VegaWorkspace &workspace, VegaVramRange console,
                             const G2DSurfaceDesc &desc, VegaScanout &output);
// The probe supplies a console range only when the entire boot framebuffer
// lies in the selected Vega device's PCI framebuffer BAR.
VegaStatus find_vega_firmware_copy(const VegaIo &io, const VegaWorkspace &workspace, VegaVramRange console,
                                   const G2DSurfaceDesc &desc, VegaOutputBuffer &output);
} // namespace gpu::amd

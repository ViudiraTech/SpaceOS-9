#pragma once

#include <graphics/accel2d_display.h>

#include "copy_channel.h"

namespace gpu::nvidia {
struct ConsoleScanout
{
    CopyPages pages{};
    uint32_t first_pixel_offset{}; // From the start of the mapped page range.
};

struct Scanout
{
    G2DSurfaceView framebuffer;
    // On the display-owning GPU this is the GSP-reserved firmware console.
    // On a hybrid system the CE retires its readback before CPU aperture writes.
    ConsoleScanout console;
};

struct ScanoutVerification
{
    BootResult result;
    bool console_mapping_mismatch{};
};

struct ScanoutTransfer
{
    uint64_t bytes{};
    uint32_t batches{}, staging_bytes{};
};

inline bool has_bar(const GpuPciBar &bar, uint64_t bytes)
{
    return bar.memory && bar.address && bar.bytes >= bytes && bar.bytes <= __UINT64_MAX__ - bar.address;
}

// The caller has validated the half-open framebuffer interval.
inline bool bar_overlaps(const GpuPciBar &bar, uint64_t first, uint64_t end)
{
    return has_bar(bar, 1) && first < bar.address + bar.bytes && bar.address < end;
}

BootResult plan_console(const GpuPciDevice &device, uint64_t physical, uint64_t bytes, bool render,
                        ConsoleScanout &console, uint64_t &reservation);
BootResult check_scanout(CopyChannel &copy, const Scanout &output);
ScanoutVerification verify_scanout_pixels(CopyChannel &copy, const Scanout &output, CopyPixels source,
                                          const G2DRect *regions, uint32_t count);
G2DStatus present_scanout(CopyChannel &copy, const Scanout &output, CopyPixels source,
                          const G2DRect *regions, uint32_t count, ScanoutTransfer &transfer);
} // namespace gpu::nvidia

#pragma once

#include <efi/fbc.h>
#include <graphics/gpu_platform.h>

#include "boot.h"

namespace gpu::nvidia {
class NvidiaCopyBackend;

struct ReadyRenderer
{
    GpuPciDevice pci;
    NvidiaCopyBackend *renderer;
    bool has_scanout;
};

bool start_nvidia(const FrameBufferConfig &framebuffer, uint64_t physical, bool render);
// Only the desktop worker takes the result, once. It may register callbacks
// after the startup worker has finished touching the renderer.
G2DStatus take_renderer(ReadyRenderer &ready);
bool get_active_gsp(GpuPciDevice &pci, GspSession *&session, BootRegisters &io);
bool start_display_restart();
G2DStatus display_restart_status();
} // namespace gpu::nvidia

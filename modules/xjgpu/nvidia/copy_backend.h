// NVIDIA's GSP-backed G2D renderer.
#pragma once

#include <graphics/accel2d_display.h>

#include "copy_probe.h"
#include "gr_channel.h"
#include "scanout.h"

namespace gpu::nvidia {
class NvidiaCopyBackend
{
public:
    CopyProbeResult initialize(const BootRegisters &io, GspSession &session, BootResult *graphics = nullptr,
                               const Scanout &output = {});
    G2DStatus install();
    BootResult configure_display(const Scanout &output);
    G2DStatus install_display();
    bool native_display() const { return display_.console.pages.bytes != 0; }
    G2DStatus firmware_output_status() const
    {
        // The display worker can publish GOP while the CE channel is rebuilt.
        return session_ ? check_console_binding(registers_, *session_).status : G2D_OK;
    }
    BootResult stop();
    bool retired() const { return retired_; }
    bool can_restart() const;
    BootResult restart();

private:
    G2DDisplayRegionOps2 display_ops() const;

    struct Surface
    {
        G2DSurfaceDesc desc;
        uint64_t offset, bytes;
        Surface *next;
        CopyPixels pixels(uint32_t x, uint32_t y) const;
    };

    static NvidiaCopyBackend &from(void *context) { return *static_cast<NvidiaCopyBackend *>(context); }
    static G2DStatus query(void *context, const G2DCommand *command);
    static G2DStatus create(void *context, const G2DSurfaceDesc *desc, void **object);
    static void release(void *context, void *object);
    static G2DStatus upload(void *context, void *object, const G2DSurfaceView *host);
    static G2DStatus upload_region(void *context, void *object, const G2DSurfaceView *host, const G2DRect *rect);
    static G2DStatus upload_regions(void *context, void *object, const G2DSurfaceView *host,
                                     const G2DRect *rects, uint32_t count);
    static G2DStatus download(void *context, void *object, const G2DRect *rect, G2DSurfaceView *host);
    static G2DStatus submit(void *context, const G2DDriverOperation *op, G2DDriverFence ticket);
    static G2DStatus batch(void *context, const G2DDriverOperation *ops, uint32_t count, G2DDriverFence ticket);
    static G2DStatus poll(void *context, G2DDriverFence ticket);
    static G2DStatus quiesce(void *context) { return from(context).stop().status; }
    static G2DStatus present(void *context, void *object, const G2DSurfaceDesc *desc);
    static G2DStatus present_damage(void *context, void *object, const G2DSurfaceDesc *desc, const G2DRect *damage);
    static G2DStatus present_regions(void *context, void *object, const G2DSurfaceDesc *desc,
                                     const G2DRect *regions, uint32_t count);

    Surface *lookup(void *object);
    G2DStatus compact_surfaces();
    CopyProbeResult open_channels(BootResult *graphics, const Scanout &output);
    G2DStatus encode(CopyBatch &batch, const G2DDriverOperation &op);
    G2DStatus encode_pixel(const G2DDriverOperation &op, PixelDispatch &job);
    G2DStatus probe_deferred_console();
    CopyChannel channel_;
    GrChannel graphics_;
    // Bound by startup before publication. Warm restart only reopens channels.
    BootRegisters registers_{};
    GspSession *session_{};
    Scanout display_{};
    ConsoleScanout deferred_console_{};
    uint64_t next_console_probe_{};
    G2DDriverFence ticket_{};
    Surface surfaces_[G2D_DEVICE_CACHE_SURFACES]{};
    PixelDispatch jobs_[G2D_MAX_COMMANDS]{};
    Surface *live_{};
    GspArchitecture architecture_{};
    uint32_t reported_transfers_{};
    bool checked_{}, compute_{}, display_verified_{}, retired_{};
};
} // namespace gpu::nvidia

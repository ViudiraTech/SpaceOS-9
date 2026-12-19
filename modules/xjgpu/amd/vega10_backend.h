#pragma once

#include "vega10_compute_test.h"
#include "vega10_memory.h"
#include <graphics/accel2d_display.h>

namespace gpu::amd {
class VegaBackend {
  public:
    VegaComputeTest initialize(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram workspace, uint64_t physical,
                               const VegaFirmwareLayout &boot, const VegaFirmwareLayout &mec, VegaPayload rlc);
    G2DStatus       install();
    G2DStatus       configure_display(const G2DSurfaceView &framebuffer);
    VegaStatus      configure_output(const VegaWorkspace &workspace, VegaVramRange console);
    G2DStatus       install_display();
    bool            direct_scanout() const
    {
        return scanout_.heads != 0;
    }
    bool            device_display_copy() const
    {
        return direct_scanout() || firmware_copy_.bytes != 0;
    }
    G2DStatus  firmware_output_status() const;
    VegaStatus stop();
    bool       retired() const { return !ready_ && !queue_.published(); }
    bool       can_restart() const;
    VegaComputeTest restart();

  private:
    G2DDisplayRegionOps2 display_ops() const;

    struct Surface
    {
        G2DSurfaceDesc desc;
        uint64_t       offset, bytes;
        Surface       *next;
        uint32_t       pitch() const
        {
            return desc.width * 4;
        }
        uint64_t at(uint32_t x, uint32_t y) const
        {
            return offset + uint64_t(y) * pitch() + uint64_t(x) * 4;
        }
    };

    static VegaBackend &from(void *context)
    {
        return *static_cast<VegaBackend *>(context);
    }
    static G2DStatus query(void *, const G2DCommand *);
    static G2DStatus create(void *, const G2DSurfaceDesc *, void **);
    static void      release(void *, void *);
    static G2DStatus upload(void *, void *, const G2DSurfaceView *);
    static G2DStatus upload_region(void *, void *, const G2DSurfaceView *, const G2DRect *);
    static G2DStatus upload_regions(void *, void *, const G2DSurfaceView *, const G2DRect *, uint32_t);
    static G2DStatus download(void *, void *, const G2DRect *, G2DSurfaceView *);
    static G2DStatus submit(void *, const G2DDriverOperation *, G2DDriverFence);
    static G2DStatus batch(void *, const G2DDriverOperation *, uint32_t, G2DDriverFence);
    static G2DStatus poll(void *, G2DDriverFence);
    static G2DStatus quiesce(void *context)
    {
        return from(context).stop().status;
    }
    static G2DStatus present(void *, void *, const G2DSurfaceDesc *);
    static G2DStatus present_damage(void *, void *, const G2DSurfaceDesc *, const G2DRect *);
    static G2DStatus present_regions(void *, void *, const G2DSurfaceDesc *, const G2DRect *, uint32_t);

    Surface       *find(void *object) const;
    bool           owns_workspace(const VegaWorkspace &workspace) const;
    G2DStatus      encode(const G2DDriverOperation &op, VegaPixels &job) const;
    G2DStatus      present_device_output(const Surface &surface, const G2DRect *regions, uint32_t count);
    void           read_pixels(const Surface &surface, const G2DRect &rect, const G2DSurfaceView &view, uint32_t x,
                               uint32_t y) const;
    VegaPsp        psp_;
    VegaMec        queue_;
    VegaIo         io_{};
    VegaVram       pixels_{};
    VegaWorkspace  workspace_{};
    VegaVramRange  console_{};
    VegaScanout    scanout_{};
    VegaOutputBuffer firmware_copy_{};
    G2DSurfaceView framebuffer_{};
    G2DDriverFence ticket_{};
    Surface        surfaces_[G2D_DEVICE_CACHE_SURFACES]{};
    VegaPixels     jobs_[G2D_MAX_COMMANDS]{};
    Surface       *live_{};
    bool           ready_{}, submitted_{}, output_pending_{}, output_verified_{}, restartable_{};
};
} // namespace gpu::amd

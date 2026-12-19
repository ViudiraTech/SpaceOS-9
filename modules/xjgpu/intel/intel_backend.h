#pragma once

#include "intel_device.h"
#include <graphics/accel2d_display.h>

namespace gpu {
// Gen7.5 adapter: BLT handles pure fill/direct-copy batches. Mixed alpha or
// format-conversion batches stay on RCS, including fill and aliased-source
// snapshots, with one publication. COMPOSITE is advertised only after the
// native RCS pixel/readback self-test passes on this device.
class HaswellBackend {
  public:
    G2DStatus initialize(const GpuPciDevice &pci, const IntelRegisterIo *transport = nullptr);
    G2DStatus install();
    G2DStatus configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical);
    G2DStatus install_display();
    bool      firmware_output_preserved() const
    {
        return device_.firmware_output_preserved();
    }
    bool firmware_output_restored() const
    {
        return device_.firmware_output_restored();
    }
    G2DStatus stop();

  private:
    HaswellGpu       device_;
    IntelSurface    *scratch_[2]{};
    G2DDriverFence   pending_{};
    bool             checked_{};
    bool             render_checked_{};
    bool             peek_mask_checked_{};
    G2DStatus        self_test(uint64_t generation = ~uint64_t(75));
    G2DStatus        render_self_test(IntelSurface *(&rejected)[2]);
    G2DStatus        handoff_self_test(IntelSurface *(&rejected)[2]);
    G2DStatus        scratch(uint32_t format, uint32_t width, uint32_t height);
    G2DStatus        encode(const G2DDriverOperation *, uint32_t, G2DDriverFence);
    G2DStatus        encode_blt(const G2DDriverOperation *, uint32_t, G2DDriverFence);
    G2DStatus        encode_compute(const G2DDriverOperation *, uint32_t, G2DDriverFence);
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
    static G2DStatus quiesce(void *);
    static G2DStatus present(void *, void *, const G2DSurfaceDesc *);
    static G2DStatus present_damage(void *, void *, const G2DSurfaceDesc *, const G2DRect *);
    static G2DStatus present_regions(void *, void *, const G2DSurfaceDesc *, const G2DRect *, uint32_t);
};
} // namespace gpu

#pragma once

#include "svga_dx_pixel.h"
#include <graphics/accel2d_damage.h>

namespace gpu {
// ABI 3 adapter for the native guest-backed DX interface. Client CPU storage is
// never published to SVGA; all surfaces, commands, scratch and scanout are private.
class VmwareBackend {
  public:
    G2DStatus initialize(const GpuPciDevice &pci);
    G2DStatus initialize(const GpuPciDevice &pci, uint32_t width, uint32_t height);
    // Requires a fully stopped old renderer and a stopped intervening CPU
    // display owner. Rebuilds guest tables, context and exact-pixel self-tests.
    G2DStatus restart();
    G2DStatus install();
    G2DStatus install_display();
    G2DStatus configure_display(uint32_t width, uint32_t height);
    G2DStatus stop();
    bool      healthy() const
    {
        return guest_.healthy();
    }
    uint32_t display_width() const
    {
        return transport_.width();
    }
    uint32_t display_height() const
    {
        return transport_.height();
    }

  private:
    VmwareSvga        transport_;
    SvgaGuest         guest_;
    SvgaDxPixel       pixels_;
    SvgaGuestSurface *scratch_[2]{}, *scanout_[2]{};
    uint32_t          scanout_slot_{};
    G2DDamage         scanout_damage_{};
    bool              checked_{}, display_installed_{}, peek_mask_checked_{};
    G2DStatus         scratch(uint32_t width, uint32_t height, unsigned slot);
    G2DStatus         encode(const G2DDriverOperation *, uint32_t, G2DDriverFence);
    G2DStatus         self_test();
    static G2DStatus  query(void *, const G2DCommand *);
    static G2DStatus  create(void *, const G2DSurfaceDesc *, void **);
    static void       release(void *, void *);
    static G2DStatus  upload(void *, void *, const G2DSurfaceView *);
    static G2DStatus  upload_region(void *, void *, const G2DSurfaceView *, const G2DRect *);
    static G2DStatus  upload_regions(void *, void *, const G2DSurfaceView *, const G2DRect *, uint32_t);
    static G2DStatus  download(void *, void *, const G2DRect *, G2DSurfaceView *);
    static G2DStatus  submit(void *, const G2DDriverOperation *, G2DDriverFence);
    static G2DStatus  batch(void *, const G2DDriverOperation *, uint32_t, G2DDriverFence);
    static G2DStatus  poll(void *, G2DDriverFence);
    static G2DStatus  quiesce(void *);
    static G2DStatus  present(void *, void *, const G2DSurfaceDesc *);
    static G2DStatus  present_damage(void *, void *, const G2DSurfaceDesc *, const G2DRect *);
    static G2DStatus  present_regions(void *, void *, const G2DSurfaceDesc *, const G2DRect *, uint32_t);
};
} // namespace gpu

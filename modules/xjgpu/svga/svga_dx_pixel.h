#pragma once

#include "svga_guest.h"
#include <graphics/accel2d_driver3.h>

namespace gpu {
// Fixed SM4 integer pixel program. Shader/data objects and all context tables
// belong to SvgaGuest; reset releases only handles after its successful quiesce.
class SvgaDxPixel {
  public:
    G2DStatus         initialize(SvgaGuest &guest);
    G2DStatus         constants(uint32_t index, const G2DDriverOperation &op, uint32_t sx, uint32_t sy, uint32_t dx,
                                uint32_t dy, bool opaque = false);
    G2DStatus         upload_constants();
    uint32_t         *draw(uint32_t *words, uint32_t index, SvgaGuestSurface &dst, SvgaGuestSurface &src,
                           SvgaGuestSurface &background, const G2DRect &damage) const;
    SvgaGuestSurface &dummy()
    {
        return *dummy_;
    }
    G2DStatus unbind();
    G2DStatus reset();
    bool      ready() const
    {
        return ready_;
    }

  private:
    SvgaGuest        *guest_{};
    SvgaGuestSurface *constants_{}, *dummy_{};
    bool              ready_{};
};
} // namespace gpu

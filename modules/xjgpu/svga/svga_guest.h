#pragma once

#include "svga_memory.h"
#include "vmware_svga.h"

namespace gpu {
struct SvgaMob
{
    SvgaMemory memory;
    uint32_t   id;
    SvgaMob   *next;
};

struct SvgaGuestSurface
{
    G2DSurfaceDesc    desc;
    SvgaMob          *mob;
    uint32_t          id, view;
    bool              buffer, exposed;
    SvgaGuestSurface *next;
};

// Guest-backed object tables and a native DX context. Every published CPU address
// is private DMA and stays journaled through acknowledgement or quarantine.
class SvgaGuest {
  public:
    G2DStatus initialize(VmwareSvga &device);
    G2DStatus restart(VmwareSvga &device);
    G2DStatus create(const G2DSurfaceDesc &desc, SvgaGuestSurface **surface, bool scanout = false);
    G2DStatus create_constant_buffer(uint32_t bytes, SvgaGuestSurface **surface);
    G2DStatus release(SvgaGuestSurface *surface);
    G2DStatus upload(SvgaGuestSurface *surface, const G2DSurfaceView &view);
    G2DStatus upload_region(SvgaGuestSurface *surface, const G2DSurfaceView &view, const G2DRect &region);
    G2DStatus upload_regions(SvgaGuestSurface *surface, const G2DSurfaceView &view, const G2DRect *regions,
                             uint32_t count);
    G2DStatus download(SvgaGuestSurface *surface, const G2DRect &rect, G2DSurfaceView &view);
    G2DStatus clear(SvgaGuestSurface &surface, G2DColor color);
    G2DStatus copy(SvgaGuestSurface &dst, uint32_t x, uint32_t y, SvgaGuestSurface &src, const G2DRect &rect);
    G2DStatus present(SvgaGuestSurface &surface, const G2DRect *regions = nullptr, uint32_t count = 1);
    G2DStatus stop();
    bool      healthy() const
    {
        return device_ && device_->healthy() && ready_ && !fault_;
    }
    VmwareSvga &device()
    {
        return *device_;
    }
    static uint32_t *clear_words(uint32_t *words, SvgaGuestSurface &dst, G2DColor color);
    static uint32_t *copy_words(uint32_t *words, SvgaGuestSurface &dst, uint32_t x, uint32_t y, SvgaGuestSurface &src,
                                const G2DRect &rect);

  private:
    friend class SvgaDxPixel;
    VmwareSvga       *device_{};
    SvgaMemory        tables_[6]{};
    SvgaMob          *mobs_{}, *context_memory_{}, *render_views_{}, *shader_views_{};
    SvgaGuestSurface *surfaces_{}, *front_{}, *readback_{};
    uint32_t          mob_ids_[16]{}, surface_ids_[16]{};
    bool              published_{}, context_{}, screen_{}, ready_{}, fault_{};
    G2DStatus         create_mob(uint32_t bytes, SvgaMob **mob);
    G2DStatus         destroy_mob(SvgaMob *mob);
    G2DStatus         execute(const uint32_t *words, uint32_t count, bool context = false);
    G2DStatus         retire_host(SvgaGuestSurface *surface);
};
} // namespace gpu

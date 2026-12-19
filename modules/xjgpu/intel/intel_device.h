#pragma once

#include "intel_display.h"
#include "intel_render_ring.h"
#include <graphics/accel2d_damage.h>

namespace gpu {
struct IntelSurface
{
    G2DSurfaceDesc      desc;
    IntelLinearSurface  linear;
    IntelGttAllocation *allocation;
    IntelSurface       *next;
};

// Gen7.5 owner: firmware mode/planes and their GGTT entries are preserved. The
// boot owner must have relinquished GOP, with no concurrent Intel device owner.
// Only an already disabled BCS and an initially invalid private arena qualify.
// It deliberately does not reset an unknown firmware engine to force admission.
class HaswellGpu {
  public:
    // An optional owner-lived transport supports register tracing and independent
    // protocol tests. Production uses the validated UC BAR alias directly.
    G2DStatus       start(const GpuPciDevice &pci, const IntelRegisterIo *transport = nullptr);
    static bool     supports(const GpuPciDevice &pci);
    static uint32_t maximum_render_threads(const GpuPciDevice &pci);
    static bool     supports_surface(const G2DSurfaceDesc &desc);
    G2DStatus       create(const G2DSurfaceDesc &desc, IntelSurface **surface);
    G2DStatus       release(IntelSurface *surface);
    G2DStatus       upload(IntelSurface *surface, const G2DSurfaceView &source);
    G2DStatus       upload_region(IntelSurface *surface, const G2DSurfaceView &source, const G2DRect &rect);
    G2DStatus upload_regions(IntelSurface *surface, const G2DSurfaceView &source, const G2DRect *regions,
                            uint32_t count);
    // Read rect into an equally sized CPU staging view at (0, 0), preserving its padding.
    G2DStatus       download(IntelSurface *surface, const G2DRect &rect, G2DSurfaceView &target);
    // Trusted clipped BLT packets, fully encoded before the single tail write.
    G2DStatus       submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket);
    // Acquire only an inactive direct/GGTT RCS. No unknown firmware context is
    // reset or stolen. Unsupported admission leaves the BLT owner usable.
    G2DStatus       enable_render();
    // Only during admission, once the last RCS fence has retired.
    G2DStatus       disable_render();
    G2DStatus       prepare_compute(uint32_t pages, IntelComputeStorage *storage);
    // The encoder writes a contiguous prefix of the retained compute heap.
    G2DStatus       submit_render(const uint32_t *words, uint32_t count, G2DDriverFence ticket, uint32_t compute_pages);
    bool            render_enabled() const
    {
        return render_enabled_;
    }
    uint32_t render_threads() const
    {
        return maximum_render_threads(pci_);
    }
    G2DStatus poll(G2DDriverFence ticket);
    G2DStatus wait(G2DDriverFence ticket);
    G2DStatus configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical);
    G2DStatus present(IntelSurface *surface, const G2DRect *damage = nullptr, uint32_t count = 1);
    bool      display_configured() const
    {
        return display_.configured();
    }
    bool firmware_output_preserved() const
    {
        return firmware_output_preserved_;
    }
    // Acknowledged stop restored the firmware address/layout. Its old pixels
    // need not have survived a device fault; publish a complete scene first.
    bool firmware_output_restored() const
    {
        return firmware_output_restored_;
    }
    G2DStatus stop();
    bool      healthy() const
    {
        return running_ && !fault_ && arena_.healthy() && ring_.healthy() && (!render_enabled_ || render_.healthy());
    }
    bool owns(const IntelSurface *surface) const;

  private:
    GpuPciDevice        pci_{};
    IntelRegisterIo     io_{};
    volatile uint32_t  *mmio_{};
    IntelGgtt           arena_;
    HaswellBltRing      ring_;
    HaswellRenderRing   render_;
    HaswellBootDisplay  display_;
    volatile uint32_t  *firmware_table_{};
    uint32_t            firmware_table_bytes_{};
    uint64_t            present_sequence_{};
    G2DScanoutDamage    scanout_damage_[2]{};
    IntelGttAllocation *commands_{}, *status_{};
    IntelGttAllocation *render_commands_{}, *render_status_{}, *compute_{};
    IntelSurface       *surfaces_{};
    G2DDriverFence      pending_{};
    uint16_t            pci_command_{};
    bool                acquired_{}, power_{}, running_{}, fault_{}, firmware_output_preserved_{},
        firmware_frame_saved_{}, firmware_output_restored_{};
    bool                render_enabled_{}, pending_render_{};
    uint32_t            read(uint32_t offset) const;
    void                write(uint32_t offset, uint32_t value) const;
    G2DStatus           wait_ack(uint32_t expected);
    G2DStatus           idle();
    G2DStatus           lose(G2DStatus status);
    static G2DStatus    invalidate(void *context);
};
} // namespace gpu

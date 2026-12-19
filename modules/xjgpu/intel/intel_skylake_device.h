#pragma once

#include "intel_gen95.h"

#include "intel_device.h"
#include "intel_skylake_display.h"
#include "intel_skylake_render.h"
#include "intel_skylake_ring.h"

namespace gpu {
struct SkylakeFirmwareRange
{
    uint64_t physical{}, bytes{};
};

// The display worker keeps this read-only Gen9.5 aperture snapshot across GPU
// starts and stops. The register and GGTT aliases are boot-lived.
class SkylakeFirmwareBinding {
  public:
    bool captured() const { return table_ != nullptr; }
    bool current(const GpuPciDevice &pci, const G2DRect *damage) const;

  private:
    friend class SkylakeGpu;
    volatile uint64_t *table_{};
    IntelRegisterIo   registers_{};
    G2DSurfaceDesc    desc_{};
    uint64_t          address_{}, bytes_{};
    // The supported linear surface spans at most 32 MiB, plus its page offset.
    uint64_t          entries_[32U * 1024 * 1024 / 4096 + 1]{};
};

// Independent Gen9 owner for the Skylake-U HD 520 first target (PCI 8086:1916).
// BCS uses independent direct-ring scheduling. RCS uses an original Gen9 logical
// context/Execlists owner, admitted only after a disabled firmware engine and an
// acknowledged Render-only reset. The firmware display remains preserved.
class SkylakeGpu {
  public:
    G2DStatus   start(const GpuPciDevice &pci, const IntelRegisterIo *transport = nullptr, bool gen95 = false,
                      SkylakeFirmwareRange firmware = {});
    static bool supports(const GpuPciDevice &pci);
    bool gen95() const { return gen95_; }
    uint32_t render_threads() const { return gen95_ ? gen95_render_.threads : 168; }
    static bool supports_surface(const G2DSurfaceDesc &desc);
    G2DStatus   create(const G2DSurfaceDesc &desc, IntelSurface **surface);
    G2DStatus   release(IntelSurface *surface);
    G2DStatus   upload(IntelSurface *surface, const G2DSurfaceView &source);
    G2DStatus   upload_region(IntelSurface *surface, const G2DSurfaceView &source, const G2DRect &rect);
    G2DStatus upload_regions(IntelSurface *surface, const G2DSurfaceView &source, const G2DRect *regions,
                            uint32_t count);
    G2DStatus   download(IntelSurface *surface, const G2DRect &rect, G2DSurfaceView &target);
    G2DStatus   configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical);
    void        capture_firmware_binding(SkylakeFirmwareBinding &binding, const G2DSurfaceDesc &desc,
                                          uint64_t aperture_physical, const IntelRegisterIo *transport) const;
    G2DStatus   configure_firmware_copy(const G2DSurfaceDesc &desc, uint64_t aperture_physical);
    bool        firmware_copy_configured() const { return firmware_copy_entries_ != nullptr; }
    // Discard an unpublished binding or one whose BCS writes have retired.
    void        clear_firmware_copy();
    G2DStatus   present_firmware_copy(IntelSurface *surface, const void *framebuffer,
                                      const G2DRect *regions, uint32_t count);
    G2DStatus   present(IntelSurface *surface, const G2DRect *damage = nullptr, uint32_t count = 1);
    bool cursor_available() const { return display_.cursor_available(); }
    G2DStatus update_cursor(const uint32_t *rgba, uint32_t width, uint32_t height, int32_t x, int32_t y, bool visible)
    { return display_.update_cursor(rgba, width, height, x, y, visible); }
    G2DStatus stop_cursor() { return display_.stop_cursor(); }
    G2DStatus   submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket);
    G2DStatus   enable_render();
    // Retire only our acknowledged RCS context. Keep the tested BCS ring,
    // forcewake references, GGTT arena and firmware display owner intact.
    G2DStatus   disable_render();
    G2DStatus   prepare_compute(uint32_t pages, IntelComputeStorage *storage);
    // The address and page count describe the state referenced by this batch.
    // A fence-only submission has no commands or compute state.
    G2DStatus   submit_render(const uint32_t *words, uint32_t count, G2DDriverFence ticket,
                             uint64_t compute_address, uint32_t compute_pages);
    bool        render_enabled() const
    {
        return render_enabled_;
    }
    G2DStatus poll(G2DDriverFence ticket);
    G2DStatus wait(G2DDriverFence ticket);
    G2DStatus stop();
    bool      healthy() const
    {
        return running_ && !fault_ && arena_.healthy() && ring_.healthy() && (!render_enabled_ || render_.healthy());
    }
    bool owns(const IntelSurface *surface) const;
    bool firmware_output_preserved() const
    {
        return firmware_output_preserved_;
    }
    // Address/layout restoration permits a complete CPU redraw after stop;
    // it does not assert that a lost GPU-only frame was copied back.
    bool firmware_output_restored() const
    {
        return firmware_output_restored_;
    }
    bool display_configured() const
    {
        return display_.configured();
    }

  private:
    GpuPciDevice        pci_{};
    IntelRegisterIo     io_{};
    volatile uint32_t  *mmio_{};
    IntelGgtt           arena_;
    IntelGen95Render    gen95_render_{};
    bool                gen95_{};
    SkylakeBltRing      ring_;
    SkylakeRenderQueue  render_;
    SkylakeBootDisplay  display_;
    volatile uint64_t  *firmware_table_{};
    uint32_t            firmware_table_bytes_{};
    IntelLinearSurface  firmware_copy_{};
    uint64_t           *firmware_copy_entries_{};
    IntelGttAllocation *commands_{}, *status_{};
    IntelGttAllocation *render_commands_{}, *render_context_{}, *render_status_{}, *compute_{};
    IntelSurface       *surfaces_{};
    G2DDriverFence      pending_{};
    uint16_t            pci_command_{};
    uint64_t            present_sequence_{};
    bool                output_verified_{};
    // Each private scanout can be two versions old. Retire only the damage
    // copied into a slot after that slot has successfully become visible.
    G2DScanoutDamage    scanout_damage_[2]{};
    bool                flushopt_{};
    bool                acquired_{}, power_{}, render_power_{}, running_{}, fault_{}, firmware_output_preserved_{},
        firmware_frame_saved_{}, firmware_output_restored_{};
    bool                render_enabled_{}, pending_render_{};
    uint32_t            read(uint32_t offset) const;
    void                write(uint32_t offset, uint32_t value) const;
    G2DStatus           wait_ack(uint32_t offset, uint32_t expected);
    bool                awake() const;
    G2DStatus           idle();
    G2DStatus           lose(G2DStatus status);
    G2DStatus           initialize_gen95_arena(SkylakeFirmwareRange firmware, uint32_t &ring_bytes);
    bool                firmware_aperture_current(uint64_t address, uint64_t bytes) const;
    bool                firmware_copy_linear() const;
    bool                firmware_pages_match(uint64_t first_byte, uint64_t last_byte) const;
    uint32_t            verify_scanout_copy(const IntelSurface &surface, const void *output, uint32_t pitch,
                                            bool output_cached, const G2DRect *regions, uint32_t count) const;
    static G2DStatus    invalidate(void *context);
};
} // namespace gpu

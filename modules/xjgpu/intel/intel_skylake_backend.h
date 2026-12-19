#pragma once

#include "intel_skylake_device.h"
#include <graphics/accel2d_display.h>
#include <graphics/frame_timing.h>

namespace gpu {
// Gen9 adapter: fill/direct-copy groups use BCS; alpha and conversion use RCS.
// Verified mixed groups share one core fence and remain native across engine
// transitions. Aliased sources use ordered GPU snapshots. Render and mixed
// capabilities are admitted independently by exact device pixel readback.
class SkylakeBackend {
  public:
    G2DStatus initialize(const GpuPciDevice &pci, const IntelRegisterIo *transport = nullptr, bool gen95 = false,
                         SkylakeFirmwareRange firmware = {});
    G2DStatus install(bool include_display = false);
    G2DStatus configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical);
    void capture_firmware_binding(SkylakeFirmwareBinding &binding, const G2DSurfaceDesc &desc,
                                  uint64_t aperture_physical, const IntelRegisterIo *transport) const
    {
        device_.capture_firmware_binding(binding, desc, aperture_physical, transport);
    }
    G2DStatus install_display();
    // Gen9.5 can present a resident scene to the same boot-lived GOP buffer
    // used by legacy output, without programming the scanout plane.
    // Prepare the mapping before publishing the renderer to the G2D executor.
    G2DStatus configure_firmware_display(const G2DSurfaceView &framebuffer, uint64_t aperture_physical);
    G2DStatus install_firmware_display(const G2DSurfaceView &framebuffer, uint64_t aperture_physical);
    bool firmware_device_copy() const { return device_.firmware_copy_configured(); }
    bool composite_ready() const { return checked_ && render_checked_; }
    bool      cursor_available() const
    {
        return device_.cursor_available();
    }
    G2DStatus update_cursor(const uint32_t *rgba, uint32_t width, uint32_t height, int32_t x, int32_t y, bool visible)
    {
        return device_.update_cursor(rgba, width, height, x, y, visible);
    }
    G2DStatus stop_cursor()
    {
        return device_.stop_cursor();
    }
    bool firmware_output_preserved() const
    {
        return device_.firmware_output_preserved();
    }
    bool firmware_output_restored() const
    {
        return device_.firmware_output_restored();
    }
    G2DStatus stop();
    bool      take_trace(IntelBatchTime &sample)
    {
        return trace_records_.pop(sample);
    }
    uint64_t dropped_traces()
    {
        return trace_records_.take_dropped();
    }

  private:
    static G2DDisplayRegionOps display_ops();
    SkylakeGpu     device_;
    G2DSurfaceView firmware_output_{};
    G2DStatus      present_firmware(IntelSurface *surface, const G2DRect *regions, uint32_t count);
    IntelSurface  *scratch_[2]{};
    IntelSurface  *render_test_[2]{};
    G2DDriverFence pending_{};
    // One core fence may contain ordered BCS/RCS groups. All words and RCS
    // state are prepared before the first publication; CPU checkpoints belong
    // to the whole frame, never to an engine transition.
    struct PreparedGroup
    {
        uint32_t *words;
        uint32_t  count, operations;
        bool      render;
        uint64_t  pixels{};
        uint64_t  compute_address{};
        uint32_t  compute_pages{};
    };
    PreparedGroup             groups_[G2D_MAX_COMMANDS]{};
    G2DDriverFence            group_ticket_{}, completed_{};
    uint64_t                  group_sequence_{};
    uint32_t                  group_count_{}, group_next_{};
    G2DStatus                 group_error_{G2D_OK};
    bool                      mixed_checked_{};
    bool                      group_fast_poll_{};
    bool                      legacy_observation_{};
    static constexpr uint64_t kFastPollNs          = 200000;
    static constexpr uint32_t kFastPollProbes      = 64;
    static constexpr uint32_t kFastPollTransitions = 4;
    bool                      checked_{};
    bool                      render_checked_{};
    bool                      peek_mask_checked_{};
    bool                      trace_pending_{};
    uint64_t                  trace_count_{}, trace_began_{}, trace_accepted_{}, trace_first_poll_{};
    uint32_t                  trace_operations_{}, trace_words_{}, trace_polls_{};
    uint64_t                  trace_core_sequence_{}, trace_pixels_{};
    uint32_t                  trace_group_{}, trace_groups_{};
    IntelBatchTimes           trace_records_{};
    bool                      sample_render_batch()
    {
        // Skip startup probes. Ordinary desktop work and GFXPERF share the
        // same sparse in-memory sampling; only the display worker drains it.
        return checked_ && !(trace_count_++ & 7U);
    }
    G2DStatus                 self_test(uint64_t generation = ~uint64_t(75));
    G2DStatus                 disable_render();
    G2DStatus                 render_probe(bool &pixel_mismatch, uint64_t generation);
    G2DStatus                 render_self_test(bool &pixel_mismatch, uint64_t generation = ~uint64_t(81));
    G2DStatus                 scratch(uint32_t format, uint32_t width, uint32_t height);
    G2DStatus                 encode(const G2DDriverOperation *, uint32_t, G2DDriverFence);
    G2DStatus        encode_blt(const G2DDriverOperation *, uint32_t, G2DDriverFence, PreparedGroup        * = nullptr);
    G2DStatus        encode_compute(const G2DDriverOperation *, uint32_t, G2DDriverFence, PreparedGroup        * = nullptr,
                                    const IntelComputeStorage        * = nullptr);
    G2DStatus        encode_mixed(const G2DDriverOperation *, uint32_t, G2DDriverFence);
    G2DStatus        submit_group();
    G2DStatus        poll_device(G2DDriverFence);
    G2DStatus        mixed_self_test(bool &pixel_mismatch);
    void             clear_groups();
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

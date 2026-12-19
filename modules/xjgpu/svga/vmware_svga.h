#pragma once

#include "svga_fifo.h"
#include <graphics/accel2d_driver.h>
#include <graphics/gpu_platform.h>

namespace gpu {
struct DisplayPatch;

struct SvgaSurface
{
    G2DSurfaceDesc desc;
    uint32_t       id;
    SvgaSurface   *next;
};

// Original SVGA II protocol implementation. Legacy SVGA3D resources are a bring-up
// path; modern DX/MOB support is separate. No Linux driver implementation is used.
class VmwareSvga {
  public:
    G2DStatus start(const GpuPciDevice &pci, uint32_t width, uint32_t height);
    // Rebind this stopped owner only after the current owner has disabled the
    // same PCI device. This does not reset a live device or retire old handles.
    G2DStatus restart();
    G2DStatus create(const G2DSurfaceDesc &desc, SvgaSurface **surface);
    G2DStatus release(SvgaSurface *surface);
    G2DStatus upload(SvgaSurface *surface, const G2DSurfaceView &source);
    G2DStatus download(SvgaSurface *surface, const G2DRect &rect, G2DSurfaceView &target);
    G2DStatus submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket);
    G2DStatus poll(G2DDriverFence ticket);
    G2DStatus execute(const uint32_t *words, uint32_t count);
    // Native command-buffer queue for DX work. Streams are copied to private DMA;
    // completion requires both command-buffer acceptance and the GPU fence.
    G2DStatus start_command_queue();
    // render_only explicitly promises that this stream changes no resource
    // lifetime/object-table bindings and can be discarded without a resource journal.
    G2DStatus submit_context(const uint32_t *words, uint32_t count, uint32_t context, G2DDriverFence ticket,
                             bool render_only = false);
    G2DStatus execute_context(const uint32_t *words, uint32_t count, uint32_t context = uint32_t(-1));
    // Observe an accepted native batch during quiesce after the upper layer
    // stopped polling. An asynchronous parser error can be retired only through
    // an independent native recovery fence. Ambiguous synchronous resource
    // commands remain quarantined. BUSY always retains the old batch ownership.
    G2DStatus quiesce_pending();
    uint32_t  device_capability(uint32_t index) const;
    G2DStatus present(SvgaSurface *surface);
    G2DStatus present_cpu(const G2DSurfaceView &source, const G2DRect *damage = nullptr,
                          const DisplayPatch *patch = nullptr);
    G2DStatus copy_primary(const G2DRect &source, uint32_t x, uint32_t y);
    G2DStatus read_primary(const G2DRect &rect, G2DSurfaceView &target);
    G2DStatus stop();
    bool      has_3d() const
    {
        return healthy_ && three_dimensional_;
    }
    bool healthy() const
    {
        return healthy_;
    }
    uint32_t capabilities() const
    {
        return capabilities_;
    }
    uint32_t fifo_capabilities() const
    {
        return fifo_.capabilities();
    }
    uint32_t width() const
    {
        return width_;
    }
    uint32_t height() const
    {
        return height_;
    }
    uint64_t staging_bytes() const
    {
        return staging_bytes_;
    }
    bool stopped() const
    {
        return stopped_;
    }

    // Helpers append whole SVGA3D packets to a caller-owned native batch.
    static uint32_t *clear_words(uint32_t *words, SvgaSurface &dst, const G2DRect &rect, G2DColor color);
    static uint32_t *copy_words(uint32_t *words, SvgaSurface &dst, uint32_t dx, uint32_t dy, SvgaSurface &src,
                                const G2DRect &rect);

  private:
    SvgaFifo           fifo_;
    SvgaSurface       *surfaces_{};
    volatile uint8_t  *vram_{};
    volatile uint32_t *fifo_mapping_{};
    uint32_t           mapped_fifo_bytes_{}, mapped_vram_bytes_{};
    uint32_t           capabilities_{}, width_{}, height_{}, pitch_{}, framebuffer_offset_{}, vram_bytes_{};
    uint32_t           staging_offset_{}, staging_bytes_{}, next_surface_{}, next_fence_{}, pending_fence_{};
    uint32_t          *cpu_shadow_{};
    uint64_t           cpu_shadow_bytes_{};
    uint16_t           io_base_{};
    G2DDriverFence     pending_ticket_{};
    GpuPciDevice       pci_{};
    uint32_t           bound_bars_[6]{};
    GpuDmaBuffer       device_commands_{}, native_commands_{}, recovery_commands_{};
    uint64_t           command_id_{};
    uint64_t           submitted_id_{}, recovery_id_{}, recovery_started_ns_{};
    uint32_t           submitted_bytes_{}, recovery_fence_{};
    bool               native_started_{}, native_pending_{}, native_fault_{}, native_async_{};
    bool               device_pending_{}, recovery_started_{}, recovery_failed_{};
    bool               bound_{}, stopped_{}, cpu_shadow_valid_{};
    bool               healthy_{}, three_dimensional_{}, started_{}, context_{};
    uint32_t           read(uint32_t index) const;
    void               write(uint32_t index, uint32_t value) const;
    G2DStatus          enqueue(const uint32_t *words, uint32_t count);
    G2DStatus          wait_idle();
    G2DStatus          transfer(SvgaSurface &surface, const G2DRect &rect, bool to_host);
    G2DStatus          device_command(uint32_t enable);
    G2DStatus          stop_command_queue();
    G2DStatus          poll_context(G2DDriverFence ticket);
    G2DStatus          recover_pending();
};
} // namespace gpu

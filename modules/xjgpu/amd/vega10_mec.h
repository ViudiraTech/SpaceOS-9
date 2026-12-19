#pragma once

#include "../nvidia/compute_pixels.h"
#include "vega10_psp.h"

namespace gpu::amd {
// Native shaders on both vendors use the same byte-exact pixel math and arguments.
using VegaPixels = gpu::nvidia::PixelDispatch;
struct VegaScanout;
struct VegaOutputBuffer;

inline constexpr uint32_t kVegaMecBatch          = 128;
inline constexpr uint32_t kVegaMecRingBytes      = 64U * 1024U;
inline constexpr uint32_t kVegaMecStorageBytes   = kVegaMecRingBytes + 6U * 4096U;
inline constexpr uint32_t kVegaMecDoorbellOffset = 24; // MEC_RING0, 64-bit index 3

struct VegaMecDoorbell
{
    void *context;
    void (*ring)(void *context, uint64_t write_pointer);
};

class VegaMec {
  public:
    static VegaStatus available(const VegaIo &io);
    VegaStatus        start(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram storage, VegaVram pixels, VegaPsp &psp,
                            const VegaFirmwareLayout &mec, VegaPayload rlc);
    VegaStatus        restart();
    G2DStatus         submit(const VegaPixels *jobs, uint32_t count);
    G2DStatus         submit_scanout(const VegaPixels *copies, uint32_t count, const VegaScanout &output);
    G2DStatus         submit_display_copy(const VegaPixels *copies, uint32_t count, const VegaOutputBuffer &output);
    G2DStatus         poll();
    G2DStatus         wait();
    VegaStatus        park();
    bool              published() const
    {
        return configured_;
    }

  private:
    struct Controls
    {
        uint32_t mec, rlc, rlc_clock, aperture, first, last, poll, status;
    };

    VegaStatus      prepare(VegaIo io, VegaMecDoorbell doorbell, VegaVram storage, VegaVram pixels);
    VegaStatus      activate();
    G2DStatus       submit_to(const VegaPixels *jobs, uint32_t count, const VegaOutputBuffer *output);
    bool            valid(const VegaPixels &job, const VegaOutputBuffer *output) const;
    void            put(uint32_t word);
    void            sh_registers(uint32_t first, const uint32_t *values, uint32_t count);
    void            acquire_cache();
    void            release_cache();
    void            wait_packet();
    VegaIo          io_{};
    VegaMecDoorbell doorbell_{};
    Controls        saved_{};
    VegaVram        storage_{}, pixels_{}, ring_{}, code_{}, arguments_{}, pointers_{};
    uint64_t        produced_{}, mqd_address_{};
    uint32_t        fence_{};
    bool            firmware_loaded_{}, configured_{}, hqd_written_{}, active_{}, pending_{};
};
} // namespace gpu::amd

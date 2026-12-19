#pragma once

#include "vega10_firmware.h"
#include "vega_io.h"

namespace gpu::amd {
inline constexpr uint32_t kVegaTmrBytes = 4U << 20;
inline constexpr uint32_t kVegaPspBytes = kVegaTmrBytes + (1U << 20) + 3U * 4096U;

class VegaPsp {
  public:
    VegaStatus start(const VegaIo &io, VegaVram memory, uint64_t physical, const VegaFirmwareLayout &firmware);
    VegaStatus load_sdma(unsigned instance, VegaPayload firmware);
    VegaStatus load_mec(const VegaFirmwareLayout &firmware);
    VegaStatus load_rlc(VegaPayload firmware);
    VegaStatus park();
    bool       firmware_retained() const;
    // The TMR and buffers visible to PSP remain reserved even if the
    // caller parks its command queue after loading a microcode image.
    bool       published() const
    {
        return published_;
    }

  private:
    VegaStatus boot_image(VegaPayload image, bool secure_os);
    VegaStatus command(const char *stage, uint32_t opcode, const uint32_t (&args)[6]);
    VegaStatus load_engine(const char *stage, uint32_t type, VegaPayload firmware);
    VegaIo     io_{};
    VegaVram   tmr_{}, upload_{}, ring_{}, packet_{}, fence_{};
    uint32_t   write_pointer_{}, sequence_{}, parked_alive_{};
    bool       published_{}, active_{}, outstanding_{}, tmr_ready_{};
};
} // namespace gpu::amd

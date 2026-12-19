#pragma once

#include "vega10_mec.h"

namespace gpu::amd {
struct VegaComputeTest
{
    VegaStatus result;
    VegaStatus mec_park{}, psp_park{};
    uint32_t   completed_batches{}, verified_words{};
    bool       reserved{};
};

VegaComputeTest verify_vega_compute(VegaMec &queue, VegaVram pixels);
VegaComputeTest start_vega_compute(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram workspace, VegaVram pixels,
                                   uint64_t physical, const VegaFirmwareLayout &boot, const VegaFirmwareLayout &mec,
                                   VegaPayload rlc, VegaPsp &psp, VegaMec &queue);
VegaComputeTest test_vega_compute(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram workspace, uint64_t physical,
                                  const VegaFirmwareLayout &boot, const VegaFirmwareLayout &mec, VegaPayload rlc);
} // namespace gpu::amd

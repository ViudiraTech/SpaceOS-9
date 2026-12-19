#pragma once

#include "vega10_firmware.h"
#include "vega_io.h"

namespace gpu::amd {
struct VegaCopyTest
{
    VegaStatus result;
    VegaStatus sdma_park{}, psp_park{};
    uint32_t   completed_batches{}, verified_words{};
    bool       reserved{};
};

VegaCopyTest test_vega_copy(const VegaIo &io, VegaVram workspace, uint64_t physical, const VegaFirmwareLayout &psp,
                            const VegaFirmwareLayout (&sdma)[2]);
} // namespace gpu::amd

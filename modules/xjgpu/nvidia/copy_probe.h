#pragma once

#include "copy_channel.h"

namespace gpu::nvidia {
struct CopyProbeResult
{
    BootResult result{"copy-setup", G2D_INVALID};
    uint32_t engine{}, runlist{}, submissions{}, verified_words{};
};

// The boot worker owns the channel and its mappings throughout the test.
CopyProbeResult verify_copy(CopyChannel &channel);
CopyProbeResult test_copy(const BootRegisters &registers, GspSession &session);
} // namespace gpu::nvidia

#pragma once

#include "copy_channel.h"
#include "gr_channel.h"

namespace gpu::nvidia {
BootResult prepare_gr_video(CopyChannel &copy, const GrContextLayout &layout, GspArchitecture architecture);
BootResult verify_gr(CopyChannel &copy, GrChannel &gr);
} // namespace gpu::nvidia

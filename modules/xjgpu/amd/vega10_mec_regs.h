#pragma once

#include <stdint.h>

namespace gpu::amd::vega10 {
// Vega10 GC and NBIO DWORD offsets. The HQD registers are banked by GRBM_GFX_CNTL.
inline constexpr uint32_t kGcStatus = 0x2004, kQueueSelector = 0x2022, kMecControl = 0x208d;
inline constexpr uint32_t kMec1Halt = 0x40000000, kMec2Halt = 0x10000000, kGcBusy = 0x80000000;
inline constexpr uint32_t kRlcControl = 0xec00, kRlcClockGating = 0xec49, kRlcSchedulers = 0xecaa;
inline constexpr uint32_t kDoorbellAperture = 0xde0, kDoorbellRangeFirst = 0x305c, kDoorbellRangeLast = 0x305d;
inline constexpr uint32_t kPointerPoll = 0x3083, kQueueStatus = 0x30b8;
inline constexpr uint32_t kMqdLow = 0x3245, kMqdHigh = 0x3246, kMqdCtrl = 0x3267;
inline constexpr uint32_t kHqdActive = 0x3247, kHqdVmid = 0x3248, kHqdPersistent = 0x3249, kHqdQuantum = 0x324c;
inline constexpr uint32_t kHqdBaseLow = 0x324d, kHqdBaseHigh = 0x324e, kHqdReadPointer = 0x324f;
inline constexpr uint32_t kHqdReportLow = 0x3250, kHqdReportHigh = 0x3251;
inline constexpr uint32_t kHqdPollLow = 0x3252, kHqdPollHigh = 0x3253, kHqdDoorbell = 0x3254;
inline constexpr uint32_t kHqdControl = 0x3256, kHqdIbControl = 0x325a, kHqdDequeue = 0x325d;
inline constexpr uint32_t kHqdEopLow = 0x326a, kHqdEopHigh = 0x326b, kHqdEopControl = 0x326c, kHqdEopRead = 0x326d;
inline constexpr uint32_t kHqdWriteLow = 0x327b, kHqdWriteHigh = 0x327c;
} // namespace gpu::amd::vega10

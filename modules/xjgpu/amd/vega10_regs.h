#pragma once

#include <stdint.h>

namespace gpu::amd::vega10 {
// SOC15 register offsets are DWORD indices. The PSP 3.1 and SDMA 4.0
// instance bases here apply to Vega10.
inline constexpr uint32_t kPsp            = 0x16000;
inline constexpr uint32_t kPspBootCommand = kPsp + 0x63, kPspBootAddress = kPsp + 0x64;
inline constexpr uint32_t kPspControl = kPsp + 0x80, kPspWritePtr = kPsp + 0x83;
inline constexpr uint32_t kPspRingLow = kPsp + 0x85, kPspRingHigh = kPsp + 0x86;
inline constexpr uint32_t kPspRingSize = kPsp + 0x87, kPspAlive = kPsp + 0x91;

inline constexpr uint32_t kSdmaBase[]  = {0x1260, 0x1460};
inline constexpr uint32_t kSdmaControl = 0x1c, kSdmaStatus = 0x25, kSdmaHalt = 0x2a;
inline constexpr uint32_t kRingControl = 0x80, kRingBase = 0x81, kRingBaseHigh = 0x82;
inline constexpr uint32_t kRingReadPtr = 0x83, kRingReadPtrHigh = 0x84;
inline constexpr uint32_t kRingWritePtr = 0x85, kRingWritePtrHigh = 0x86;
inline constexpr uint32_t kRingPollControl = 0x87, kIndirectControl = 0x8a, kDoorbell = 0x92;
inline constexpr uint32_t kMinorPtrUpdate  = 0xb5;
inline constexpr uint32_t kPageRingControl = 0xe0, kRlc0RingControl = 0x140, kRlc1RingControl = 0x1a0;
inline constexpr uint32_t kRingEnable = 1U, kEngineHalt = 1U, kIdleAndEmpty = 7U;
inline constexpr uint32_t kL1Enable = 1U << 1, kDoorbellEnable = 1U << 28;

inline constexpr uint32_t kMemsize            = 0xd20 + 0xc3;
inline constexpr uint32_t kFramebufferAccess  = 0xd20 + 0xff;
inline constexpr uint32_t kHdpMemoryFlush     = 0xd20 + 0xf7;
inline constexpr uint32_t kHdpCacheInvalidate = 0xf20 + 0xd1;
inline constexpr uint32_t kHdpBase = 0xf20 + 0x40, kHdpBaseHigh = 0xf20 + 0x42;
inline constexpr uint32_t kMcVramStart = 0x1a000 + 0x82c, kMcVramLast = 0x1a000 + 0x82d;
inline constexpr uint32_t kGfxVramBase = 0x2000 + 0x980, kGfxVramPhysical = 0x2000 + 0x96b;
inline constexpr uint32_t kMmVm0Control = 0x1a000 + 0x6c0, kGfxVm0Control = 0x2000 + 0x880;
inline constexpr uint32_t kMmVm0First = 0x1a000 + 0x74b, kMmVm0Last = 0x1a000 + 0x76b;
inline constexpr uint32_t kGfxVm0First = 0x2000 + 0x90b, kGfxVm0Last = 0x2000 + 0x92b;
inline constexpr uint32_t kRomIndex = 0x16800 + 0x28, kRomData = 0x16800 + 0x29;
inline constexpr uint32_t kGopPlane = 0x34c0 + 0x55a, kGopPlaneStride = 0x200;
inline constexpr uint32_t kPlaneControl = 1, kPlaneSwap = 3, kPlanePrimary = 4, kPlaneSecondary = 5, kPlanePitch = 6;
inline constexpr uint32_t kPlanePrimaryHigh = 7, kPlaneSecondaryHigh = 8;
inline constexpr uint32_t kPlaneOffsetX = 9, kPlaneOffsetY = 10, kPlaneXStart = 11, kPlaneYStart = 12;
inline constexpr uint32_t kPlaneXEnd = 13, kPlaneYEnd = 14;
inline constexpr uint32_t kPlaneUpdate = 0x10, kPlaneInUse = 0x12, kPlaneInUseHigh = 0x17;
inline constexpr uint32_t kPlaneCursorControl = 0x4f, kPlaneCursorAddress = 0x50, kPlaneCursorAddressHigh = 0x52;
inline constexpr uint32_t kPlaneRotation = 0x84, kPlaneCrtcControl = 0x195, kPlaneStereo = 0x1a7;
inline constexpr uint32_t kMaximumRegister = kMcVramLast;
} // namespace gpu::amd::vega10

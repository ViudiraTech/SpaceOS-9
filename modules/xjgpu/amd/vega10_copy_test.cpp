#include "vega10_copy_test.h"

#include "vega10_memory.h"
#include "vega10_psp.h"
#include "vega10_sdma.h"

namespace gpu::amd {
namespace {
using Transfer                     = VegaSdmaTransfer;
constexpr uint64_t kSdmaRingOffset = 6U << 20;
constexpr uint64_t kSurfaceBytes   = 4096;
constexpr uint32_t kPitch = 64, kRows = 16, kWords = kPitch * kRows;
constexpr uint32_t kTargetSeed = 0x379ca8e1U, kReadbackSeed = 0x1a36d573U;
constexpr uint32_t kFirstColor = 0xcc81a32bU, kSecondColor = 0x24bd69f3U;
static_assert(kWords * sizeof(uint32_t) == kSurfaceBytes);
static_assert(kVegaPspBytes <= kSdmaRingOffset);
static_assert(kSdmaRingOffset + kVegaSdmaRingBytes + 4096 + 3 * kSurfaceBytes <= kVegaWorkspaceBytes);

uint32_t pattern(uint32_t index)
{
    return 0xb158bc77U ^ (index * 0x01220543U);
}

bool submit(VegaSdma &queue, const Transfer *batch, uint32_t count, VegaCopyTest &probe)
{
    G2DStatus status = queue.submit(batch, count);
    if (status == G2D_PENDING) status = queue.wait();
    if (status != G2D_OK)
    {
        probe.result = {"sdma-batch", status, probe.completed_batches + 1};
        return false;
    }
    ++probe.completed_batches;
    return true;
}

void check_pixels(VegaSdma &queue, VegaVram source, VegaVram target, VegaVram readback, VegaCopyTest &probe)
{
    for (uint32_t i = 0; i < kWords; ++i)
    {
        source.words[i]   = pattern(i);
        target.words[i]   = kTargetSeed;
        readback.words[i] = kReadbackSeed;
    }

    Transfer first[17];
    unsigned count = 0;
    for (uint32_t y = 2; y < 8; ++y)
        first[count++] = {Transfer::Kind::Fill, target.address + 4 * (kPitch * y + 4), 0, 17 * 4, kFirstColor};
    for (uint32_t y = 6; y < 12; ++y)
        first[count++] = {Transfer::Kind::Copy, target.address + 4 * (kPitch * y + 26),
                          source.address + 4 * (kPitch * (y - 3) + 7), 15 * 4, 0};
    for (uint32_t y = 9; y < 14; ++y)
        first[count++] = {Transfer::Kind::Fill, target.address + 4 * (kPitch * y + 2), 0, 21 * 4, kSecondColor};
    if (!submit(queue, first, count, probe)) return;

    const Transfer read{Transfer::Kind::Copy, readback.address, target.address, uint32_t(readback.bytes), 0};
    if (!submit(queue, &read, 1, probe)) return;
    for (uint32_t i = 0; i < kWords; ++i)
    {
        const uint32_t y = i / kPitch, x = i % kPitch;
        uint32_t       expected = kTargetSeed;
        if (y >= 2 && y < 8 && x >= 4 && x < 21) expected = kFirstColor;
        if (y >= 6 && y < 12 && x >= 26 && x < 41) expected = pattern(kPitch * (y - 3) + x - 26 + 7);
        if (y >= 9 && y < 14 && x >= 2 && x < 23) expected = kSecondColor;
        if (readback.words[i] != expected || target.words[i] != expected || source.words[i] != pattern(i))
        {
            probe.result = {"sdma-readback", G2D_DEVICE_LOST, i};
            return;
        }
        ++probe.verified_words;
    }
    probe.result = {"sdma-readback", G2D_OK, probe.verified_words};
}
} // namespace

VegaCopyTest test_vega_copy(const VegaIo &io, VegaVram workspace, uint64_t physical, const VegaFirmwareLayout &boot,
                            const VegaFirmwareLayout (&images)[2])
{
    VegaCopyTest test{
        {"sdma-workspace", G2D_INVALID}
    };
    if (!workspace.valid(kVegaTmrBytes) || workspace.bytes != kVegaWorkspaceBytes) return test;
    for (unsigned i = 0; i < 2; ++i)
    {
        test.result = VegaSdma::available(io, i);
        if (test.result.status != G2D_OK) return test;
    }

    VegaPsp psp;
    test.result   = psp.start(io, workspace.slice(0, kVegaPspBytes), physical, boot);
    test.reserved = psp.published();
    VegaSdma queue;
    if (test.result.status == G2D_OK)
    {
        test.result = psp.load_sdma(0, images[0].image);
        if (test.result.status == G2D_OK) test.result = psp.load_sdma(1, images[1].image);
        if (test.result.status == G2D_OK)
        {
            const auto ring   = workspace.slice(kSdmaRingOffset, kVegaSdmaRingBytes);
            const auto fence  = workspace.slice(kSdmaRingOffset + kVegaSdmaRingBytes, 4096);
            const auto pixels = workspace.slice(kSdmaRingOffset + kVegaSdmaRingBytes + 4096, 3 * kSurfaceBytes);
            test.result       = queue.start(io, 0, ring, fence, pixels);
            if (test.result.status == G2D_OK)
                check_pixels(queue, pixels.slice(0, kSurfaceBytes), pixels.slice(kSurfaceBytes, kSurfaceBytes),
                             pixels.slice(2 * kSurfaceBytes, kSurfaceBytes), test);
        }
    }
    if (queue.published()) test.sdma_park = queue.park();
    if (psp.published() && (!test.sdma_park.stage || test.sdma_park.status == G2D_OK)) test.psp_park = psp.park();
    return test;
}
} // namespace gpu::amd

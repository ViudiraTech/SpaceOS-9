#include "vega10_compute_test.h"

#include "vega10_memory.h"

namespace gpu::amd {
namespace {
constexpr uint64_t kMecOffset = 7U << 20;
constexpr uint32_t kWidth = 53, kPitch = 256, kRows = 16, kBytes = kPitch * kRows, kWords = kBytes / 4;
static_assert(kMecOffset + kVegaMecStorageBytes + 2 * kBytes <= kVegaWorkspaceBytes);
static_assert(kVegaPspBytes < kMecOffset);

uint32_t pattern(uint32_t index, uint32_t seed)
{
    constexpr uint32_t alpha[] = {0, 1, 23, 63, 95, 127, 128, 174, 219, 254, 255};
    return (alpha[(index + index / 64 + seed) % 11] << 24) | ((index * 31577U + seed * 137956U) & 0xffffffU);
}

VegaStatus check_batch(VegaMec &queue, VegaVram source, VegaVram target, uint32_t seed, uint32_t format)
{
    uint32_t source_data[kWords], expected[kWords];
    for (uint32_t i = 0; i < kWords; ++i)
    {
        source.words[i] = source_data[i] = pattern(i, seed);
        target.words[i] = expected[i] = pattern(i, seed + 17);
    }
    const G2DSurfaceDesc src_desc{kWidth, kRows, kPitch, G2D_BGRA8888, G2D_ALPHA_STRAIGHT};
    const G2DSurfaceDesc dst_desc{kWidth, kRows, kPitch, format, G2D_ALPHA_STRAIGHT};
    G2DSurfaceView       src{}, dst{};
    if (g2d_surface_wrap(&src, &src_desc, source_data, kBytes, G2D_ACCESS_READ) != G2D_OK ||
        g2d_surface_wrap(&dst, &dst_desc, expected, kBytes, G2D_ACCESS_READ_WRITE) != G2D_OK)
        return {"mec-probe-views", G2D_INVALID};

    // Reuse the same target pixels several times in one batch. In particular
    // Peek resolve must consume alpha markers written by the prior draw.
    VegaPixels         jobs[11]{};
    const G2DOperation fill{
        G2D_OP_FILL, 0, &dst, nullptr, {4,  2,   39,  12 },
            0, 0, {39, 102, 224, 118},
            0
    };
    if (g2d_execute(&fill) != G2D_OK) return {"mec-expected-fill", G2D_INVALID};
    const uint32_t packed = format == G2D_RGBA8888 ? 0x76e06627 : 0x762766e0;
    jobs[0]               = {0, target.address + 2 * kPitch + 16, 0, kPitch, 39, 12, G2D_OP_FILL, 0, 0, 0, packed, 0};
    for (unsigned i = 0; i < 10; ++i)
    {
        const bool         blit      = i < 4;
        const uint32_t     rule      = blit ? i : i - 4;
        const uint32_t     operation = blit ? G2D_OP_BLIT : G2D_OP_COMPOSITE;
        const uint32_t     x         = blit ? 5 + 2 * i : 10;
        const uint32_t     y         = blit ? 3 + i : 5;
        const uint32_t     width     = blit ? 29 : 27;
        const uint32_t     height    = blit ? 7 : 8;
        const G2DOperation cpu{
            operation, rule, &dst, &src, {int32_t(1 + i % 3), 2, width, height},
                int32_t(x), int32_t(y), {},
                127
        };
        if (g2d_execute(&cpu) != G2D_OK) return {"mec-expected-pixel", G2D_INVALID, i};
        jobs[i + 1] = {source.address + 2 * kPitch + 4 * (1 + i % 3),
                       target.address + kPitch * y + 4 * x,
                       kPitch,
                       kPitch,
                       width,
                       height,
                       operation,
                       rule,
                       127,
                       format != G2D_BGRA8888,
                       0,
                       0};
    }
    auto status = queue.submit(jobs, sizeof(jobs) / sizeof(jobs[0]));
    if (status == G2D_PENDING) status = queue.wait();
    if (status != G2D_OK) return {"mec-batch", status};
    for (uint32_t i = 0; i < kWords; ++i)
        if (target.words[i] != expected[i] || source.words[i] != source_data[i])
            return {"mec-pixel-mismatch", G2D_DEVICE_LOST, i};
    return {"mec-readback", G2D_OK, kWords};
}
} // namespace

VegaComputeTest verify_vega_compute(VegaMec &queue, VegaVram pixels)
{
    VegaComputeTest test{{"mec-probe-memory", G2D_INVALID}};
    if (!pixels.valid(4) || pixels.bytes < 2 * kBytes) return test;
    const auto source = pixels.slice(0, kBytes);
    const auto target = pixels.slice(kBytes, kBytes);
    constexpr uint32_t formats[]{G2D_RGBA8888, G2D_BGRA8888};
    for (const uint32_t format : formats)
    {
        test.result = check_batch(queue, source, target, 101 + test.completed_batches * 43, format);
        if (test.result.status != G2D_OK) return test;
        ++test.completed_batches;
        test.verified_words += test.result.detail;
    }
    test.result.detail = test.verified_words;
    return test;
}

VegaComputeTest start_vega_compute(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram workspace, VegaVram pixels,
                                   uint64_t physical, const VegaFirmwareLayout &boot, const VegaFirmwareLayout &mec,
                                   VegaPayload rlc, VegaPsp &psp, VegaMec &queue)
{
    VegaComputeTest test{
        {"mec-workspace", G2D_INVALID}
    };
    if (!workspace.valid(kVegaTmrBytes) || workspace.bytes != kVegaWorkspaceBytes || !pixels.valid(4) ||
        pixels.bytes < 2 * kBytes || !doorbell.ring || !doorbell.context)
        return test;
    test.result = VegaMec::available(io);
    if (test.result.status != G2D_OK) return test;
    test.result   = psp.start(io, workspace.slice(0, kVegaPspBytes), physical, boot);
    test.reserved = psp.published();
    if (test.result.status != G2D_OK) return test;
    test.result = queue.start(io, doorbell, workspace.slice(kMecOffset, kVegaMecStorageBytes), pixels, psp, mec, rlc);
    if (test.result.status != G2D_OK) return test;
    test          = verify_vega_compute(queue, pixels);
    test.reserved = psp.published();
    return test;
}

VegaComputeTest test_vega_compute(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram workspace, uint64_t physical,
                                  const VegaFirmwareLayout &boot, const VegaFirmwareLayout &mec, VegaPayload rlc)
{
    VegaPsp    psp;
    VegaMec    queue;
    const auto pixels = workspace.slice(kMecOffset + kVegaMecStorageBytes, 2 * kBytes);
    auto       test   = start_vega_compute(io, doorbell, workspace, pixels, physical, boot, mec, rlc, psp, queue);
    if (queue.published()) test.mec_park = queue.park();
    if (psp.published() && (!test.mec_park.stage || test.mec_park.status == G2D_OK)) test.psp_park = psp.park();
    return test;
}
} // namespace gpu::amd

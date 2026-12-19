#include "gr_probe.h"

namespace gpu::nvidia {
namespace {
constexpr uint32_t kWidth = 53, kHeight = 16, kPitch = 256, kWords = kPageBytes / 4;
static_assert(kPitch * kHeight == kPageBytes && 4 * kPageBytes <= kCopyStagingBytes);

CopyPixels frame(uint64_t address)
{
    return {address, kPageBytes, kPitch};
}

uint32_t sample(uint32_t i, uint32_t salt)
{
    constexpr uint32_t alpha[] = {0, 1, 23, 63, 127, 128, 173, 219, 254, 255};
    return (alpha[(i + i / 64 + salt) % 10] << 24) | ((i * 38107U + salt * 152389U) & 0xffffff);
}

BootResult check_pixels(CopyChannel &copy, GrChannel &gr, uint32_t source_format, uint32_t target_format, uint32_t salt)
{
    auto *source = reinterpret_cast<uint32_t *>(copy.staging());
    auto *target = source + kWords;
    auto *expected = target + kWords;
    auto *observed = expected + kWords;
    for (uint32_t i = 0; i < kWords; ++i)
    {
        source[i] = sample(i, salt);
        target[i] = expected[i] = sample(i, salt + 17);
        observed[i] = 0xdeadc0de;
    }

    G2DSurfaceView src{}, dst{};
    const G2DSurfaceDesc src_desc{kWidth, kHeight, kPitch, source_format, G2D_ALPHA_STRAIGHT};
    const G2DSurfaceDesc dst_desc{kWidth, kHeight, kPitch, target_format, G2D_ALPHA_STRAIGHT};
    if (g2d_surface_wrap(&src, &src_desc, source, kPageBytes, G2D_ACCESS_READ) != G2D_OK ||
        g2d_surface_wrap(&dst, &dst_desc, expected, kPageBytes, G2D_ACCESS_READ_WRITE) != G2D_OK)
        return {"gr-probe-views", G2D_INVALID};

    auto seed = copy.begin_batch();
    if (seed.blit(frame(copy.staging_va()), frame(kCopyVideoVa), kPitch / 4, kHeight) != G2D_OK ||
        seed.blit(frame(copy.staging_va() + kPageBytes), frame(kCopyVideoVa + kPageBytes), kPitch / 4, kHeight) != G2D_OK)
        return {"gr-seed-encode", G2D_INVALID};
    BootResult result = copy.submit_and_wait(seed);
    if (result.status != G2D_OK) return result;

    constexpr uint64_t gr_source = kGrVideoVa, gr_target = kGrVideoVa + kPageBytes;
    PixelDispatch jobs[11]{};
    constexpr G2DColor clear{87, 100, 219, 129};
    const G2DOperation fill{G2D_OP_FILL, 0, &dst, nullptr, {4, 1, 33, 9}, 0, 0, clear, 0};
    if (g2d_execute(&fill) != G2D_OK) return {"gr-expected-fill", G2D_INVALID};
    const uint32_t packed = target_format == G2D_RGBA8888 ? 0x81db6457 : 0x815764db;
    jobs[0] = {0, gr_target + kPitch + 16, 0, kPitch, 33, 9, G2D_OP_FILL, 0, 0, 0, packed, 0};
    for (uint32_t mode = 0; mode < 10; ++mode)
    {
        const bool blend = mode < 6;
        const uint32_t operation = blend ? G2D_OP_COMPOSITE : G2D_OP_BLIT;
        const uint32_t rule = blend ? mode : mode - 6;
        const uint32_t x = blend ? 5 : 41, y = blend ? 2 + rule * 2 : 1 + rule * 3;
        const uint32_t width = blend ? 31 : 11, height = blend ? 2 : 3;
        const G2DOperation cpu{operation, rule, &dst, &src, {2, int32_t(y), width, height},
                               int32_t(x), int32_t(y), {}, 127};
        if (g2d_execute(&cpu) != G2D_OK) return {"gr-expected-pixel", G2D_INVALID, mode};
        jobs[mode + 1] = {gr_source + uint64_t(y) * kPitch + 8, gr_target + uint64_t(y) * kPitch + 4 * x,
                          kPitch, kPitch, width, height, operation, rule, 127, source_format != target_format, 0, 0};
    }
    result = gr.submit(jobs, sizeof(jobs) / sizeof(jobs[0]));
    if (result.status == G2D_PENDING) result = gr.wait();
    if (result.status != G2D_OK) return result;

    auto readback = copy.begin_batch();
    if (readback.blit(frame(kCopyVideoVa + kPageBytes), frame(copy.staging_va() + 3 * kPageBytes),
                      kPitch / 4, kHeight) != G2D_OK)
        return {"gr-readback-encode", G2D_INVALID};
    result = copy.submit_and_wait(readback);
    if (result.status != G2D_OK) return result;
    for (uint32_t i = 0; i < kWords; ++i)
        if (__atomic_load_n(observed + i, __ATOMIC_RELAXED) != expected[i])
            return {"gr-pixel-mismatch", G2D_DEVICE_LOST, i, nullptr, true};
    return {"gr-readback", G2D_OK, kWords, nullptr, true};
}
} // namespace

BootResult prepare_gr_video(CopyChannel &copy, const GrContextLayout &layout, GspArchitecture architecture)
{
    auto commands = copy.begin_batch();
    for (uint64_t offset = layout.surfaces; offset < layout.arena_bytes;)
    {
        constexpr uint32_t chunk = 2U << 20;
        const uint32_t bytes = layout.arena_bytes - offset < chunk ? uint32_t(layout.arena_bytes - offset) : chunk;
        const auto status = commands.fill({kCopyVideoVa + offset, bytes, kPageBytes}, kPageBytes / 4,
                                          bytes / kPageBytes, 0);
        if (status != G2D_OK) return {"gr-clear-context-encode", status};
        offset += bytes;
    }
    static_assert(kPixelProgramBytes <= kCopyStagingBytes && kPixelProgramBytes % kPageBytes == 0);
    initialize_pixel_program(copy.staging(), architecture);
    const CopyPixels source{copy.staging_va(), kPixelProgramBytes, kPageBytes};
    const CopyPixels target{kCopyVideoVa + layout.program.offset, kPixelProgramBytes, kPageBytes};
    const auto status = commands.blit(source, target, kPageBytes / 4, kPixelProgramBytes / kPageBytes);
    if (status != G2D_OK) return {"gr-program-upload-encode", status};
    return copy.submit_and_wait(commands);
}

BootResult verify_gr(CopyChannel &copy, GrChannel &gr)
{
    if (!gr.usable() || !copy.usable() || copy.video_bytes() < 2 * kPageBytes)
        return {"gr-probe", G2D_UNSUPPORTED};
    auto result = check_pixels(copy, gr, G2D_BGRA8888, G2D_RGBA8888, 0);
    if (result.status != G2D_OK) return result;
    // Change the source, target and channel order while keeping both VRAM
    // addresses in use. This catches stale data in either CE/GR direction.
    result = check_pixels(copy, gr, G2D_BGRA8888, G2D_BGRA8888, 61);
    if (result.status == G2D_OK) result.detail += kWords;
    return result;
}
} // namespace gpu::nvidia

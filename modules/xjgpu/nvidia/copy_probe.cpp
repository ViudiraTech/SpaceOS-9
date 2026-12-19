#include "copy_probe.h"

namespace gpu::nvidia {
namespace {
constexpr uint32_t kFramePitch = 256, kFrameHeight = 16, kFrameWords = kPageBytes / sizeof(uint32_t);
static_assert(kFramePitch * kFrameHeight == kPageBytes);

struct Rectangle
{
    uint32_t src_x, src_y, dst_x, dst_y, width, height;
};

constexpr Rectangle kPatches[]{{2, 4, 5, 2, 13, 5}, {17, 1, 21, 10, 11, 4}};

struct SolidRectangle
{
    uint32_t x, y, width, height, color;
};

constexpr SolidRectangle kFills[]{{38, 3, 17, 7, 0xff327aabU}, {0, 14, 64, 2, 0xffa64723U}};

uint32_t base_pixel(uint32_t index) { return 0xff000000U | ((index * 0x1057a1U + 53) & 0xffffffU); }
uint32_t patch_pixel(uint32_t index) { return base_pixel(index) ^ 0x005a7b3cU; }

CopyPixels frame_slice(uint64_t address, uint32_t x = 0, uint32_t y = 0)
{
    const uint32_t offset = y * kFramePitch + x * sizeof(uint32_t);
    return {address + offset, kPageBytes - offset, kFramePitch};
}

BootResult check_pixels(CopyChannel &channel, CopyProbeResult &probe)
{
    auto *source = reinterpret_cast<uint32_t *>(channel.staging());
    auto *readback = source + kFrameWords;
    const uint64_t source_va = channel.staging_va();
    const uint64_t readback_va = source_va + kPageBytes;
    constexpr uint32_t pitch_pixels = kFramePitch / sizeof(uint32_t);
    for (uint32_t i = 0; i < kFrameWords; ++i)
    {
        source[i] = base_pixel(i);
        readback[i] = 0xdeadbeefU;
    }

    auto seed = channel.begin_batch();
    if (seed.blit(frame_slice(source_va), frame_slice(kCopyVideoVa), pitch_pixels, kFrameHeight) != G2D_OK)
        return {"copy-seed-encode", G2D_INVALID};
    BootResult result = channel.submit_and_wait(seed);
    if (result.status != G2D_OK) return result;
    ++probe.submissions;

    // The second batch consumes new pixels without re-uploading the retained
    // video surface. Check its untouched pixels and padding on readback.
    for (uint32_t i = 0; i < kFrameWords; ++i)
        source[i] = patch_pixel(i);
    auto patch = channel.begin_batch();
    for (const auto &rect : kFills)
    {
        if (patch.fill(frame_slice(kCopyVideoVa, rect.x, rect.y), rect.width, rect.height, rect.color) != G2D_OK)
            return {"copy-fill-encode", G2D_INVALID};
    }
    for (const auto &rect : kPatches)
    {
        if (patch.blit(frame_slice(source_va, rect.src_x, rect.src_y),
                       frame_slice(kCopyVideoVa, rect.dst_x, rect.dst_y), rect.width, rect.height) != G2D_OK)
            return {"copy-patch-encode", G2D_INVALID};
    }
    if (patch.blit(frame_slice(kCopyVideoVa), frame_slice(readback_va), pitch_pixels, kFrameHeight) != G2D_OK)
        return {"copy-readback-encode", G2D_INVALID};
    result = channel.submit_and_wait(patch);
    if (result.status != G2D_OK) return result;
    ++probe.submissions;

    for (uint32_t i = 0; i < kFrameWords; ++i)
    {
        const uint32_t x = i % pitch_pixels, y = i / pitch_pixels;
        uint32_t expected = base_pixel(i);
        for (const auto &rect : kFills)
        {
            if (x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height)
                expected = rect.color;
        }
        for (const auto &rect : kPatches)
        {
            if (x >= rect.dst_x && x < rect.dst_x + rect.width &&
                y >= rect.dst_y && y < rect.dst_y + rect.height)
                expected = patch_pixel((y - rect.dst_y + rect.src_y) * pitch_pixels + x - rect.dst_x + rect.src_x);
        }
        if (__atomic_load_n(readback + i, __ATOMIC_RELAXED) != expected)
            return {"copy-pixel-mismatch", G2D_DEVICE_LOST, i};
        ++probe.verified_words;
    }
    return {"copy-readback", G2D_OK};
}

} // namespace

CopyProbeResult verify_copy(CopyChannel &channel)
{
    CopyProbeResult probe{};
    probe.engine = channel.engine();
    probe.runlist = channel.runlist();
    if (channel.usable() && channel.video_bytes() >= kPageBytes)
        probe.result = check_pixels(channel, probe);
    probe.result.published = channel.published();
    return probe;
}

CopyProbeResult test_copy(const BootRegisters &io, GspSession &session)
{
    CopyChannel channel;
    CopyProbeResult probe;
    probe.result = channel.open(io, session, kPageBytes);
    if (probe.result.status != G2D_OK)
    {
        probe.engine = channel.engine();
        probe.runlist = channel.runlist();
        return probe;
    }
    probe = verify_copy(channel);
    // Close checks the semaphore even when a fault interrupted normal polling.
    const BootResult closed = channel.close();
    if (probe.result.status == G2D_OK && closed.status != G2D_OK) probe.result = closed;
    probe.result.published = channel.published();
    return probe;
}
} // namespace gpu::nvidia

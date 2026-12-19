#include "scanout.h"

#include <graphics/accel2d_damage.h>
#include <krlibc.h>
#include <mm/alloc/alloc.h>

namespace gpu::nvidia {
namespace {
constexpr uint32_t kSampleSpans = 8, kSampleWords = 16;
constexpr uint32_t kGopRgbMask = 0x00ffffffU; // The fourth byte of a GOP pixel is reserved.
constexpr uint32_t kSampleSlotBytes = kSampleWords * sizeof(uint32_t);
constexpr uint32_t kMaxSampleSpans = kSampleSpans * G2D_DISPLAY_MAX_REGIONS;
constexpr uint32_t kSampleStorageBytes = kMaxSampleSpans * kSampleSlotBytes;
static_assert(2 * kSampleStorageBytes <= kCopyStagingBytes);

CopyPixels at(CopyPixels surface, uint32_t x, uint32_t y)
{
    const uint64_t offset = uint64_t(y) * surface.pitch + uint64_t(x) * 4;
    return {surface.gpu_va + offset, surface.bytes - offset, surface.pitch};
}

CopyPixels console_pixels(const Scanout &output)
{
    return {kCopyScanoutVa + output.console.first_pixel_offset, output.framebuffer.bytes,
            uint32_t(output.framebuffer.desc.stride_bytes)};
}

G2DRect sample(const G2DRect &area, uint32_t index)
{
    const uint32_t words = area.width < kSampleWords ? area.width : kSampleWords;
    return {area.x + int32_t((area.width - words) * index / (kSampleSpans - 1)),
            area.y + int32_t((area.height - 1) * index / (kSampleSpans - 1)), words, 1};
}

uint32_t sample_offset(const G2DSurfaceDesc &desc, const G2DRect &span)
{
    return uint32_t(uint64_t(span.y) * desc.stride_bytes / sizeof(uint32_t) + uint32_t(span.x));
}

G2DRect find_color_span(const G2DSurfaceDesc &desc, const volatile uint32_t *framebuffer, uint32_t color)
{
    // Boot and login can draw only a small central panel over a solid field.
    // Include central and off-diagonal spans without reading the whole BAR.
    constexpr uint32_t grid = 9;
    for (uint32_t y = 0; y < grid; ++y)
        for (uint32_t x = 0; x < grid; ++x)
        {
            const G2DRect span{int32_t((desc.width - kSampleWords) * x / (grid - 1)),
                               int32_t((desc.height - 1) * y / (grid - 1)), kSampleWords, 1};
            const uint32_t offset = sample_offset(desc, span);
            for (uint32_t word = 0; word < span.width; ++word)
                if ((framebuffer[offset + word] ^ color) & kGopRgbMask) return span;
        }
    return {};
}

G2DStatus read_samples(CopyChannel &copy, CopyPixels source, const G2DRect *spans, uint32_t count,
                       uint32_t staging_offset = 0)
{
    auto commands = copy.begin_batch();
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &span = spans[i];
        const uint64_t address = copy.staging_va() + staging_offset + uint64_t(i) * kSampleSlotBytes;
        const CopyPixels target{address, kSampleSlotBytes, kSampleSlotBytes};
        const auto status = commands.blit(at(source, uint32_t(span.x), uint32_t(span.y)), target, span.width, 1);
        if (status != G2D_OK) return status;
    }
    return copy.submit_and_wait(commands, true).status;
}

ScanoutVerification check_console_mismatch(CopyChannel &copy, const Scanout &output, const G2DRect *spans,
                                           uint32_t count, uint32_t coordinate)
{
    const BootResult wrong_pixels{"scanout-frame-pixels", G2D_DEVICE_LOST, coordinate, nullptr, copy.published()};
    if (!output.console.pages.bytes) return {wrong_pixels};

    // Read all submitted regions through the CE's console mapping, keeping
    // the completed render samples in a separate part of the staging buffer.
    const auto status = read_samples(copy, console_pixels(output), spans, count, kSampleStorageBytes);
    if (status != G2D_OK)
        return {{"scanout-frame-console-read", status, coordinate, nullptr, copy.published()}};

    const auto *rendered = reinterpret_cast<const uint32_t *>(copy.staging());
    const auto *scanned = reinterpret_cast<const uint32_t *>(copy.staging() + kSampleStorageBytes);
    for (uint32_t i = 0; i < count; ++i)
        for (uint32_t word = 0; word < spans[i].width; ++word)
        {
            const uint32_t offset = i * kSampleWords + word;
            const uint32_t a = __atomic_load_n(rendered + offset, __ATOMIC_RELAXED);
            const uint32_t b = __atomic_load_n(scanned + offset, __ATOMIC_RELAXED);
            if ((a ^ b) & kGopRgbMask) return {wrong_pixels};
        }
    return {{"scanout-frame-alias", G2D_UNSUPPORTED, coordinate, nullptr, copy.published()}, true};
}

bool valid_output(const Scanout &output)
{
    const auto &view = output.framebuffer;
    const auto &desc = view.desc;
    const auto &console = output.console;
    const bool mapped = !console.pages.bytes ||
                        (console.first_pixel_offset < kPageBytes && !(console.first_pixel_offset & 3) &&
                         console.first_pixel_offset <= console.pages.bytes &&
                         view.bytes <= console.pages.bytes - console.first_pixel_offset);
    G2DSurfaceView checked{};
    return desc.width <= 8192 && desc.height <= 8192 && desc.stride_bytes <= __UINT32_MAX__ &&
           !(desc.stride_bytes & 3) && !(reinterpret_cast<uintptr_t>(view.pixels) & 3) &&
           view.bytes <= kMaxScanoutBytes && mapped &&
           g2d_surface_wrap(&checked, &desc, view.pixels, view.bytes, G2D_ACCESS_WRITE) == G2D_OK;
}

bool valid_regions(const G2DSurfaceDesc &desc, const G2DRect *regions, uint32_t count)
{
    if (!regions || !count || count > G2D_DISPLAY_MAX_REGIONS) return false;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &r = regions[i];
        if (r.x < 0 || r.y < 0 || !r.width || !r.height ||
            uint64_t(r.x) + r.width > desc.width || uint64_t(r.y) + r.height > desc.height)
            return false;
    }
    return true;
}

G2DStatus present_native(CopyChannel &copy, const Scanout &output, CopyPixels source,
                         const G2DRect *regions, uint32_t count, ScanoutTransfer &transfer)
{
    auto batch = copy.begin_batch();
    const auto target = console_pixels(output);
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        const auto status = batch.blit(at(source, uint32_t(rect.x), uint32_t(rect.y)),
                                       at(target, uint32_t(rect.x), uint32_t(rect.y)), rect.width, rect.height);
        if (status != G2D_OK) return status;
        transfer.bytes += g2d_damage_pixels(rect) * 4;
    }
    const auto status = copy.submit_and_wait(batch, true).status;
    if (status == G2D_OK) transfer.batches = 1;
    return status;
}

struct PixelRows
{
    uint64_t offset, stride;
};

G2DStatus read_hybrid_regions(CopyChannel &copy, const CopyStaging &readback, CopyPixels source,
                             const G2DRect *regions, uint32_t count, uint8_t *pixels, const PixelRows *output,
                             ScanoutTransfer &transfer)
{
    struct Transfer
    {
        PixelRows rows;
        uint32_t pitch, height, staging_offset;
    };
    uint32_t region = 0, row = 0;
    while (region < count)
    {
        Transfer transfers[G2D_DISPLAY_MAX_REGIONS];
        uint32_t transfers_count = 0, used = 0;
        auto batch = copy.begin_batch();
        for (; region < count;)
        {
            const auto &rect = regions[region];
            const uint32_t pitch = rect.width * 4;
            const uint32_t rows_fit = (readback.bytes - used) / pitch;
            if (!rows_fit) break;
            const uint32_t height = rows_fit < rect.height - row ? rows_fit : rect.height - row;
            const uint32_t x = uint32_t(rect.x), y = uint32_t(rect.y) + row;
            const CopyPixels target{readback.gpu_va + used, uint64_t(pitch) * height, pitch};
            const auto status = batch.blit(at(source, x, y), target, rect.width, height);
            if (status != G2D_OK) return status;
            transfers[transfers_count++] = {
                {output[region].offset + uint64_t(row) * output[region].stride, output[region].stride},
                pitch, height, used};
            used += pitch * height;
            row += height;
            if (row == rect.height)
            {
                ++region;
                row = 0;
            }
        }
        const auto status = copy.submit_and_wait(batch, true).status;
        if (status != G2D_OK) return status;
        ++transfer.batches;
        transfer.bytes += used;
        for (uint32_t i = 0; i < transfers_count; ++i)
        {
            const auto &span = transfers[i];
            auto *target = pixels + span.rows.offset;
            for (uint32_t y = 0; y < span.height; ++y)
                readback.read(target + uint64_t(y) * span.rows.stride, span.staging_offset + y * span.pitch, span.pitch);
        }
    }
    return G2D_OK;
}

G2DStatus present_hybrid(CopyChannel &copy, const G2DSurfaceView &framebuffer, CopyPixels source,
                         const G2DRect *regions, uint32_t count, ScanoutTransfer &transfer)
{
    const auto readback = copy.transfer_buffer();
    if (readback.bytes < uint64_t(framebuffer.desc.width) * 4) return G2D_INVALID;
    transfer.staging_bytes = readback.bytes;

    auto *pixels = static_cast<uint8_t *>(framebuffer.pixels);
    const uint64_t stride = framebuffer.desc.stride_bytes;
    PixelRows framebuffer_rows[G2D_DISPLAY_MAX_REGIONS];
    G2DRect bounds{};
    uint64_t bytes_to_read = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        framebuffer_rows[i] = {uint64_t(rect.y) * stride + uint64_t(rect.x) * 4, stride};
        bounds = g2d_damage_bounds(bounds, rect);
        bytes_to_read += g2d_damage_pixels(rect) * 4;
    }
    G2DStatus status;
    if (bytes_to_read <= readback.bytes)
    {
        // A single CE batch retires before the first visible store.
        status = read_hybrid_regions(copy, readback, source, regions, count, pixels, framebuffer_rows, transfer);
    }
    else
    {
        // Compact DMA staging can be reused several times for one present.
        // Save each completed batch in ordinary memory until all CE fences
        // succeed. A failed or late batch cannot expose a partial frame.
        // Pack far-apart rectangles without the intervening pixels. If
        // rectangles overlap enough, keep a smaller shared bounding layout.
        const uint64_t bounds_stride = uint64_t(bounds.width) * 4;
        const uint64_t bounds_bytes  = bounds_stride * bounds.height;
        const bool     packed       = bytes_to_read < bounds_bytes;
        const uint64_t staged_bytes = packed ? bytes_to_read : bounds_bytes;
        if (staged_bytes > kMaxScanoutBytes) return G2D_UNSUPPORTED;
        auto *staged = static_cast<uint8_t *>(malloc(staged_bytes));
        if (!staged) return G2D_NO_MEMORY;
        PixelRows staging_rows[G2D_DISPLAY_MAX_REGIONS];
        uint64_t offset = 0;
        for (uint32_t i = 0; i < count; ++i)
        {
            const auto &rect = regions[i];
            if (packed)
            {
                const uint64_t pitch = uint64_t(rect.width) * 4;
                staging_rows[i]      = {offset, pitch};
                offset += pitch * rect.height;
            }
            else
                staging_rows[i] = {uint64_t(rect.y - bounds.y) * bounds_stride + uint64_t(rect.x - bounds.x) * 4,
                                   bounds_stride};
        }
        status = read_hybrid_regions(copy, readback, source, regions, count, staged, staging_rows, transfer);
        if (status == G2D_OK) status = copy.output_binding().status;
        if (status == G2D_OK)
        {
            for (uint32_t i = 0; i < count; ++i)
            {
                const auto &rect = regions[i];
                const uint32_t pitch = rect.width * 4;
                const auto *input = staged + staging_rows[i].offset;
                auto *output = pixels + framebuffer_rows[i].offset;
                for (uint32_t y = 0; y < rect.height; ++y)
                    memcpy(output + uint64_t(y) * stride, input + uint64_t(y) * staging_rows[i].stride, pitch);
            }
        }
        free(staged);
    }
    // Retire the GOP write-combining stores before verifying its pixels.
    if (status == G2D_OK) __asm__ volatile("sfence" ::: "memory");
    return status;
}
} // namespace

BootResult plan_console(const GpuPciDevice &device, uint64_t physical, uint64_t bytes, bool render,
                        ConsoleScanout &console, uint64_t &reservation)
{
    console = {};
    reservation = 0;
    if (!physical || !bytes || bytes > __UINT64_MAX__ - physical)
        return {"gop-address", G2D_UNSUPPORTED};

    ConsoleScanout mapped_console{};
    uint64_t reserved = 0;
    for (uint32_t i = 0; i < sizeof(device.bars) / sizeof(device.bars[0]); ++i)
    {
        const auto &bar = device.bars[i];
        if (!bar_overlaps(bar, physical, physical + bytes)) continue;
        if (!render || i != 1 || physical < bar.address) return {"gop-on-target", G2D_UNSUPPORTED, i};
        const uint64_t offset = physical - bar.address;
        if (offset & 3) return {"gop-on-target", G2D_UNSUPPORTED, i};
        if (offset >= kMaxScanoutBytes || bytes > kMaxScanoutBytes - offset)
            return {"gop-console-offset", G2D_UNSUPPORTED};

        constexpr uint64_t page_mask = kPageBytes - 1;
        const uint64_t page_begin = offset & ~page_mask;
        const uint32_t first_pixel = offset & page_mask;
        const uint64_t mapped = (first_pixel + bytes + page_mask) & ~page_mask;
        // Reserve every page reached by the visible framebuffer. CE commands
        // start at the first pixel and leave the rest of those pages untouched.
        reserved = (page_begin + mapped + kConsoleAlignment - 1) & ~(kConsoleAlignment - 1);
        if (reserved > bar.bytes) return {"gop-on-target", G2D_UNSUPPORTED, i};
        mapped_console = {{page_begin, mapped}, first_pixel};
    }
    console = mapped_console;
    reservation = reserved;
    return {"gop-console", G2D_OK, uint32_t(console.pages.physical + console.first_pixel_offset)};
}

BootResult check_scanout(CopyChannel &copy, const Scanout &output)
{
    if (!copy.usable()) return {"scanout-channel", G2D_DEVICE_LOST};
    if (!valid_output(output)) return {"scanout-layout", G2D_UNSUPPORTED};
    const auto binding = copy.output_binding();
    if (binding.status != G2D_OK) return binding;
    if (!output.console.pages.bytes) return {"scanout-hybrid", G2D_OK, copy.transfer_buffer().bytes};

    // Read the very surface GOP is scanning. Compare stable, separated spans
    // and require distinct colors to distinguish the visible framebuffer.
    const auto &view = output.framebuffer;
    if (view.desc.width < kSampleWords || view.desc.height < kSampleSpans)
        return {"scanout-samples", G2D_UNSUPPORTED};
    const G2DRect full{0, 0, view.desc.width, view.desc.height};
    uint32_t baseline[kSampleSpans][kSampleWords];
    uint32_t offsets[kSampleSpans];
    G2DRect spans[kSampleSpans];
    const auto *framebuffer = static_cast<const volatile uint32_t *>(view.pixels);
    auto capture = [&](uint32_t index, const G2DRect &span) {
        spans[index] = span;
        offsets[index] = sample_offset(view.desc, span);
        for (uint32_t w = 0; w < kSampleWords; ++w)
            baseline[index][w] = framebuffer[offsets[index] + w] & kGopRgbMask;
    };
    bool varied = false;
    for (uint32_t i = 0; i < kSampleSpans; ++i)
    {
        capture(i, sample(full, i));
        for (uint32_t w = 0; w < kSampleWords; ++w)
            varied |= baseline[i][w] != baseline[0][0];
    }
    if (!varied)
    {
        const auto witness = find_color_span(view.desc, framebuffer, baseline[0][0]);
        if (!witness.width) return {"scanout-probe-uniform", G2D_BUSY};
        capture(kSampleSpans - 1, witness);
    }
    const auto status = read_samples(copy, console_pixels(output), spans, kSampleSpans);
    if (status != G2D_OK) return {"scanout-probe-read", status, 0, nullptr, copy.published()};
    const auto *staging = reinterpret_cast<const uint32_t *>(copy.staging());
    varied = false;
    bool matched = true;
    for (uint32_t i = 0; i < kSampleSpans; ++i)
        for (uint32_t w = 0; w < kSampleWords; ++w)
        {
            if ((framebuffer[offsets[i] + w] & kGopRgbMask) != baseline[i][w])
                return {"scanout-probe-changed", G2D_BUSY};
            const uint32_t observed = __atomic_load_n(staging + i * kSampleWords + w, __ATOMIC_RELAXED);
            matched &= (observed & kGopRgbMask) == baseline[i][w];
            varied |= baseline[i][w] != baseline[0][0];
        }
    if (!matched) return {"scanout-probe-pixels", G2D_UNSUPPORTED};
    if (!varied) return {"scanout-probe-uniform", G2D_BUSY};
    return {"scanout-console", G2D_OK, kSampleSpans * kSampleWords};
}

ScanoutVerification verify_scanout_pixels(CopyChannel &copy, const Scanout &output, CopyPixels source,
                                          const G2DRect *regions, uint32_t count)
{
    const auto &view = output.framebuffer;
    if (!valid_regions(view.desc, regions, count)) return {{"scanout-frame-regions", G2D_INVALID}};
    // Keep all rectangles in one readback batch, including disjoint updates
    // that follow the transition from firmware output to the native console.
    G2DRect spans[kMaxSampleSpans];
    uint32_t span_count = 0;
    for (uint32_t i = 0; i < count; ++i)
        for (uint32_t j = 0; j < kSampleSpans; ++j)
            spans[span_count++] = sample(regions[i], j);
    const auto status = read_samples(copy, source, spans, span_count);
    if (status != G2D_OK) return {{"scanout-frame-read", status, 0, nullptr, copy.published()}};

    // Presentation fenced the CE copy, and hybrid presentation also drained
    // CPU aperture stores. Compare visible color bytes on the two sides.
    const auto *framebuffer = static_cast<const volatile uint32_t *>(view.pixels);
    const auto *staging = reinterpret_cast<const uint32_t *>(copy.staging());
    uint32_t verified = 0;
    for (uint32_t i = 0; i < span_count; ++i)
    {
        const auto &span = spans[i];
        const uint32_t offset = sample_offset(view.desc, span);
        for (uint32_t w = 0; w < span.width; ++w)
        {
            const uint32_t expected = __atomic_load_n(staging + i * kSampleWords + w, __ATOMIC_RELAXED);
            if ((framebuffer[offset + w] ^ expected) & kGopRgbMask)
            {
                const uint32_t coordinate = (uint32_t(span.y) << 16) | (uint32_t(span.x) + w);
                return check_console_mismatch(copy, output, spans, span_count, coordinate);
            }
            ++verified;
        }
    }
    return {{"scanout-frame", G2D_OK, verified, nullptr, copy.published()}};
}

G2DStatus present_scanout(CopyChannel &copy, const Scanout &output, CopyPixels source,
                          const G2DRect *regions, uint32_t count, ScanoutTransfer &transfer)
{
    if (!copy.usable()) return G2D_DEVICE_LOST;
    if (copy.pending()) return G2D_BUSY;
    const auto &desc = output.framebuffer.desc;
    if (!output.framebuffer.pixels || !valid_regions(desc, regions, count) ||
        source.pitch < uint64_t(desc.width) * 4 ||
        source.bytes < uint64_t(desc.height - 1) * source.pitch + uint64_t(desc.width) * 4)
        return G2D_INVALID;
    return output.console.pages.bytes ? present_native(copy, output, source, regions, count, transfer)
                                     : present_hybrid(copy, output.framebuffer, source, regions, count, transfer);
}
} // namespace gpu::nvidia

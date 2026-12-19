#pragma once

#include <graphics/accel2d.h>

namespace gpu::nvidia {
inline constexpr uint32_t kPixelThreadsX = 16, kPixelThreadsY = 8;

struct PixelDispatch
{
    uint64_t source, target;
    uint32_t source_pitch, target_pitch, width, height;
    uint32_t operation, mode, threshold, swap_red_blue;
    uint32_t fill_color, copy_shift;
};
static_assert(sizeof(PixelDispatch) == 56 && __builtin_offsetof(PixelDispatch, operation) == 32 &&
              __builtin_offsetof(PixelDispatch, fill_color) == 48);

// The signed translation fits in two halfwords for the maximum 8192px surface.
inline constexpr uint32_t pack_copy_shift(int32_t x, int32_t y)
{
    return (uint32_t(x) & 0xffffU) | ((uint32_t(y) & 0xffffU) << 16);
}

#if defined(__CUDA_ARCH__)
#define XJ380_NV_PIXEL_INLINE __attribute__((device, always_inline)) inline
#else
#define XJ380_NV_PIXEL_INLINE inline
#endif

XJ380_NV_PIXEL_INLINE int32_t unpack_copy_axis(uint32_t value)
{
    return int32_t(value & 0x7fffU) - int32_t(value & 0x8000U);
}

XJ380_NV_PIXEL_INLINE bool copy_pixel_inside(const PixelDispatch &args, int32_t x, int32_t y)
{
    return uint32_t(x) < args.width && uint32_t(y) < args.height;
}

template <class Copy>
XJ380_NV_PIXEL_INLINE void copy_dispatch_pixels(const PixelDispatch &args, int32_t x, int32_t y, const Copy &copy)
{
    if (!args.copy_shift)
    {
        copy(uint32_t(x), uint32_t(y));
        return;
    }
    const int32_t dx = unpack_copy_axis(args.copy_shift);
    const int32_t dy = unpack_copy_axis(args.copy_shift >> 16);
    // A thread starts where a destination lies outside the source rectangle.
    // It then walks backward through its own pixels, reading each before a
    // later step overwrites it. Different threads touch disjoint chains.
    if (copy_pixel_inside(args, x + dx, y + dy)) return;
    do
    {
        copy(uint32_t(x), uint32_t(y));
        x -= dx;
        y -= dy;
    } while (copy_pixel_inside(args, x, y));
}

#if !defined(__CUDA_ARCH__)
// Check that the shift names the supplied addresses and cannot describe a
// rectangle wrapping into a neighboring row. Each copy then has a unique
// pixel mapping even when a byte-range check would report overlap.
inline bool valid_aliased_copy(const PixelDispatch &args)
{
    if (args.operation != G2D_OP_BLIT || args.swap_red_blue || args.source_pitch != args.target_pitch)
        return false;
    const int32_t dx = unpack_copy_axis(args.copy_shift);
    const int32_t dy = unpack_copy_axis(args.copy_shift >> 16);
    if (uint64_t(dx < 0 ? -dx : dx) + args.width > args.source_pitch / 4 || dy <= -8192 || dy >= 8192)
        return false;
    const int64_t displacement = int64_t(dy) * args.source_pitch + int64_t(dx) * 4;
    return displacement < 0
        ? args.source >= args.target && args.source - args.target == uint64_t(-displacement)
        : args.target >= args.source && args.target - args.source == uint64_t(displacement);
}
#endif

XJ380_NV_PIXEL_INLINE uint32_t swap_channels(uint32_t pixel)
{
    return (pixel & 0xff00ff00U) | ((pixel & 255) << 16) | ((pixel >> 16) & 255);
}

// Packed words take on the destination's byte order before any arithmetic.
// Keep the division order of the G2D reference for straight alpha and LCD coverage.
XJ380_NV_PIXEL_INLINE uint32_t device_pixel(uint32_t src, uint32_t dst, const PixelDispatch &args)
{
    if (args.operation == G2D_OP_FILL) return args.fill_color;
    if (args.swap_red_blue) src = swap_channels(src);
    const uint32_t src_alpha = src >> 24, dst_alpha = dst >> 24;
    if (args.operation == G2D_OP_BLIT)
    {
        if (args.mode == G2D_COPY_ALPHA_TEST && src_alpha <= args.threshold) return dst;
        if (args.mode == G2D_COPY_RGB_ZERO_ALPHA) return src & 0xffffffU;
        if (args.mode == G2D_COPY_RGB_OPAQUE) return src | 0xff000000U;
        return src;
    }

    if (args.mode == G2D_BLEND_SOURCE_OVER || args.mode == G2D_BLEND_LEGACY_COVERAGE)
    {
        const uint32_t coverage = args.mode == G2D_BLEND_LEGACY_COVERAGE ? src_alpha : 255U;
        const uint32_t alpha = (src_alpha * coverage + 127) / 255;
        if (!alpha) return dst;
        if (alpha == 255) return src;
        const uint32_t inverse = 255 - alpha;
        const uint32_t out_alpha = alpha + (dst_alpha * inverse + 127) / 255;
        uint32_t output = out_alpha << 24;
        for (uint32_t shift = 0; shift < 24; shift += 8)
        {
            const uint32_t fore = (src >> shift) & 255, back = (dst >> shift) & 255;
            const uint32_t color = (fore * alpha + back * dst_alpha * inverse / 255 + out_alpha / 2) / out_alpha;
            output |= (color & 255) << shift;
        }
        return output;
    }

    uint32_t out_alpha = dst_alpha;
    if (args.mode == G2D_BLEND_LEGACY_PEEK_RESOLVE)
    {
        if (dst_alpha != 1 && dst_alpha != 254) return dst;
        out_alpha ^= 1;
    }
    else if (args.mode != G2D_BLEND_LEGACY_PEEK)
    {
        if (!src_alpha) return dst;
        if (src_alpha == 255) return src;
        if (args.mode == G2D_BLEND_LEGACY_SHEET_MASK) out_alpha = dst_alpha >= 128 ? 254 : 1;
    }
    const uint32_t inverse = 255 - src_alpha;
    uint32_t output = out_alpha << 24;
    for (uint32_t shift = 0; shift < 24; shift += 8)
    {
        const uint32_t fore = (src >> shift) & 255, back = (dst >> shift) & 255;
        output |= ((fore * src_alpha + back * inverse) >> 8) << shift;
    }
    return output;
}

XJ380_NV_PIXEL_INLINE void draw_device_pixel(const PixelDispatch &args, uint32_t x, uint32_t y)
{
    if (x >= args.width || y >= args.height) return;
    if (args.operation == G2D_OP_BLIT)
    {
        copy_dispatch_pixels(args, int32_t(x), int32_t(y), [&](uint32_t column, uint32_t row) {
            const auto *source = reinterpret_cast<const uint32_t *>(args.source + uint64_t(row) * args.source_pitch);
            const uint32_t pixel = source[column];
            if (args.mode == G2D_COPY_ALPHA_TEST && (pixel >> 24) <= args.threshold) return;
            auto *target = reinterpret_cast<uint32_t *>(args.target + uint64_t(row) * args.target_pitch);
            target[column] = device_pixel(pixel, 0, args);
        });
        return;
    }
    auto *target = reinterpret_cast<uint32_t *>(args.target + uint64_t(y) * args.target_pitch);
    if (args.operation == G2D_OP_FILL)
    {
        target[x] = args.fill_color;
        return;
    }
    const auto *source = reinterpret_cast<const uint32_t *>(args.source + uint64_t(y) * args.source_pitch);
    target[x] = device_pixel(source[x], target[x], args);
}

#undef XJ380_NV_PIXEL_INLINE
} // namespace gpu::nvidia

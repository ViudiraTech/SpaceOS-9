#pragma once

#include <graphics/accel2d.h>

namespace gpu {
// An opaque, synchronous pixel borrow for the output only. Do not include it
// in a scene checkpoint or retain it in device work.
struct DisplayPatch
{
    G2DSurfaceView source{};
    int32_t x{}, y{};

    explicit operator bool() const { return source.pixels != nullptr; }

    bool fits(const G2DSurfaceDesc &display) const
    {
        const auto &desc = source.desc;
        return source.pixels && (source.access & G2D_ACCESS_READ) && x >= 0 && y >= 0 && desc.width && desc.height &&
               uint64_t(x) + desc.width <= display.width && uint64_t(y) + desc.height <= display.height &&
               desc.format == display.format && desc.stride_bytes >= uint64_t(desc.width) * 4 &&
               desc.stride_bytes <= uint64_t(-1) / desc.height &&
               source.bytes >= desc.stride_bytes * (desc.height - 1) + uint64_t(desc.width) * 4;
    }

    const uint8_t *row(uint32_t display_y) const
    {
        if (display_y < uint32_t(y) || display_y - uint32_t(y) >= source.desc.height) return nullptr;
        return static_cast<const uint8_t *>(source.pixels) + uint64_t(display_y - uint32_t(y)) * source.desc.stride_bytes;
    }

    G2DStatus paint(G2DSurfaceView &target, const G2DRect &area) const
    {
        if (!*this) return G2D_OK;
        if (!fits(target.desc)) return G2D_INVALID;
        const int32_t left = area.x > x ? area.x : x, top = area.y > y ? area.y : y;
        const int64_t area_right = int64_t(area.x) + area.width, area_bottom = int64_t(area.y) + area.height;
        const int64_t right = int64_t(x) + source.desc.width, bottom = int64_t(y) + source.desc.height;
        const int64_t w = (area_right < right ? area_right : right) - left;
        const int64_t h = (area_bottom < bottom ? area_bottom : bottom) - top;
        if (w <= 0 || h <= 0) return G2D_OK;
        const G2DRect rect{left - x, top - y, uint32_t(w), uint32_t(h)};
        return g2d_blit(&target, left, top, &source, &rect, G2D_COPY_RGBA, 0);
    }
};
} // namespace gpu

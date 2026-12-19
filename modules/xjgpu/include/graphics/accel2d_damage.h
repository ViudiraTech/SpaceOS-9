#pragma once

#include <graphics/accel2d_display.h>

inline bool g2d_damage_valid(const G2DRect &rect, const G2DSurfaceDesc &desc)
{
    return rect.x >= 0 && rect.y >= 0 && rect.width && rect.height &&
           uint64_t(rect.x) + rect.width <= desc.width && uint64_t(rect.y) + rect.height <= desc.height;
}

inline G2DRect g2d_damage_bounds(const G2DRect &a, const G2DRect &b)
{
    if (!a.width || !a.height) return b;
    if (!b.width || !b.height) return a;
    const int32_t left = a.x < b.x ? a.x : b.x, top = a.y < b.y ? a.y : b.y;
    const int64_t ar = int64_t(a.x) + a.width, br = int64_t(b.x) + b.width;
    const int64_t ab = int64_t(a.y) + a.height, bb = int64_t(b.y) + b.height;
    return {left, top, uint32_t((ar > br ? ar : br) - left), uint32_t((ab > bb ? ab : bb) - top)};
}

inline G2DRect g2d_damage_intersection(const G2DRect &a, const G2DRect &b)
{
    const int32_t left = a.x > b.x ? a.x : b.x, top = a.y > b.y ? a.y : b.y;
    const int64_t ar = int64_t(a.x) + a.width, br = int64_t(b.x) + b.width;
    const int64_t ab = int64_t(a.y) + a.height, bb = int64_t(b.y) + b.height;
    const int64_t width = (ar < br ? ar : br) - left, height = (ab < bb ? ab : bb) - top;
    return width > 0 && height > 0 ? G2DRect{left, top, uint32_t(width), uint32_t(height)} : G2DRect{};
}

inline uint64_t g2d_damage_pixels(const G2DRect &rect)
{
    return uint64_t(rect.width) * rect.height;
}

template <uint32_t Capacity>
struct G2DDamageList
{
    static constexpr uint32_t capacity = Capacity;
    G2DRect  regions[capacity];
    uint32_t count;

    G2DRect bounds() const
    {
        G2DRect result{};
        for (uint32_t i = 0; i < count; ++i) result = g2d_damage_bounds(result, regions[i]);
        return result;
    }

    // Merge only when all pixels of the merged rectangle are covered. On
    // capacity exhaustion, return false and keep the existing list intact.
    bool add_exact(G2DRect rect)
    {
        if (!rect.width || !rect.height) return true;
        for (uint32_t i = 0; i < count;)
        {
            const G2DRect merged = g2d_damage_bounds(regions[i], rect);
            const uint64_t overlap = g2d_damage_pixels(g2d_damage_intersection(regions[i], rect));
            if (g2d_damage_pixels(merged) != g2d_damage_pixels(rect) + (g2d_damage_pixels(regions[i]) - overlap))
            {
                ++i;
                continue;
            }
            rect = merged;
            regions[i] = regions[--count];
            i = 0; // The larger rectangle may now touch an earlier one.
        }
        if (count == capacity) return false;
        regions[count++] = rect;
        return true;
    }

    void add(G2DRect rect)
    {
        if (!add_exact(rect))
        {
            regions[0] = g2d_damage_bounds(bounds(), rect);
            count = 1;
        }
    }

    template <uint32_t OtherCapacity>
    void add(const G2DDamageList<OtherCapacity> &damage)
    {
        for (uint32_t i = 0; i < damage.count; ++i) add(damage.regions[i]);
    }
};

using G2DDamage = G2DDamageList<G2D_DISPLAY_MAX_REGIONS>;
// An alternating scanout may need both the previous frame and the new one.
using G2DScanoutDamage = G2DDamageList<2 * G2D_DISPLAY_MAX_REGIONS>;

inline G2DDamage g2d_display_damage(const G2DSurfaceDesc &desc, const G2DRect *regions, uint32_t count)
{
    G2DDamage damage{};
    if (regions && count && count <= G2D_DISPLAY_MAX_REGIONS)
    {
        for (uint32_t i = 0; i < count; ++i)
        {
            if (!g2d_damage_valid(regions[i], desc))
            {
                damage = {};
                break;
            }
            damage.add(regions[i]);
        }
    }
    if (!damage.count) damage.add(G2DRect{0, 0, desc.width, desc.height});
    return damage;
}

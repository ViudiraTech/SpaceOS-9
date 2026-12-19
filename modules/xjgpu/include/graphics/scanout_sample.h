#pragma once

#include <graphics/accel2d.h>

namespace gpu {
// The caller has already checked each rectangle against the surface layout.
// Walk bounded spans through every changed region, including narrow and
// single-pixel regions. A failed comparison publishes zero verified samples.
template <typename Compare>
uint32_t scanout_samples(const G2DRect *regions, uint32_t count, Compare compare)
{
    constexpr uint32_t max_steps = 7, words = 16;
    uint32_t checked = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &area = regions[i];
        const uint32_t width = area.width < words ? area.width : words;
        const uint32_t dx = area.width - width, dy = area.height - 1;
        const uint32_t extent = dx > dy ? dx : dy;
        const uint32_t steps = extent < max_steps ? extent : max_steps;
        const uint32_t interval = steps ? steps : 1;
        for (uint32_t j = 0; j <= steps; ++j)
        {
            const G2DRect row{area.x + int32_t(dx * j / interval), area.y + int32_t(dy * j / interval), width, 1};
            if (!compare(row)) return 0;
            checked += width;
        }
    }
    return checked;
}

inline bool scanout_rgb_matches(const volatile uint32_t *source, const volatile uint32_t *target, uint32_t count)
{
    for (uint32_t i = 0; i < count; ++i)
        if ((source[i] ^ target[i]) & 0x00ffffffU) return false;
    return true;
}
} // namespace gpu

#pragma once

#include <stdint.h>

namespace gpu {
// CPUID advertises CLFLUSHOPT independently of the GPU generation. Keep the
// old CLFLUSH path on CPUs without the instruction or the expected line size.
inline bool intel_has_flushopt(uint32_t max_leaf, uint32_t leaf1_ebx, uint32_t leaf1_edx, uint32_t leaf7_ebx)
{
    return max_leaf >= 7 && (leaf1_edx & (1U << 19)) && ((leaf1_ebx >> 8) & 255) == 8 &&
           (leaf7_ebx & (1U << 23));
}

inline bool intel_cpu_flushopt()
{
    uint32_t a{}, b{}, c{}, d{};
    __asm__ volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(0), "c"(0));
    const uint32_t max_leaf = a;
    if (max_leaf < 7) return false;
    __asm__ volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(1), "c"(0));
    const uint32_t leaf1_ebx = b, leaf1_edx = d;
    __asm__ volatile("cpuid" : "=a"(a), "=b"(b), "=c"(c), "=d"(d) : "a"(7), "c"(0));
    return intel_has_flushopt(max_leaf, leaf1_ebx, leaf1_edx, b);
}

// Visit only cache lines intersecting the rectangle. Rows can share an edge
// line; flush it once. Callers validate the bounded allocation and rectangle.
template <class Flush>
uint64_t intel_cache_lines(const void *data, uint64_t pitch, uint64_t row_bytes, uint32_t rows, Flush flush)
{
    if (!row_bytes || !rows) return 0;
    uintptr_t next{};
    uint64_t  bytes{};
    for (uint32_t y = 0; y < rows; ++y)
    {
        const uintptr_t begin = uintptr_t(data) + uint64_t(y) * pitch;
        const uintptr_t end   = (begin + row_bytes + 63) & ~uintptr_t(63);
        uintptr_t       line  = begin & ~uintptr_t(63);
        if (line < next) line = next;
        for (; line < end; line += 64)
        {
            flush(line);
            bytes += 64;
        }
        next = end;
    }
    return bytes;
}
} // namespace gpu

#include "vega_io.h"
#include "vega10_regs.h"

namespace gpu::amd {
G2DStatus VegaIo::wait(uint32_t reg, uint32_t mask, uint32_t value, uint64_t ns) const
{
    const uint64_t start = now_ns();
    do
    {
        const uint32_t observed = get(reg);
        if (observed == __UINT32_MAX__) return G2D_DEVICE_LOST;
        if ((observed & mask) == value) return G2D_OK;
        sleep_ns(1000000);
    } while (now_ns() - start < ns);
    return G2D_TIMED_OUT;
}

void VegaIo::flush_writes() const
{
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    set(vega10::kHdpMemoryFlush, 0);
    get(vega10::kFramebufferAccess);
}

void VegaIo::invalidate_reads() const
{
    set(vega10::kHdpCacheInvalidate, 1);
    get(vega10::kFramebufferAccess);
}

bool VegaVram::valid(uint32_t alignment) const
{
    constexpr uint64_t limit = uint64_t(1) << 48;
    return words && !(reinterpret_cast<uintptr_t>(words) & 3) && bytes && !(bytes & 3) &&
           !(address & (alignment - 1)) && address < limit && bytes <= limit - address;
}

bool VegaVram::contains(uint64_t start, uint64_t length) const
{
    return words && length && start >= address && start - address <= bytes && length <= bytes - (start - address);
}

VegaVram VegaVram::slice(uint64_t offset, uint64_t length) const
{
    if (!words || !length || (offset & 3) || (length & 3) || offset > bytes || length > bytes - offset) return {};
    return {words + offset / 4, address + offset, length};
}

void VegaVram::clear() const
{
    for (uint64_t i = 0; i < bytes / 4; ++i)
        words[i] = 0;
}

void VegaVram::copy_from(const uint8_t *source, uint32_t length) const
{
    for (uint32_t i = 0; i < length; i += 4)
        words[i / 4] = uint32_t(source[i]) | (uint32_t(source[i + 1]) << 8) | (uint32_t(source[i + 2]) << 16) |
                       (uint32_t(source[i + 3]) << 24);
}
} // namespace gpu::amd

#include "svga_fifo.h"

namespace gpu {
G2DStatus SvgaFifo::initialize(volatile uint32_t *memory, uint32_t bytes, uint32_t header_bytes)
{
    if (memory_ || !memory || (bytes & 3) || (header_bytes & 3) || header_bytes < 16 ||
        uint64_t(header_bytes) + 8 > bytes)
        return G2D_INVALID;
    memory_       = memory;
    bytes_        = bytes;
    header_bytes_ = header_bytes;
    // The owner must have disabled CONFIG_DONE and drained old firmware work first.
    memory_[0] = header_bytes;
    memory_[1] = bytes;
    memory_[2] = header_bytes;
    memory_[3] = header_bytes;
    if (header_bytes > 14 * 4) memory_[14] = 0; // FIFO_RESERVED, if present.
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    return G2D_OK;
}

G2DStatus SvgaFifo::write(const uint32_t *stream, uint32_t count)
{
    if (!memory_ || !stream || !count) return G2D_INVALID;
    if (uint64_t(count) * 4 >= bytes_ - header_bytes_) return G2D_UNSUPPORTED;
    const uint32_t min = memory_[0], max = memory_[1], next = memory_[2], stop = memory_[3];
    // Host-controlled progress must never become an out-of-BAR MMIO address. Also reject
    // a changed ring layout rather than silently trusting a partial device reset.
    if (min != header_bytes_ || max != bytes_ || (next & 3) || (stop & 3) || next < min || next >= max || stop < min ||
        stop >= max)
        return G2D_DEVICE_LOST;
    const uint32_t available = next >= stop ? max - next + stop - min : stop - next;
    if (uint64_t(count) * 4 + 4 > available) return G2D_BUSY; // Retain the empty/full sentinel.
    const bool reserve = header_bytes_ > 14 * 4 && (capabilities() & (1U << 6));
    if (reserve) memory_[14] = count * 4;
    uint32_t cursor = next;
    for (uint32_t i = 0; i < count; ++i)
    {
        memory_[cursor / 4]  = stream[i];
        cursor              += 4;
        if (cursor == max) cursor = min;
    }
    // UC writes are ordered on x86; this barrier additionally orders compiler accesses and
    // keeps publication correct if the platform later supplies a write-combined FIFO mapping.
    __asm__ volatile("sfence" ::: "memory");
    memory_[2] = cursor;
    if (reserve) memory_[14] = 0;
    return G2D_OK;
}

G2DStatus SvgaFifo::progress() const
{
    if (!memory_) return G2D_INVALID;
    const uint32_t min = memory_[0], max = memory_[1], next = memory_[2], stop = memory_[3];
    if (min != header_bytes_ || max != bytes_ || (next & 3) || (stop & 3) || next < min || next >= max || stop < min ||
        stop >= max)
        return G2D_DEVICE_LOST;
    return next == stop ? G2D_OK : G2D_PENDING;
}

uint32_t SvgaFifo::capabilities() const
{
    return memory_ && header_bytes_ > 4 * 4 ? memory_[4] : 0;
}

uint32_t SvgaFifo::fence() const
{
    return memory_ && header_bytes_ > 6 * 4 ? memory_[6] : 0;
}

void SvgaFifo::reset()
{
    memory_ = nullptr;
    bytes_ = header_bytes_ = 0;
}
} // namespace gpu

#include "intel_render_ring.h"

namespace gpu {
namespace {
// HSW PRM Vol. 2c, RCS ring and MI_MODE; GFX_MODE must remain GGTT/direct-ring.
constexpr uint32_t kTail = 0x2030, kHead = 0x2034, kStart = 0x2038, kControl = 0x203c;
constexpr uint32_t kMode = 0x209c, kGfxMode = 0x229c, kStatusMask = 0x2098, kInterruptMask = 0x20a8;
constexpr uint32_t kStop = 1U << 8, kIdle = 1U << 9, kHeadOffset = 0x1ffffc;
constexpr uint32_t kTranslationModes = (1U << 15) | (1U << 9);

bool same_ticket(G2DDriverFence a, G2DDriverFence b)
{
    return a.device_generation == b.device_generation && a.sequence == b.sequence;
}

void clean(const void *data, uint32_t bytes)
{
    const uintptr_t end = uintptr_t(data) + bytes;
    for (uintptr_t p = uintptr_t(data) & ~uintptr_t(63); p < end; p += 64)
        __asm__ volatile("clflush (%0)" : : "r"(p) : "memory");
    __asm__ volatile("mfence" : : : "memory");
}

bool memory(const IntelGttAllocation &allocation)
{
    return allocation.memory.data && !(uintptr_t(allocation.memory.data) & 4095) && allocation.pages &&
           allocation.memory.bytes >= uint64_t(allocation.pages) * 4096 && !(allocation.address & 4095) &&
           allocation.address < (1ULL << 32) && uint64_t(allocation.pages) * 4096 <= (1ULL << 32) - allocation.address;
}
} // namespace

uint32_t HaswellRenderRing::read(uint32_t offset) const
{
    return io_.read(io_.context, offset);
}

void HaswellRenderRing::write(uint32_t offset, uint32_t value) const
{
    io_.write(io_.context, offset, value);
}

G2DStatus HaswellRenderRing::lose(G2DStatus status)
{
    fault_ = true;
    return status == G2D_TIMED_OUT ? status : G2D_DEVICE_LOST;
}

G2DStatus HaswellRenderRing::idle_after_stop_request()
{
    const uint64_t began = io_.now(io_.context);
    while (!(read(kMode) & kIdle))
    {
        if (io_.now(io_.context) - began >= G2D_DEVICE_TIMEOUT_NS) return lose(G2D_TIMED_OUT);
        io_.sleep(io_.context, 100000);
    }
    return G2D_OK;
}

G2DStatus HaswellRenderRing::start(const IntelRegisterIo &io, const IntelGttAllocation &ring,
                                   const IntelGttAllocation &status)
{
    if (started_) return G2D_BUSY;
    const uint64_t bytes = uint64_t(ring.pages) * 4096;
    if (!io.read || !io.write || !io.now || !io.sleep || !memory(ring) || !memory(status) || bytes > 2U * 1024 * 1024 ||
        (bytes & (bytes - 1)) || ring.address >= (1U << 29) || bytes > (1U << 29) - ring.address ||
        (ring.address < status.address + uint64_t(status.pages) * 4096 && status.address < ring.address + bytes))
        return G2D_INVALID;
    if ((io.read(io.context, kControl) & 1) || (io.read(io.context, kGfxMode) & kTranslationModes)) return G2D_BUSY;
    io_             = io;
    ring_           = static_cast<uint32_t *>(ring.memory.data);
    status_         = static_cast<volatile uint64_t *>(status.memory.data);
    ring_address_   = ring.address;
    status_address_ = status.address;
    bytes_          = uint32_t(bytes);
    tail_           = 0;
    sequence_       = 0;
    pending_ = completed_ = last_ticket_ = {};
    started_                             = true; // Every failure after this point requires an acknowledged stop/reset.
    fault_                               = false;
    write(kMode, kStop << 16 | kStop);
    G2DStatus result = idle_after_stop_request();
    if (result != G2D_OK) return result;
    *status_ = 0;
    clean(const_cast<const uint64_t *>(status_), 64);
    for (uint32_t i = 0; i < bytes_ / 4; ++i)
        ring_[i] = 0;
    clean(ring_, bytes_);
    write(kStatusMask, 0xffffffffU);
    write(kInterruptMask, 0xffffffffU);
    write(kTail, 0);
    write(kHead, 0);
    write(kStart, uint32_t(ring_address_));
    const uint32_t control = (bytes_ - 4096) | 1;
    write(kControl, control);
    if ((read(kControl) & 0x1ff001) != control || read(kStart) != ring_address_) return lose(G2D_DEVICE_LOST);
    // RCS MI_MODE[1] is not the BCS fence-bypass bit. Modify only Stop Rings.
    write(kMode, kStop << 16);
    return (read(kMode) & kStop) ? lose(G2D_DEVICE_LOST) : G2D_OK;
}

G2DStatus HaswellRenderRing::submit(const uint32_t *commands, uint32_t count, G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!ticket.sequence || !ticket.device_generation ||
        (ticket.device_generation == last_ticket_.device_generation && ticket.sequence <= last_ticket_.sequence) ||
        (count && !commands) || (count & 1) || count > bytes_ / 8 - 20)
        return G2D_INVALID;
    const uintptr_t input = uintptr_t(commands), input_bytes = uintptr_t(count) * 4;
    const uintptr_t ring = uintptr_t(ring_), status = uintptr_t(status_);
    if (count && (input > ~uintptr_t(0) - input_bytes || (input < ring + bytes_ && ring < input + input_bytes) ||
                  (input < status + 4096 && status < input + input_bytes)))
        return G2D_INVALID;
    if (pending_.sequence) return G2D_BUSY;
    if ((read(kControl) & 0x1ff001) != ((bytes_ - 4096) | 1) || read(kStart) != ring_address_ ||
        (read(kGfxMode) & kTranslationModes) || read(kTail) != tail_)
        return lose(G2D_DEVICE_LOST);
    const uint32_t head = read(kHead) & kHeadOffset;
    if (head >= bytes_) return lose(G2D_DEVICE_LOST);
    if (head != tail_ || !(read(kMode) & kIdle)) return G2D_BUSY;
    if (sequence_ == ~uint64_t(0)) return lose(G2D_DEVICE_LOST);
    uint32_t  fence[6];
    G2DStatus result = intel_haswell_render_fence(status_address_, sequence_ + 1, fence, 6);
    if (result != G2D_OK) return result;
    const uint32_t stream_bytes = (count + 6) * 4;
    const uint32_t padding      = stream_bytes > bytes_ - tail_ ? bytes_ - tail_ : 0;
    if (padding + stream_bytes > bytes_ - 64) return G2D_INVALID;
    if (padding)
    {
        for (uint32_t i = tail_ / 4; i < bytes_ / 4; ++i)
            ring_[i] = 0;
        clean(ring_ + tail_ / 4, padding);
    }
    const uint32_t position = padding ? 0 : tail_;
    for (uint32_t i = 0; i < count; ++i)
        ring_[position / 4 + i] = commands[i];
    for (uint32_t i = 0; i < 6; ++i)
        ring_[position / 4 + count + i] = fence[i];
    clean(ring_ + position / 4, stream_bytes);
    tail_ = (position + stream_bytes) & (bytes_ - 1);
    ++sequence_;
    pending_ = last_ticket_ = ticket;
    submitted_at_           = io_.now(io_.context);
    write(kTail, tail_); // The only publication point after complete immutable bytes exist.
    if (read(kTail) != tail_)
    {
        lose(G2D_DEVICE_LOST);
        return G2D_PENDING; // Ambiguous posted tail remains accepted and cannot be replayed.
    }
    return G2D_OK;
}

G2DStatus HaswellRenderRing::poll(G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (ticket.sequence && same_ticket(ticket, completed_)) return G2D_OK;
    if (!ticket.sequence || !same_ticket(ticket, pending_)) return G2D_INVALID;
    clean(const_cast<const uint64_t *>(status_), 64);
    const uint64_t value = *status_;
    const uint32_t head  = read(kHead) & kHeadOffset;
    if (value > sequence_ || head >= bytes_ || read(kStart) != ring_address_ || read(kTail) != tail_ ||
        (read(kControl) & 0x1ff001) != ((bytes_ - 4096) | 1) || (read(kGfxMode) & kTranslationModes))
        return lose(G2D_DEVICE_LOST);
    // PIPE_CONTROL must have drained DC/render writes and stored the complete
    // QWord. An idle parser/head-tail match by itself cannot retire EU memory.
    if (value == sequence_ && head == tail_ && (read(kMode) & kIdle))
    {
        completed_ = pending_;
        pending_   = {};
        return G2D_OK;
    }
    return io_.now(io_.context) - submitted_at_ >= G2D_DEVICE_TIMEOUT_NS ? lose(G2D_TIMED_OUT) : G2D_PENDING;
}

G2DStatus HaswellRenderRing::wait(G2DDriverFence ticket)
{
    G2DStatus result;
    while ((result = poll(ticket)) == G2D_PENDING)
        io_.sleep(io_.context, 100000);
    return result;
}

G2DStatus HaswellRenderRing::stop()
{
    if (!started_) return G2D_OK;
    if (fault_) return G2D_DEVICE_LOST;
    if (pending_.sequence)
    {
        const G2DStatus result = wait(pending_);
        if (result != G2D_OK) return result;
    }
    write(kMode, kStop << 16 | kStop);
    G2DStatus result = idle_after_stop_request();
    if (result != G2D_OK) return result;
    write(kControl, 0);
    if (read(kControl) & 1) return lose(G2D_DEVICE_LOST);
    started_ = false;
    ring_    = nullptr;
    status_  = nullptr;
    return G2D_OK;
}
} // namespace gpu

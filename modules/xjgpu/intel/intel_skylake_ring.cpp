#include "intel_skylake_ring.h"

namespace gpu {
namespace {
// Skylake PRM Vol. 2c/6: BCS ring registers and ring-buffer scheduling.
constexpr uint32_t kTail = 0x22030, kHead = 0x22034, kStart = 0x22038, kControl = 0x2203c;
constexpr uint32_t kMode = 0x2209c, kHwStatusMask = 0x22098, kInterruptMask = 0x220a8;
constexpr uint32_t kGfxMode = 0x2229c;
constexpr uint32_t kStop = 1U << 8, kIdle = 1U << 9, kBypassFence = 1U << 1;
constexpr uint32_t kExeclistEnable = 1U << 15, kPpgttEnable = 1U << 9;
constexpr uint32_t kHeadOffset = 0x1ffffc;

bool same_ticket(G2DDriverFence a, G2DDriverFence b)
{
    return a.device_generation == b.device_generation && a.sequence == b.sequence;
}

void clean(const void *data, uint32_t bytes)
{
    const uintptr_t begin = uintptr_t(data) & ~uintptr_t(63);
    const uintptr_t end   = uintptr_t(data) + bytes;
    for (uintptr_t address = begin; address < end; address += 64)
        __asm__ volatile("clflush (%0)" : : "r"(address) : "memory");
    __asm__ volatile("mfence" : : : "memory");
}

bool valid_memory(const IntelGttAllocation &memory)
{
    return memory.memory.data && !(uintptr_t(memory.memory.data) & 4095) && memory.pages &&
           memory.memory.bytes >= uint64_t(memory.pages) * 4096 && !(memory.address & 4095) &&
           memory.address < (1ULL << 32) && uint64_t(memory.pages) * 4096 <= (1ULL << 32) - memory.address;
}
} // namespace

uint32_t SkylakeBltRing::read(uint32_t offset) const
{
    return io_.read(io_.context, offset);
}

void SkylakeBltRing::write(uint32_t offset, uint32_t value) const
{
    io_.write(io_.context, offset, value);
}

G2DStatus SkylakeBltRing::lose(G2DStatus status)
{
    fault_ = true;
    return status == G2D_TIMED_OUT ? status : G2D_DEVICE_LOST;
}

G2DStatus SkylakeBltRing::wait_register(uint32_t offset, uint32_t mask, uint32_t expected)
{
    const uint64_t began = io_.now(io_.context);
    while ((read(offset) & mask) != expected)
    {
        if (io_.now(io_.context) - began >= G2D_DEVICE_TIMEOUT_NS) return lose(G2D_TIMED_OUT);
        io_.sleep(io_.context, 100000);
    }
    return G2D_OK;
}

G2DStatus SkylakeBltRing::start(const IntelRegisterIo &io, const IntelGttAllocation &ring,
                                const IntelGttAllocation &status)
{
    if (started_) return G2D_BUSY;
    const uint64_t bytes = uint64_t(ring.pages) * 4096;
    if (!io.read || !io.write || !io.now || !io.sleep || !valid_memory(ring) || !valid_memory(status) ||
        bytes > 2U * 1024 * 1024 || (bytes & (bytes - 1)) || ring.address >= address_limit ||
        bytes > address_limit - ring.address ||
        (ring.address < status.address + uint64_t(status.pages) * 4096 && status.address < ring.address + bytes))
        return G2D_INVALID;
    // Gen9 GFX_MODE bit 15 enables Execlists and bit 9 selects PPGTT. Both
    // settings are boot-owned; this GGTT-only direct ring must reject either
    // mode and never toggle it while an unknown context could be active.
    const uint32_t mode_bits = io.read(io.context, kGfxMode) & (kExeclistEnable | kPpgttEnable);
    if (mode_bits || (io.read(io.context, kControl) & 1)) return G2D_BUSY;

    io_             = io;
    ring_           = static_cast<uint32_t *>(ring.memory.data);
    status_         = static_cast<volatile uint64_t *>(status.memory.data);
    ring_address_   = ring.address;
    status_address_ = status.address;
    bytes_          = uint32_t(bytes);
    tail_           = 0;
    mode_bits_      = mode_bits;
    sequence_       = 0;
    pending_ = completed_ = last_ticket_ = {};
    started_                             = true;
    fault_                               = false;

    write(kMode, (kStop << 16) | kStop);
    G2DStatus result = wait_register(kMode, kIdle, kIdle);
    if (result != G2D_OK) return result;
    *status_ = 0;
    clean(const_cast<const uint64_t *>(status_), 64);
    for (uint32_t i = 0; i < bytes_ / 4; ++i)
        ring_[i] = 0;
    clean(ring_, bytes_);
    write(kHwStatusMask, 0xffffffffU);
    write(kInterruptMask, 0xffffffffU); // The owner polls the fenced status word.
    write(kTail, 0);
    write(kHead, 0); // Legal only while this ring is disabled.
    write(kStart, uint32_t(ring_address_));
    const uint32_t control = (bytes_ - 4096) | 1;
    write(kControl, control);
    if ((read(kControl) & 0x1ff001) != control || read(kStart) != ring_address_) return lose(G2D_DEVICE_LOST);
    write(kMode, (kStop | kBypassFence) << 16);
    return (read(kMode) & (kStop | kBypassFence)) ? lose(G2D_DEVICE_LOST) : G2D_OK;
}

G2DStatus SkylakeBltRing::submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!ticket.sequence || !ticket.device_generation ||
        (ticket.device_generation == last_ticket_.device_generation && ticket.sequence <= last_ticket_.sequence) ||
        (count && !words) || (count & 1) || count > bytes_ / 8 - 20)
        return G2D_INVALID;
    const uintptr_t input = uintptr_t(words), input_bytes = uintptr_t(count) * 4;
    const uintptr_t ring_begin = uintptr_t(ring_), status_begin = uintptr_t(status_);
    if (count &&
        (input > ~uintptr_t(0) - input_bytes || (input < ring_begin + bytes_ && ring_begin < input + input_bytes) ||
         (input < status_begin + 4096 && status_begin < input + input_bytes)))
        return G2D_INVALID;
    if (pending_.sequence) return G2D_BUSY;
    if ((read(kGfxMode) & (kExeclistEnable | kPpgttEnable)) != mode_bits_ ||
        (read(kControl) & 0x1ff001) != ((bytes_ - 4096) | 1) || read(kStart) != ring_address_ || read(kTail) != tail_)
        return lose(G2D_DEVICE_LOST);
    const uint32_t head = read(kHead) & kHeadOffset;
    if (head >= bytes_) return lose(G2D_DEVICE_LOST);
    if (head != tail_ || !(read(kMode) & kIdle)) return G2D_BUSY;
    if (sequence_ == ~uint64_t(0)) return lose(G2D_DEVICE_LOST);

    // Gen9 MI_FLUSH_DW has five DWords. Append a NOOP when needed so the ring
    // tail remains QWord aligned, and publish the complete stream once.
    uint32_t        fence[6]{};
    IntelBltEncoder encoder(IntelGeneration::Skylake, fence, 6);
    G2DStatus       result = encoder.flush(status_address_, sequence_ + 1, true);
    if (result != G2D_OK) return result;
    const uint32_t fence_words  = encoder.count();
    const uint32_t pad_words    = (count + fence_words) & 1;
    const uint32_t stream_words = count + fence_words + pad_words;
    const uint32_t stream_bytes = stream_words * 4;
    const uint32_t padding      = stream_bytes > bytes_ - tail_ ? bytes_ - tail_ : 0;
    if (padding + stream_bytes > bytes_ - 64) return G2D_INVALID;
    if (padding)
    {
        for (uint32_t i = tail_ / 4; i < bytes_ / 4; ++i)
            ring_[i] = 0;
        clean(ring_ + tail_ / 4, padding);
    }
    const uint32_t position = padding ? 0 : tail_;
    // The device owner holds GT forcewake throughout this BCS stream. Gen9
    // MI_FORCE_WAKEUP targets the other render/media engines and is a two-DWord
    // masked request, not a one-DWord BCS wake instruction.
    for (uint32_t i = 0; i < count; ++i)
        ring_[position / 4 + i] = words[i];
    for (uint32_t i = 0; i < fence_words; ++i)
        ring_[position / 4 + count + i] = fence[i];
    if (pad_words) ring_[position / 4 + count + fence_words] = 0;
    clean(ring_ + position / 4, stream_bytes);
    tail_ = (position + stream_bytes) & (bytes_ - 1);
    ++sequence_;
    pending_ = last_ticket_ = ticket;
    submitted_at_           = io_.now(io_.context);
    write(kTail, tail_);
    if (read(kTail) != tail_)
    {
        lose(G2D_DEVICE_LOST);
        return G2D_PENDING; // The device may already have consumed the posted tail.
    }
    return G2D_OK;
}

G2DStatus SkylakeBltRing::poll(G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (ticket.sequence && same_ticket(ticket, completed_)) return G2D_OK;
    if (!ticket.sequence || !same_ticket(ticket, pending_)) return G2D_INVALID;
    clean(const_cast<const uint64_t *>(status_), 64);
    const uint64_t value = *status_;
    if (value > sequence_) return lose(G2D_DEVICE_LOST);
    const uint32_t head = read(kHead) & kHeadOffset;
    if (head >= bytes_ || (read(kGfxMode) & (kExeclistEnable | kPpgttEnable)) != mode_bits_ ||
        read(kStart) != ring_address_ || read(kTail) != tail_ || (read(kControl) & 0x1ff001) != ((bytes_ - 4096) | 1))
        return lose(G2D_DEVICE_LOST);
    if (value == sequence_ && head == tail_ && (read(kMode) & kIdle))
    {
        completed_ = pending_;
        pending_   = {};
        return G2D_OK;
    }
    return io_.now(io_.context) - submitted_at_ >= G2D_DEVICE_TIMEOUT_NS ? lose(G2D_TIMED_OUT) : G2D_PENDING;
}

G2DStatus SkylakeBltRing::wait(G2DDriverFence ticket)
{
    G2DStatus result;
    while ((result = poll(ticket)) == G2D_PENDING)
        io_.sleep(io_.context, 100000);
    return result;
}

G2DStatus SkylakeBltRing::stop()
{
    if (!started_) return G2D_OK;
    if (fault_) return G2D_DEVICE_LOST;
    if (pending_.sequence)
    {
        G2DStatus result = wait(pending_);
        if (result != G2D_OK) return result;
    }
    write(kMode, (kStop << 16) | kStop);
    G2DStatus result = wait_register(kMode, kIdle, kIdle);
    if (result != G2D_OK) return result;
    write(kControl, 0);
    if (read(kControl) & 1) return lose(G2D_DEVICE_LOST);
    started_ = false;
    ring_    = nullptr;
    status_  = nullptr;
    return G2D_OK;
}
} // namespace gpu

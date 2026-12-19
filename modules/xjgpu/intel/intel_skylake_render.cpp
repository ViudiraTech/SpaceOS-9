#include "intel_skylake_render.h"

namespace gpu {
namespace {
// Original Gen9 protocol from Intel SKL PRM: Vol. 6 pp. 15-20 (Execlists),
// Vol. 7 pp. 23-24 (five-cacheline logical ring context), Vol. 2d pp. 116-121
// (descriptors/CSB), Vol. 2c pp. 608-614 (ELSP), 741-742 (RESET_CTRL),
// 755-757 (GDRST), 892-894 (GFX_MODE), 1092-1094 (coherent L3 flush).
constexpr uint32_t kControl = 0x203c, kMode = 0x229c, kElsp = 0x2230, kExeclist = 0x2234;
constexpr uint32_t kReset = 0x20d0, kDeviceReset = 0x941c, kCsb = 0x2370, kCsbPointer = 0x23a0;
constexpr uint32_t kScheduling = (1U << 15) | (1U << 9), kQueueBusy = (3U << 14) | 0x1c;
constexpr uint32_t kContextBytes = 20 * 4096, kContextId = 1;
constexpr uint32_t kStall = 1U << 20, kDc = 1U << 5;
constexpr uint32_t kReadInvalidate = (1U << 11) | (1U << 10) | (1U << 3) | (1U << 2);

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
           allocation.address < (1ULL << 32) &&
           uint64_t(allocation.pages) * 4096 <= (1ULL << 32) - allocation.address &&
           uintptr_t(allocation.memory.data) <= ~uintptr_t(0) - uint64_t(allocation.pages) * 4096;
}

bool overlaps(const IntelGttAllocation &a, const IntelGttAllocation &b)
{
    return (a.address < b.address + uint64_t(b.pages) * 4096 && b.address < a.address + uint64_t(a.pages) * 4096) ||
           (uintptr_t(a.memory.data) < uintptr_t(b.memory.data) + uint64_t(b.pages) * 4096 &&
            uintptr_t(b.memory.data) < uintptr_t(a.memory.data) + uint64_t(a.pages) * 4096);
}
} // namespace

uint32_t SkylakeRenderQueue::read(uint32_t offset) const
{
    return io_.read(io_.context, offset);
}

void SkylakeRenderQueue::write(uint32_t offset, uint32_t value) const
{
    io_.write(io_.context, offset, value);
}

G2DStatus SkylakeRenderQueue::lose(G2DStatus status)
{
    fault_ = true;
    return status == G2D_TIMED_OUT ? status : G2D_DEVICE_LOST;
}

bool SkylakeRenderQueue::queue_idle() const
{
    return !(read(kExeclist) & kQueueBusy);
}

bool SkylakeRenderQueue::mode_valid() const
{
    return (read(kMode) & kScheduling) == (1U << 15);
}

G2DStatus SkylakeRenderQueue::wait_bits(uint32_t offset, uint32_t mask, uint32_t value)
{
    const uint64_t began = io_.now(io_.context);
    while ((read(offset) & mask) != value)
    {
        if (io_.now(io_.context) - began >= G2D_DEVICE_TIMEOUT_NS) return lose(G2D_TIMED_OUT);
        io_.sleep(io_.context, 100000);
    }
    return G2D_OK;
}

G2DStatus SkylakeRenderQueue::reset_idle()
{
    if (!queue_idle() || (read(kDeviceReset) & 0x3ff)) return lose(G2D_DEVICE_LOST);
    write(kReset, 0x00010001);
    G2DStatus result = wait_bits(kReset, 2, 2);
    if (result != G2D_OK) return result;
    // Ready is a clean context boundary, not authorization to cancel a newly
    // discovered firmware/foreign context. Recheck before requesting the reset.
    if (!queue_idle() || (!sequence_ && (read(kControl) & 1))) return lose(G2D_DEVICE_LOST);
    write(kDeviceReset, 2); // Render domain only; never full-GT or BCS reset.
    result = wait_bits(kDeviceReset, 2, 0);
    if (result != G2D_OK) return result;
    return ((read(kReset) & 3) || (read(kControl) & 1) || !queue_idle()) ? lose(G2D_DEVICE_LOST) : G2D_OK;
}

void SkylakeRenderQueue::initialize_context(uint32_t tail)
{
    auto *state = context_ + 4096 / 4;
    for (uint32_t i = 0; i < 0x50; ++i)
        state[i] = 0;
    state[1] = 0x1100101b; // Restore fourteen register pairs, force posted restore.
    const uint32_t registers[]{0x2244, 0x2034, 0x2030, 0x2038, 0x203c, 0x2168, 0x2140,
                               0x2110, 0x211c, 0x2114, 0x2118, 0x21c0, 0x21c4, 0x21c8};
    for (uint32_t i = 0; i < 14; ++i)
        state[2 + i * 2] = registers[i];
    // Inhibit only engine restore; each batch supplies all its rendering state.
    // Save is allowed. Synchronous head==tail switching must remain enabled.
    state[3]    = 0xffff0001;
    state[7]    = tail;
    state[9]    = uint32_t(ring_address_);
    state[11]   = (bytes_ - 4096) | 1;
    state[0x21] = 0x11001011;
    const uint32_t translation[]{0x23a8, 0x228c, 0x2288, 0x2284, 0x2280, 0x227c, 0x2278, 0x2274, 0x2270};
    for (uint32_t i = 0; i < 9; ++i)
        state[0x22 + i * 2] = translation[i]; // All PDPs zero, descriptor explicitly disables PPGTT.
    state[0x41] = 0x11000001;
    state[0x42] = 0x20c8;
    state[0x43] = rpcs_;
    state[0x44] = 0x61040001; // No mid-thread preemption or CSR surface; only completed batches retire.
}

G2DStatus SkylakeRenderQueue::start(const IntelRegisterIo &io, const IntelGttAllocation &ring,
                                    const IntelGttAllocation &context, const IntelGttAllocation &status,
                                    const IntelGen95Render *gen95)
{
    if (started_) return G2D_BUSY;
    const uint64_t bytes = uint64_t(ring.pages) * 4096;
    if (!io.read || !io.write || !io.now || !io.sleep || !memory(ring) || !memory(context) || !memory(status) ||
        bytes > 2U * 1024 * 1024 || (bytes & (bytes - 1)) || uint64_t(context.pages) * 4096 < kContextBytes ||
        overlaps(ring, context) || overlaps(ring, status) || overlaps(context, status) ||
        (gen95 && (!gen95->threads || gen95->threads > kGen95MaxThreads)))
        return G2D_INVALID;
    if ((io.read(io.context, kControl) & 1) || (io.read(io.context, kMode) & (1U << 9)) ||
        (io.read(io.context, kExeclist) & kQueueBusy) || (io.read(io.context, kReset) & 3) ||
        (io.read(io.context, kDeviceReset) & 0x3ff))
        return G2D_BUSY;
    io_              = io;
    ring_            = static_cast<uint32_t *>(ring.memory.data);
    context_         = static_cast<uint32_t *>(context.memory.data);
    status_          = static_cast<volatile uint64_t *>(status.memory.data);
    ring_address_    = ring.address;
    context_address_ = context.address;
    status_address_  = status.address;
    bytes_           = uint32_t(bytes);
    tail_            = 0;
    sequence_        = 0;
    csb_read_        = 5;
    pending_ = completed_ = last_ticket_ = {};
    fault_ = csb_seen_ = context_complete_ = false;
    rpcs_ = gen95 ? gen95->rpcs : 0x80048088;
    gen95_context_ = gen95 != nullptr;
    started_                               = true; // Every failure after a reset request retains owner storage.
    G2DStatus result                       = reset_idle();
    if (result != G2D_OK) return result;
    if (gen95)
    {
        result = configure_gen95_gt(*gen95);
        if (result != G2D_OK) return lose(result);
    }
    sqc_       = read(0xb118);
    mocs_pair_ = read(0xb020) & 0xffff;
    for (uint32_t i = 0; i < bytes_ / 4; ++i)
        ring_[i] = 0;
    for (uint32_t i = 0; i < kContextBytes / 4; ++i)
        context_[i] = 0;
    *status_ = 0;
    initialize_context(0);
    clean(ring_, bytes_);
    clean(context_, kContextBytes);
    clean(const_cast<const uint64_t *>(status_), 64);
    write(0x20a8, 0xffffffffU); // Polling owner: per-engine interrupts remain masked.
    write(kMode, 0x80008000);   // Scheduling model changes only AFTER the acknowledged Render reset.
    if (!mode_valid()) return lose(G2D_DEVICE_LOST);
    // Reset's sentinel is seven; normal CSB indices are zero through five.
    const uint32_t cursor = read(kCsbPointer) & 7;
    if (cursor != 7) return lose(G2D_DEVICE_LOST);
    write(kCsbPointer, (7U << 24) | (csb_read_ << 8));
    return G2D_OK;
}

G2DStatus SkylakeRenderQueue::configure_gen95_gt(const IntelGen95Render &profile)
{
    const GtWorkaround requested[]{
        {0x4090, (1U << 25) | (profile.kaby_lake ? 1U << 8 : 0U)}, // HDC invalidation and Kaby Lake TLB kill logic.
        {0x940c, 1U << 14}, // Keep the EU GA unit clock active.
        {0x4ab8, profile.early_kaby_lake ? 1U << 28 : 0U}, // Dynamic credit sharing before Kaby Lake C0.
    };
    for (uint32_t i = 0; i < 3; ++i)
    {
        const auto &wa = requested[i];
        if (!wa.added) continue;
        const uint32_t before = read(wa.offset);
        if (before == ~0U) return G2D_DEVICE_LOST;
        gen95_gt_[i] = {wa.offset, wa.added & ~before};
        if (!gen95_gt_[i].added) continue;
        write(wa.offset, before | wa.added);
        const uint32_t after = read(wa.offset);
        if (after == ~0U || (after & wa.added) != wa.added) return G2D_DEVICE_LOST;
    }
    return G2D_OK;
}

G2DStatus SkylakeRenderQueue::restore_gen95_gt()
{
    for (auto &wa : gen95_gt_)
    {
        if (!wa.added) continue;
        const uint32_t before = read(wa.offset);
        if (before == ~0U) return G2D_DEVICE_LOST;
        write(wa.offset, before & ~wa.added);
        if (read(wa.offset) & wa.added) return G2D_DEVICE_LOST;
        wa = {};
    }
    return G2D_OK;
}

G2DStatus SkylakeRenderQueue::consume_status()
{
    const uint32_t written = read(kCsbPointer) & 7;
    if (written == 7 && !csb_seen_) return G2D_OK;
    if (written > 5) return lose(G2D_DEVICE_LOST);
    const uint32_t previous = csb_read_;
    for (uint32_t seen = 0; csb_read_ != written; ++seen)
    {
        if (seen == 6) return lose(G2D_DEVICE_LOST);
        csb_read_            = (csb_read_ + 1) % 6;
        const uint32_t flags = read(kCsb + csb_read_ * 8), id = read(kCsb + csb_read_ * 8 + 4);
        csb_seen_ = true;
        if (flags & 1) continue; // On idle-to-active the remaining fields, including context ID, are undefined.
        if (id != kContextId || (flags & 0x1e6)) return lose(G2D_DEVICE_LOST); // No foreign/preempt/wait cases.
        if ((flags & 0x18) == 0x18) context_complete_ = true;
    }
    if (csb_read_ != previous) write(kCsbPointer, (7U << 24) | (csb_read_ << 8));
    return G2D_OK;
}

G2DStatus SkylakeRenderQueue::submit(const uint32_t *commands, uint32_t count, G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!ticket.sequence || !ticket.device_generation ||
        (ticket.device_generation == last_ticket_.device_generation && ticket.sequence <= last_ticket_.sequence) ||
        (count && !commands) || (count & 1) || count > bytes_ / 4 - 64)
        return G2D_INVALID;
    const uintptr_t input = uintptr_t(commands), input_bytes = uintptr_t(count) * 4;
    const uintptr_t ring = uintptr_t(ring_), context = uintptr_t(context_), status = uintptr_t(status_);
    if (count && (input > ~uintptr_t(0) - input_bytes || (input < ring + bytes_ && ring < input + input_bytes) ||
                  (input < context + kContextBytes && context < input + input_bytes) ||
                  (input < status + 4096 && status < input + input_bytes)))
        return G2D_INVALID;
    if (pending_.sequence) return G2D_BUSY;
    if (!mode_valid() || !queue_idle()) return lose(G2D_DEVICE_LOST);
    G2DStatus result = consume_status();
    if (result != G2D_OK) return result;
    if (sequence_ == ~uint64_t(0)) return lose(G2D_DEVICE_LOST);
    uint32_t fence[12];
    result = intel_skylake_render_fence(status_address_, sequence_ + 1, fence, 12);
    if (result != G2D_OK) return result;
    // Context restore is inhibited, so explicitly establish UC table index 1
    // and a documented 256 KiB URB / 512 KiB all-client GT2 L3 allocation. Drain
    // coherent firmware lines too before changing allocation; preserve all other
    // SQC bits and MOCS entry zero. LRI accesses use the command stream, not CPU
    // MMIO writes to context-specific registers with no context active.
    const uint32_t prefix[24]{0,          0x11000001,
                              0xb118,     sqc_ | (1U << 21),
                              0x7a000004, kStall | kDc | kReadInvalidate,
                              0,          0,
                              0,          0,
                              0x7a000004, kStall | kDc,
                              0,          0,
                              0,          0,
                              0,          0x11000005,
                              0xc804,     1,
                              0xb020,     mocs_pair_ | (0x10U << 16),
                              0x7034,     0x80000140};
    uint32_t       n = 0;
    for (uint32_t word : prefix)
        ring_[n++] = word;
    if (gen95_context_)
    {
        // Masked writes for GPGPU flow control, instruction shootdown and
        // non-coherent HDC/context-save operation. Preserve other fields.
        ring_[n++] = 0;
        ring_[n++] = 0x11000003;
        ring_[n++] = 0xe4f0;
        ring_[n++] = 0x81008100;
        ring_[n++] = 0x7300;
        ring_[n++] = 0x80308030;
    }
    for (uint32_t i = 0; i < count; ++i)
        ring_[n++] = commands[i];
    for (uint32_t word : fence)
        ring_[n++] = word;
    tail_ = n * 4;
    initialize_context(tail_);
    clean(ring_, tail_);
    clean(context_ + 4096 / 4, 0x50 * 4);
    ++sequence_;
    pending_ = last_ticket_ = ticket;
    context_complete_       = false;
    submitted_at_           = io_.now(io_.context);
    // The fourth write is the sole publication point. Both unused descriptor
    // DWords must be written. Force Restore avoids a stale cached same-LRCA
    // head; legacy 32-bit, privilege=0 selects GGTT, with no SVM/page faults.
    write(kElsp, 0);
    write(kElsp, 0);
    write(kElsp, kContextId);
    write(kElsp, uint32_t(context_address_) | 0x0d);
    if (!mode_valid()) lose(G2D_DEVICE_LOST);
    return G2D_PENDING; // No ELSP readback exists; accepted work is never CPU-replayed.
}

G2DStatus SkylakeRenderQueue::poll(G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (ticket.sequence && same_ticket(ticket, completed_)) return G2D_OK;
    if (!ticket.sequence || !same_ticket(ticket, pending_)) return G2D_INVALID;
    if (!mode_valid()) return lose(G2D_DEVICE_LOST);
    G2DStatus result = consume_status();
    if (result != G2D_OK) return result;
    clean(const_cast<const uint64_t *>(status_), 64);
    const uint64_t value = *status_;
    if (value > sequence_) return lose(G2D_DEVICE_LOST);
    // A post-sync store may precede context save and CSB publication. Until all
    // three conditions hold, neither this context nor its state/ring is reusable.
    if (value == sequence_ && context_complete_ && queue_idle())
    {
        completed_ = pending_;
        pending_   = {};
        return G2D_OK;
    }
    return io_.now(io_.context) - submitted_at_ >= G2D_DEVICE_TIMEOUT_NS ? lose(G2D_TIMED_OUT) : G2D_PENDING;
}

G2DStatus SkylakeRenderQueue::wait(G2DDriverFence ticket)
{
    G2DStatus result;
    while ((result = poll(ticket)) == G2D_PENDING)
        io_.sleep(io_.context, 100000);
    return result;
}

G2DStatus SkylakeRenderQueue::stop()
{
    if (!started_) return G2D_OK;
    if (fault_) return G2D_DEVICE_LOST;
    if (pending_.sequence)
    {
        const G2DStatus result = wait(pending_);
        if (result != G2D_OK) return result;
    }
    if (!mode_valid() || !queue_idle()) return lose(G2D_DEVICE_LOST);
    G2DStatus result = consume_status();
    if (result == G2D_OK) result = reset_idle(); // Discard the last cached context before unpinning its GGTT pages.
    if (result != G2D_OK) return result;
    if (gen95_context_)
    {
        result = restore_gen95_gt();
        if (result != G2D_OK) return lose(result);
    }
    started_ = false;
    ring_ = context_ = nullptr;
    status_          = nullptr;
    return G2D_OK;
}
} // namespace gpu

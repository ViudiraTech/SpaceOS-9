#include "vmware_svga.h"
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
#include <graphics/diagnostic_log.h>
#endif

extern void write_serial_fmt(const char *, ...);

namespace gpu {
namespace {
struct CommandHeader
{
    volatile uint32_t status, error_offset;
    uint64_t          id;
    uint32_t          flags, length;
    uint64_t          address;
    uint32_t          offset, dx_context, zero[6];
};
static_assert(sizeof(CommandHeader) == 64, "SVGA command-buffer wire header");
constexpr uint32_t kCommandBytes = 64 * 1024;
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
// Only the instrumented product module enables this. The graphics executor
// serializes all render submissions and polls for its single native owner.
struct NativeRenderObservation
{
    const VmwareSvga *owner;
    uint64_t command_id, kick_ns, first_poll_ns, header_missing_ns, header_seen_ns, fence_missing_ns, fence_seen_ns;
    uint32_t polls;

    void observe(uint64_t begin, uint32_t header, bool reached)
    {
        if (!polls++) first_poll_ns = begin;
        if (!header) header_missing_ns = begin;
        if (!reached) fence_missing_ns = begin;
        if ((header == 1 && !header_seen_ns) || (reached && !fence_seen_ns))
        {
            const uint64_t end = gpu_now_ns();
            if (header == 1 && !header_seen_ns) header_seen_ns = end;
            if (reached && !fence_seen_ns) fence_seen_ns = end;
        }
    }
};
NativeRenderObservation observation{};
#endif
} // namespace

uint32_t VmwareSvga::device_capability(uint32_t index) const
{
    if (!healthy_ || !(capabilities_ & 0x08000000U)) return 0;
    write(52, index);
    return read(52);
}

G2DStatus VmwareSvga::device_command(uint32_t enable)
{
    if (!device_commands_.data || device_pending_ || command_id_ == uint64_t(-1)) return G2D_DEVICE_LOST;
    auto *header    = static_cast<CommandHeader *>(device_commands_.data);
    *header         = {};
    header->id      = ++command_id_;
    header->flags   = 1; // No interrupt; bootstrap and runtime use bounded polling.
    header->length  = 12;
    header->address = device_commands_.physical + sizeof(CommandHeader);
    auto *words     = reinterpret_cast<uint32_t *>(header + 1);
    words[0]        = 1; // Device-context START_STOP_CONTEXT, not an SVGA3D packet.
    words[1]        = enable;
    words[2]        = 0; // Native queue zero.
    device_pending_ = true;
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    write(49, uint32_t(device_commands_.physical >> 32));
    write(48, uint32_t(device_commands_.physical) | 0x3f); // Device context in low address bits.
    const uint64_t start = gpu_now_ns();
    while (__atomic_load_n(&header->status, __ATOMIC_ACQUIRE) == 0)
    {
        if (gpu_now_ns() - start >= G2D_DEVICE_TIMEOUT_NS) return G2D_TIMED_OUT;
        gpu_sleep_ns(100000);
    }
    device_pending_ = false;
    if (header->status != 1)
    {
        write_serial_fmt("gpu svga: device command status=%u offset=%u\n", header->status, header->error_offset);
        return G2D_DEVICE_LOST;
    }
    return G2D_OK;
}

G2DStatus VmwareSvga::start_command_queue()
{
    if (!healthy_) return G2D_DEVICE_LOST;
    if (native_started_ || device_commands_.data) return G2D_BUSY;
    if (!(capabilities_ & 0x01000000U) || !(fifo_.capabilities() & 1)) return G2D_UNSUPPORTED;
    if (pending_fence_) return G2D_BUSY;
    G2DStatus status = gpu_dma_allocate(4096, &device_commands_);
    if (status == G2D_OK) status = gpu_dma_allocate(sizeof(CommandHeader) + kCommandBytes + 8, &native_commands_);
    if (status == G2D_OK) status = gpu_dma_allocate(4096, &recovery_commands_);
    if (status != G2D_OK)
    {
        // No address has reached the device on this path.
        gpu_dma_release(&device_commands_);
        gpu_dma_release(&native_commands_);
        gpu_dma_release(&recovery_commands_);
        return status;
    }
    native_started_ = true; // Any failed/ambiguous activation pins both allocations.
    status          = device_command(1);
    if (status != G2D_OK) native_fault_ = true;
    return status;
}

G2DStatus VmwareSvga::submit_context(const uint32_t *words, uint32_t count, uint32_t context, G2DDriverFence ticket,
                                     bool render_only)
{
    if (!healthy_ || native_fault_) return G2D_DEVICE_LOST;
    if (!native_started_) return G2D_UNSUPPORTED;
    if (pending_fence_ || native_pending_) return G2D_BUSY;
    if (!words || !count || count > kCommandBytes / 4) return G2D_INVALID;
    if (command_id_ == uint64_t(-1)) return G2D_DEVICE_LOST;
    auto *header       = static_cast<CommandHeader *>(native_commands_.data);
    *header            = {};
    header->id         = ++command_id_;
    header->flags      = context == uint32_t(-1) ? 1 : 3; // NO_IRQ and optionally DX_CONTEXT.
    header->dx_context = context == uint32_t(-1) ? 0 : context;
    header->length     = (count + 2) * 4;
    header->address    = native_commands_.physical + sizeof(CommandHeader);
    auto *stream       = reinterpret_cast<uint32_t *>(header + 1);
    for (uint32_t i = 0; i < count; ++i)
        stream[i] = words[i];
    uint32_t fence = ++next_fence_;
    if (!fence) fence = ++next_fence_;
    stream[count]     = 30;
    stream[count + 1] = fence;
    pending_fence_    = fence;
    pending_ticket_   = ticket;
    native_pending_   = true;
    native_async_     = render_only;
    submitted_id_     = header->id;
    submitted_bytes_  = header->length;
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    write(49, uint32_t(native_commands_.physical >> 32));
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
    if (render_only) observation = {this, submitted_id_, gpu_now_ns(), 0, 0, 0, 0, 0, 0};
#endif
    write(48, uint32_t(native_commands_.physical));
    return G2D_PENDING;
}

G2DStatus VmwareSvga::poll_context(G2DDriverFence ticket)
{
    if (ticket.device_generation != pending_ticket_.device_generation || ticket.sequence != pending_ticket_.sequence)
        return G2D_INVALID;
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
    const bool timed = native_async_ && observation.owner == this && observation.command_id == submitted_id_;
    const uint64_t poll_started = timed ? gpu_now_ns() : 0;
#endif
    auto    *header = static_cast<CommandHeader *>(native_commands_.data);
    uint32_t status = __atomic_load_n(&header->status, __ATOMIC_ACQUIRE);
    if (!status)
    {
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
        if (timed) observation.observe(poll_started, status, int32_t(fifo_.fence() - pending_fence_) >= 0);
#endif
        return G2D_PENDING;
    }
    if (status != 1)
    {
        write_serial_fmt("gpu svga: command status=%u offset=%u id=%llu\n", status, header->error_offset,
                         (unsigned long long)header->id);
        const auto *body = reinterpret_cast<const uint32_t *>(header + 1);
        if (header->error_offset < header->length && !(header->error_offset & 3))
            write_serial_fmt("gpu svga: rejected opcode=%u bytes=%u\n", body[header->error_offset / 4], header->length);
        native_fault_ = true;
        healthy_      = false;
        return G2D_DEVICE_LOST;
    }
    const bool reached = int32_t(fifo_.fence() - pending_fence_) >= 0;
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
    if (timed) observation.observe(poll_started, status, reached);
#endif
    if (!reached) return G2D_PENDING;
    __atomic_thread_fence(__ATOMIC_ACQUIRE);
    native_pending_ = false;
    native_async_   = false;
    pending_fence_  = 0;
    pending_ticket_ = {};
#ifdef XJ380_SVGA_TIMING_EXPERIMENT
    if (timed)
    {
        const auto &t = observation;
        graphics_diagnostics_printf("SVGA_RENDER gen=%llu seq=%llu kick_ns=%llu first_poll_ns=%llu "
                                    "header_missing_ns=%llu header_seen_ns=%llu fence_missing_ns=%llu fence_seen_ns=%llu "
                                    "done_ns=%llu polls=%u\n",
                                    (unsigned long long)ticket.device_generation, (unsigned long long)ticket.sequence,
                                    (unsigned long long)t.kick_ns, (unsigned long long)t.first_poll_ns,
                                    (unsigned long long)t.header_missing_ns, (unsigned long long)t.header_seen_ns,
                                    (unsigned long long)t.fence_missing_ns, (unsigned long long)t.fence_seen_ns,
                                    (unsigned long long)gpu_now_ns(), t.polls);
    }
#endif
    return G2D_OK;
}

G2DStatus VmwareSvga::execute_context(const uint32_t *words, uint32_t count, uint32_t context)
{
    const G2DDriverFence ticket{uint64_t(-3), uint64_t(next_fence_) + 1};
    G2DStatus            status = submit_context(words, count, context, ticket);
    if (status != G2D_PENDING) return status;
    // Resource protocols use this synchronous entry point. Their CPU-side
    // journal may be ambiguous after an error; only asynchronous render batches
    // are eligible for the independently fenced parser-error recovery.
    native_async_            = false;
    const uint64_t     start = gpu_now_ns();
    // Short command buffers often complete before a scheduler tick. Poll for
    // at most 100 us per submission, then use the ordinary yielding timeout
    // path; a slow host must never turn this into an unbounded busy wait.
    constexpr uint64_t kInitialPollBudgetNs = 100000ULL;
    do
    {
        status = poll(ticket);
        if (status == G2D_PENDING)
        {
            if (gpu_now_ns() - start >= G2D_DEVICE_TIMEOUT_NS)
            {
                native_fault_ = true;
                healthy_      = false;
                return G2D_TIMED_OUT;
            }
            if (gpu_now_ns() - start < kInitialPollBudgetNs)
                __asm__ volatile("pause");
            else
                gpu_sleep_ns(100000);
        }
    } while (status == G2D_PENDING);
    return status;
}

G2DStatus VmwareSvga::stop_command_queue()
{
    if (!native_started_) return G2D_OK;
    const G2DStatus pending = quiesce_pending();
    if (pending != G2D_OK) return pending;
    // Never infer DMA safety from a caller timeout or a FIFO-only drain.
    if (native_fault_ || native_pending_ || pending_fence_ || recovery_started_ || recovery_failed_)
        return G2D_DEVICE_LOST;
    G2DStatus status = device_command(0);
    if (status != G2D_OK)
    {
        native_fault_ = true;
        return status;
    }
    native_started_ = false;
    gpu_dma_release(&native_commands_);
    gpu_dma_release(&recovery_commands_);
    gpu_dma_release(&device_commands_);
    return G2D_OK;
}

G2DStatus VmwareSvga::quiesce_pending()
{
    if (!native_started_) return G2D_OK;
    // A timed-out resource protocol call has no CPU-side completion journal;
    // do not resume its cleanup simply because its DMA header later changes.
    if (native_fault_ || !healthy_) return recover_pending();
    if (!native_pending_) return pending_fence_ ? G2D_BUSY : G2D_OK;
    if (!pending_fence_ || !native_commands_.data) return G2D_DEVICE_LOST;
    // A core render timeout leaves the accepted batch owned by this transport.
    // Retire it only after both header completion and its ordered GPU fence.
    const G2DStatus status = poll_context(pending_ticket_);
    if (status == G2D_DEVICE_LOST) return recover_pending();
    return status == G2D_PENDING ? G2D_BUSY : status;
}

G2DStatus VmwareSvga::recover_pending()
{
    // COMMAND_ERROR returns command-buffer ownership but does not retire the
    // preceding GPU draws. Keep that DMA, the failed ticket and every MOB pinned
    // while an independent buffer establishes a later, ordered GPU fence.
    if (!native_pending_ || !native_async_ || !pending_fence_ || device_pending_ || recovery_failed_ ||
        !native_commands_.data || !recovery_commands_.data || !device_commands_.data)
        return G2D_DEVICE_LOST;
    const auto *failed = static_cast<const CommandHeader *>(native_commands_.data);
    if (__atomic_load_n(&failed->status, __ATOMIC_ACQUIRE) != 3 || failed->id != submitted_id_ ||
        failed->length != submitted_bytes_ || submitted_bytes_ < 12 ||
        failed->address != native_commands_.physical + sizeof(CommandHeader) || (failed->error_offset & 3) ||
        failed->error_offset >= submitted_bytes_ - 8 || (fifo_.progress() != G2D_OK && fifo_.progress() != G2D_PENDING))
        return G2D_DEVICE_LOST;
    auto *header = static_cast<CommandHeader *>(recovery_commands_.data);
    if (!recovery_started_)
    {
        if (command_id_ >= uint64_t(-2)) return G2D_DEVICE_LOST;
        // START_STOP_CONTEXT re-enables processing after a parser error. Its
        // acknowledgement alone never authorizes resource destruction or free.
        const G2DStatus status = device_command(1);
        if (status != G2D_OK)
        {
            recovery_failed_ = true;
            return status;
        }
        *header    = {};
        header->id = recovery_id_ = ++command_id_;
        header->flags             = 1;
        header->length            = 8;
        header->address           = recovery_commands_.physical + sizeof(CommandHeader);
        auto *words               = reinterpret_cast<uint32_t *>(header + 1);
        recovery_fence_           = ++next_fence_;
        if (!recovery_fence_) recovery_fence_ = ++next_fence_;
        words[0]             = 30;
        words[1]             = recovery_fence_;
        recovery_started_    = true;
        recovery_started_ns_ = gpu_now_ns();
        __atomic_thread_fence(__ATOMIC_SEQ_CST);
        write(49, uint32_t(recovery_commands_.physical >> 32));
        write(48, uint32_t(recovery_commands_.physical));
    }
    const uint32_t status = __atomic_load_n(&header->status, __ATOMIC_ACQUIRE);
    if (status && (status != 1 || header->id != recovery_id_ || header->length != 8 ||
                   header->address != recovery_commands_.physical + sizeof(CommandHeader)))
    {
        recovery_failed_ = true;
        return G2D_DEVICE_LOST;
    }
    if (!status || int32_t(fifo_.fence() - recovery_fence_) < 0)
    {
        if (gpu_now_ns() - recovery_started_ns_ < G2D_DEVICE_TIMEOUT_NS) return G2D_BUSY;
        recovery_failed_ = true;
        write_serial_fmt("gpu svga: recovery fence timeout; all native DMA and MOBs retained\n");
        return G2D_TIMED_OUT;
    }
    __atomic_thread_fence(__ATOMIC_ACQUIRE);
    write_serial_fmt("gpu svga: parser-error batch retired id=%llu offset=%u recovery_fence=%u\n",
                     (unsigned long long)submitted_id_, failed->error_offset, recovery_fence_);
    native_pending_ = native_async_ = native_fault_ = recovery_started_ = false;
    pending_fence_ = recovery_fence_ = 0;
    pending_ticket_                  = {};
    healthy_                         = true;
    return G2D_OK;
}
} // namespace gpu

// GSP allocations and GPFIFO submission for a dedicated copy engine.
#include "copy_channel.h"

#include <graphics/diagnostic_log.h>

#include "rm.h"

namespace gpu::nvidia {
namespace {
constexpr uint32_t kClient = 0xc1220000, kDeviceHandle = kClient + 1, kVasHandle = kClient + 2;
constexpr uint32_t kVideoHandle = kClient + 3, kChannelHandle = kClient + 4, kEngineHandle = kClient + 5;
constexpr uint32_t kGraphicsCopyMask = 0x1040d8;
constexpr uint32_t kCopyPhysicalCaps = 0x20802a07;
constexpr uint32_t kRmInvalidCommand = 0x24, kRmNotSupported = 0x56;
constexpr uint8_t kCopyCapsGraphics = 0x01, kCopyCapsSystemMemory = 0x20;
constexpr uint32_t kChannelId = 8;
constexpr uint32_t kSurfaceOffset = 0x8000, kMinVideoBytes = 0x10000;
constexpr uint32_t kPushOffset = kPageBytes, kPushBytes = 128 * 1024;
constexpr uint32_t kStagingOffset = kPushOffset + kPushBytes;
constexpr uint32_t kSemaphoreOffset = kStagingOffset + kCopyStagingBytes;
constexpr uint32_t kMemoryBytes = kSemaphoreOffset + kPageBytes;
constexpr uint64_t kCopyTimeoutNs = 2000000000ULL, kCopyPollNs = 50000;
static_assert(kMemoryBytes <= kCopyVideoVa - kCopySystemVa);

bool wait_for_progress(uint64_t started)
{
    const uint64_t elapsed = gpu_now_ns() - started;
    if (elapsed >= kCopyTimeoutNs) return false;
    const uint64_t remaining = kCopyTimeoutNs - elapsed;
    gpu_sleep_ns(remaining < kCopyPollNs ? remaining : kCopyPollNs);
    return gpu_now_ns() - started < kCopyTimeoutNs;
}

// NV2080_CTRL_CE_GET_CAPS_V2_PARAMS is also the physical control's payload.
struct CopyEngineCaps
{
    uint32_t engine;
    uint8_t caps[2], reserved[2];
};
static_assert(sizeof(CopyEngineCaps) == 8 && __builtin_offsetof(CopyEngineCaps, caps) == 4);

BootResult find_engine(GspRm &rm, const GspSession &session, const BootRegisters &io,
                       uint32_t &engine, uint32_t &engine_runlist)
{
    if (!session.internal_client || !session.internal_subdevice)
        return {"copy-internal-handles", G2D_UNSUPPORTED};
    FifoTopology topology;
    const BootResult result = rm.fifo_topology("copy-fifo-table", topology);
    if (result.status != G2D_OK) return result;

    // GA10x/AD10x allow CE0/1 to share graphics. TU10x/TU11x use the
    // runlist entries below to rule out shared graphics channels.
    const uint32_t graphics_mask = session.architecture == GspArchitecture::Blackwell
                                       ? io.read32(io.context, kGraphicsCopyMask) :
                                   session.architecture == GspArchitecture::Turing ? 0 : 3;
    if (graphics_mask == 0xffffffffU) return {"copy-graphics-mask", G2D_DEVICE_LOST};
    bool first_candidate = true;
    for (uint32_t i = 0; i < topology.count; ++i)
    {
        const auto &[type, runlist, host_driven] = topology.routes[i];
        if (!host_driven || type < 9 || type > 28 || runlist >= 0x7f) continue;
        const uint32_t index = type - 9;
        if (graphics_mask & (1U << index)) continue;
        // Avoid a graphics runlist, whose channels need a graphics context.
        bool graphics = false;
        for (uint32_t j = 0; j < topology.count; ++j)
        {
            const auto &peer = topology.routes[j];
            graphics |= peer.runlist == runlist && peer.engine_type >= 1 && peer.engine_type <= 8;
        }
        if (graphics) continue;

        const uint32_t candidate = index < 10 ? 9 + index : 0x34 + index - 10;
        CopyEngineCaps caps{candidate, {}, {}};
        const auto physical = rm.control("copy-engine-caps", session.internal_client, session.internal_subdevice,
                                         kCopyPhysicalCaps, &caps, sizeof(caps), true);
        // An older firmware may lack this control. Preserve the topology-based
        // choice only if it explicitly rejected the first query as unknown.
        const bool legacy = first_candidate && physical.rpc_acknowledged && physical.detail == kRmInvalidCommand;
        first_candidate = false;
        if (!legacy)
        {
            if (physical.status != G2D_OK)
            {
                if (physical.rpc_acknowledged && physical.detail == kRmNotSupported) continue;
                return physical;
            }
            // The directional flags indicate enhanced performance. The
            // SYSMEM bit is what permits the DMA upload and readback paths.
            if ((caps.caps[0] & (kCopyCapsGraphics | kCopyCapsSystemMemory)) != kCopyCapsSystemMemory) continue;
        }
        engine = candidate;
        engine_runlist = runlist;
        return result;
    }
    return {"copy-engine-select", G2D_UNSUPPORTED, graphics_mask};
}

BootResult open_client(GspRm &rm, bool &client_created, VideoAllocation &video, uint64_t bytes, uint32_t alignment)
{
    RootParams root{};
    root.client = kClient;
    root.pid = 0xffffffffU;
    memcpy(root.name, "XJ380 CE", sizeof("XJ380 CE"));
    BootResult result = rm.allocate("copy-client", 0, kClient, kClassRoot, &root, sizeof(root));
    if (result.status != G2D_OK) return result;
    client_created = true;
    DeviceParams device{};
    device.share = kClient;
    result = rm.allocate("copy-device", kClient, kDeviceHandle, kClassDevice, &device, sizeof(device));
    if (result.status != G2D_OK) return result;

    VasParams vas{};
    vas.flags = 1U << 3; // externally owned page directory
    result = rm.allocate("copy-vaspace", kDeviceHandle, kVasHandle, kClassVas, &vas, sizeof(vas));
    if (result.status != G2D_OK) return result;

    video.type = 6; // NVOS32_TYPE_DMA
    video.flags = 0x100; // enforce requested allocation alignment
    video.attr = 2U << 27; // contiguous video memory, pitch layout
    video.size = bytes;
    video.alignment = alignment;
    video.numa_node = 0xffffffffU;
    return rm.allocate("copy-video-alloc", kDeviceHandle, kVideoHandle, kClassVideoMemory,
                       &video, sizeof(video), true);
}

BootResult configure_channel(GspRm &rm, const GspSession &session, uint32_t engine, uint32_t runlist,
                             uint64_t video_offset, uint64_t pdb, uint64_t userd, const GpuDmaBuffer &method_buffer,
                             uint32_t methods, bool &pdb_published, uint32_t &token)
{
    const bool blackwell = session.architecture == GspArchitecture::Blackwell;

    // Publish the external directory before constructing any channel RAMFC.
    pdb_published = true;
    BootResult result = rm.set_page_directory("copy-set-pdb", kDeviceHandle, kVasHandle, pdb, blackwell ? 2 : 4);
    if (result.status != G2D_OK) return result;

    ChannelParams channel{};
    channel.gpfifo = kCopySystemVa;
    channel.entries = kFifoEntries;
    channel.flags = (1U << 6) | (1U << 7) | (1U << 21) |
                    ((kChannelId / kChannelsPerUserdPage) << 12) | ((kChannelId % kChannelsPerUserdPage) << 8);
    channel.vas = kVasHandle;
    channel.engine = engine;
    channel.channel_id = kChannelId;
    channel.instance = {video_offset, kPageBytes, kVideoAperture, 1};
    channel.ramfc = {video_offset, 0x200, kVideoAperture, 1};
    channel.userd = {userd, 0x200, kSystemAperture, 0};
    channel.methods = {method_buffer.physical, methods, kSystemAperture, 0};
    channel.internal_flags = (1U << 2) | (1U << 4); // no error/ECC notifier, user privilege
    const uint32_t fifo_class = fifo_object_class(session.architecture);
    result = rm.allocate("copy-channel", kDeviceHandle, kChannelHandle, fifo_class, &channel, sizeof(channel));
    if (result.status != G2D_OK) return result;
    uint32_t bind = engine;
    result = rm.control("copy-bind", kClient, kChannelHandle, kBind, &bind, sizeof(bind));
    if (result.status != G2D_OK) return result;
    const uint32_t copy_class = copy_object_class(session.architecture);
    result = rm.allocate("copy-object", kChannelHandle, kEngineHandle, copy_class);
    if (result.status != G2D_OK) return result;

    uint32_t vector = 0xffffffffU;
    result = rm.control("copy-submit-token", kClient, kChannelHandle, kGetSubmitToken, &vector, sizeof(vector), true);
    if (result.status != G2D_OK) return result;
    token = channel_submit_token(session.architecture, runlist, kChannelId);
    // GSP can report the internal channel vector. The PCI doorbell also
    // needs the selected runlist on the bare-metal host.
    if (vector != kChannelId && vector != token) return {"copy-submit-vector", G2D_DEVICE_LOST, vector};
    uint8_t schedule[2]{1, 0};
    return rm.control("copy-schedule", kClient, kChannelHandle, kSchedule, schedule, sizeof(schedule));
}

} // namespace

uint8_t *CopyStaging::span(uint32_t offset, uint32_t &length) const
{
    if (data) return data + offset;
    const auto &chunk = chunks[offset / kCopyTransferChunkBytes];
    const uint32_t within = offset % kCopyTransferChunkBytes;
    const uint32_t available = uint32_t(chunk.bytes) - within;
    if (length > available) length = available;
    return static_cast<uint8_t *>(chunk.data) + within;
}

void CopyStaging::write(uint32_t offset, const uint8_t *source, uint32_t length) const
{
    while (length)
    {
        uint32_t chunk_bytes = length;
        auto *target = span(offset, chunk_bytes);
        memcpy(target, source, chunk_bytes);
        offset += chunk_bytes;
        source += chunk_bytes;
        length -= chunk_bytes;
    }
}

void CopyStaging::read(uint8_t *target, uint32_t offset, uint32_t length) const
{
    while (length)
    {
        uint32_t chunk_bytes = length;
        const auto *source = span(offset, chunk_bytes);
        memcpy(target, source, chunk_bytes);
        target += chunk_bytes;
        offset += chunk_bytes;
        length -= chunk_bytes;
    }
}

bool CopyChannel::allocate_transfer(uint32_t bytes)
{
    if (gpu_dma_allocate(bytes, &transfer_[0]) == G2D_OK)
    {
        transfer_count_ = 1;
        transfer_bytes_ = bytes;
        return true;
    }
    if (bytes <= kCopyTransferChunkBytes) return false;

    for (uint32_t remaining = bytes; remaining;)
    {
        const uint32_t chunk = remaining < kCopyTransferChunkBytes ? remaining : kCopyTransferChunkBytes;
        if (gpu_dma_allocate(chunk, &transfer_[transfer_count_]) != G2D_OK)
        {
            release_transfer();
            return false;
        }
        ++transfer_count_;
        remaining -= chunk;
    }
    transfer_bytes_ = bytes;
    return true;
}

void CopyChannel::release_transfer()
{
    while (transfer_count_)
        gpu_dma_release(&transfer_[--transfer_count_]);
    transfer_bytes_ = 0;
}

BootResult CopyChannel::open(const BootRegisters &io, GspSession &session, uint64_t video_bytes, uint32_t arena_alignment,
                             CopyPages scanout, uint64_t transfer_bytes)
{
    if (active_ || client_ || published_) return {"copy-channel-open", G2D_BUSY, 0, nullptr, published_};
    if (session.transport_failed) return {"copy-rm-unsynchronized", G2D_DEVICE_LOST};
    if (session.fault_event) return {"gsp-fault", G2D_DEVICE_LOST, session.fault_event};
    const CopyPageFormat format = session.architecture == GspArchitecture::Blackwell ? CopyPageFormat::Ver3 :
                                  CopyPageFormat::Ver2;
    const uint32_t tables_bytes = copy_page_table_bytes(video_bytes, scanout.bytes, format);
    if (!tables_bytes || !io.read32 || !io.write32 || !session.vram_bytes ||
        transfer_bytes > kMaxCopyTransferBytes ||
        arena_alignment < kPageBytes || arena_alignment > (2U << 20) ||
        (arena_alignment & (arena_alignment - 1)))
        return {"copy-channel-open", G2D_INVALID};
    if (scanout.bytes && (!session.console_bytes || scanout.physical < session.console_base ||
        scanout.physical - session.console_base >= session.console_bytes ||
        scanout.bytes > session.console_bytes - (scanout.physical - session.console_base)))
        return {"copy-console-bounds", G2D_UNSUPPORTED};
    io_ = io;
    session_ = &session;
    failure_ = {"copy-channel", G2D_OK};
    video_ = {};
    put_ = next_ = pending_ = 0;
    GspRm rm(session, io, kClient);
    const auto fail = [&](BootResult result) {
        // Keep the failing stage and report whether RM still owns the pages.
        close();
        result.published = published_;
        return result;
    };

    BootResult result = find_engine(rm, session, io, engine_, runlist_);
    if (result.status != G2D_OK) return fail(result);
    // Preserve the same alignment for the shared arena's physical and GPU virtual addresses.
    const uint64_t surface_offset = kSurfaceOffset + ((kCopyVideoVa - kSurfaceOffset) & (arena_alignment - 1));
    const uint64_t extent = surface_offset + video_bytes;
    const uint64_t allocation = extent < kMinVideoBytes ? kMinVideoBytes : extent;
    VideoAllocation video{};
    result = open_client(rm, client_, video, allocation, arena_alignment);
    if (result.status != G2D_OK) return fail(result);
    if ((video.offset & (arena_alignment - 1)) || ((video.attr >> 27) & 3) != 2 ||
        ((video.attr >> 25) & 3) != 0 || ((video.attr >> 16) & 3) != 0 ||
        video.size < allocation || video.offset >= session.vram_bytes ||
        video.size > session.vram_bytes - video.offset)
        return fail({"copy-video-range", G2D_DEVICE_LOST, uint32_t(video.offset >> 12)});
    if (session.console_bytes && video.offset < session.console_base + session.console_bytes &&
        session.console_base < video.offset + video.size)
        return fail({"copy-video-at-console", G2D_DEVICE_LOST, uint32_t(video.offset >> 12)});

    G2DStatus allocated = gpu_dma_allocate(tables_bytes, &tables_);
    if (allocated != G2D_OK) return fail({"copy-page-table-dma", allocated});
    allocated = gpu_dma_allocate(kMemoryBytes, &memory_);
    if (allocated != G2D_OK) return fail({"copy-command-dma", allocated});
    allocated = gpu_dma_allocate(kPageBytes, &userd_);
    if (allocated != G2D_OK) return fail({"copy-userd-dma", allocated});
    uint32_t methods = 0;
    result = rm.control("copy-method-buffer-size", session.internal_client, session.internal_subdevice,
                        kMethodBufferBytes, &methods, sizeof(methods), true);
    if (result.status != G2D_OK) return fail(result);
    if (!methods || methods > (1U << 20)) return fail({"copy-method-buffer-bounds", G2D_UNSUPPORTED, methods});
    allocated = gpu_dma_allocate(methods, &methods_);
    if (allocated != G2D_OK) return fail({"copy-method-buffer", allocated});

    // Keep the compact channel until both the transfer DMA and its mapping are ready.
    if (transfer_bytes > kCopyStagingBytes)
    {
        const uint32_t aligned = uint32_t((transfer_bytes + kPageBytes - 1) & ~(uint64_t(kPageBytes) - 1));
        GpuDmaBuffer expanded{};
        if (gpu_dma_allocate(copy_page_table_bytes(video_bytes, scanout.bytes, format, aligned), &expanded) == G2D_OK)
        {
            if (allocate_transfer(aligned))
            {
                gpu_dma_release(&tables_);
                tables_ = expanded;
            }
            else
                gpu_dma_release(&expanded);
        }
    }
    const CopyPages arena{video.offset + surface_offset, video_bytes};
    CopyPages transfer[kMaxCopyTransferChunks]{};
    for (uint32_t i = 0; i < transfer_count_; ++i)
        transfer[i] = {transfer_[i].physical, transfer_[i].bytes};
    if (!build_copy_page_tables(static_cast<uint64_t *>(tables_.data), tables_.physical, uint32_t(tables_.bytes),
                                {memory_.physical, memory_.bytes}, arena, kCopySystemVa, scanout, format,
                                transfer, transfer_count_))
        return fail({"copy-page-tables", G2D_INVALID});

    result = configure_channel(rm, session, engine_, runlist_, video.offset, tables_.physical, userd_.physical,
                               methods_, methods, published_, token_);
    if (result.status != G2D_OK) return fail(result);
    if (session.fault_event) return fail({"gsp-fault", G2D_DEVICE_LOST, session.fault_event});
    active_ = true;
    video_ = arena;
    result.published = true;
    return result;
}

void CopyChannel::release_dma()
{
    release_transfer();
    gpu_dma_release(&methods_);
    gpu_dma_release(&userd_);
    gpu_dma_release(&memory_);
    gpu_dma_release(&tables_);
}

BootResult CopyChannel::stop_client()
{
    if (!client_) return {"copy-close", G2D_OK};
    if (session_->transport_failed) return {"copy-rm-unsynchronized", G2D_DEVICE_LOST, 0, nullptr, published_};
    GspRm rm(*session_, io_, kClient);
    const BootResult result = rm.free_client("copy-rm-free");
    // A full command queue or an acknowledged BUSY_RETRY leaves the client live.
    if (result.status == G2D_BUSY) return result;
    // Published pages require RM's release acknowledgement. Before PDB
    // publication the allocations are still host-owned.
    if (result.status == G2D_OK || !published_)
        client_ = false;
    else
        session_->transport_failed = true; // The result of freeing the client is ambiguous.
    return result;
}

BootResult CopyChannel::close()
{
    active_ = false;
    if (pending_)
    {
        // A late semaphore is sufficient to retire this push. Until then
        // the driver must keep every GPU-visible page pinned.
        const auto *semaphore = reinterpret_cast<const uint32_t *>(
            static_cast<const uint8_t *>(memory_.data) + kSemaphoreOffset);
        if (__atomic_load_n(semaphore, __ATOMIC_ACQUIRE) != pending_)
            return {"copy-fence", G2D_TIMED_OUT, pending_, nullptr, true};
        pending_ = 0;
    }
    BootResult result = stop_client();
    if (result.status == G2D_OK)
    {
        published_ = false;
        video_ = {};
        release_dma();
    }
    result.published = published_;
    return result;
}

CopyBatch CopyChannel::begin_batch()
{
    if (!usable() || pending_) return {nullptr, 0};
    auto *push = reinterpret_cast<uint32_t *>(static_cast<uint8_t *>(memory_.data) + kPushOffset);
    return {push, kPushBytes / sizeof(uint32_t), copy_object_class(session_->architecture)};
}

BootResult CopyChannel::submit(CopyBatch &batch)
{
    return submit(batch, nullptr, false);
}

BootResult CopyChannel::output_binding() const
{
    auto result = session_ ? check_console_binding(io_, *session_) : BootResult{"scanout-binding", G2D_OK};
    result.published = published_;
    if (result.status != G2D_OK)
        graphics_diagnostics_printf("gpu nvidia: output-binding stage=%s status=%d detail=0x%x dma=%s\n",
                                   result.stage, int(result.status), result.detail, published_ ? "retained" : "host");
    return result;
}

BootResult CopyChannel::submit(CopyBatch &batch, const uint64_t *started, bool scanout)
{
    if (!usable()) return {"copy-submit", G2D_DEVICE_LOST};
    if (pending_) return {"copy-submit", G2D_BUSY};
    auto *memory = static_cast<uint8_t *>(memory_.data);
    if (batch.words() != reinterpret_cast<const uint32_t *>(memory + kPushOffset))
        return {"copy-submit-buffer", G2D_INVALID};
    if (scanout)
    {
        const auto binding = output_binding();
        if (binding.status != G2D_OK) return binding;
    }

    // A hardware fault can arrive after the previous fence has retired.
    auto events = gsp_drain_events(*session_, io_, "copy-gsp-queue");
    while (events.status == G2D_PENDING)
    {
        if (!started) return {events.stage, G2D_BUSY, 0, nullptr, true};
        if (!wait_for_progress(*started)) return {events.stage, G2D_TIMED_OUT, 0, nullptr, true};
        events = gsp_drain_events(*session_, io_, "copy-gsp-queue");
    }
    if (events.status != G2D_OK) return failure_ = events;
    // A drain that started within budget can finish after the deadline.
    if (started && gpu_now_ns() - *started >= kCopyTimeoutNs)
        return {events.stage, G2D_TIMED_OUT, 0, nullptr, true};
    if (scanout)
    {
        // The drain can execute firmware sequencer records before publication.
        const auto binding = output_binding();
        if (binding.status != G2D_OK) return binding;
    }

    if (++next_ == 0) ++next_;
    G2DStatus status = batch.finish(kCopySystemVa + kSemaphoreOffset, next_);
    if (status != G2D_OK) return {"copy-seal", status};
    uint64_t entry;
    if (!encode_copy_fifo_entry(kCopySystemVa + kPushOffset, batch.length(), entry))
        return {"copy-fifo-encode", G2D_INVALID};

    __atomic_store_n(reinterpret_cast<uint32_t *>(memory + kSemaphoreOffset), 0, __ATOMIC_RELAXED);
    reinterpret_cast<uint64_t *>(memory)[put_] = entry;
    put_ = (put_ + 1) % kFifoEntries;
    pending_ = next_;
    auto *userd_put = reinterpret_cast<uint32_t *>(static_cast<uint8_t *>(userd_.data) + kUserdPutOffset);
    __atomic_store_n(userd_put, put_, __ATOMIC_RELEASE);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    io_.write32(io_.context, kSubmitDoorbell, token_);
    return {"copy-fence", G2D_PENDING, pending_, nullptr, true};
}

BootResult CopyChannel::submit_and_wait(CopyBatch &batch, bool scanout)
{
    const uint64_t started = gpu_now_ns();
    auto result = submit(batch, &started, scanout);
    if (result.status == G2D_PENDING) result = wait_from(started);
    if (scanout && result.status == G2D_OK)
    {
        // A retired CE batch alone cannot attest that the console is still
        // bound. The GOP path also uses this check before its first CPU store.
        const auto binding = output_binding();
        if (binding.status != G2D_OK) return binding;
    }
    return result;
}

BootResult CopyChannel::poll()
{
    if (failure_.status != G2D_OK) return failure_;
    if (!pending_) return {"copy-fence", G2D_OK, 0, nullptr, published_};

    const auto *semaphore = reinterpret_cast<const uint32_t *>(
        static_cast<const uint8_t *>(memory_.data) + kSemaphoreOffset);
    const bool completed = __atomic_load_n(semaphore, __ATOMIC_ACQUIRE) == pending_;
    const auto events = gsp_drain_events(*session_, io_, "copy-gsp-queue");
    if (events.status != G2D_OK && events.status != G2D_PENDING) return failure_ = events;
    if (!completed || events.status == G2D_PENDING)
        return {"copy-fence", G2D_PENDING, pending_, nullptr, true};
    pending_ = 0;
    return {"copy-fence", G2D_OK, 0, nullptr, true};
}

BootResult CopyChannel::wait()
{
    return wait_from(gpu_now_ns());
}

BootResult CopyChannel::wait_from(uint64_t started)
{
    do
    {
        const BootResult state = poll();
        if (state.status != G2D_PENDING) return state;
    } while (wait_for_progress(started));
    return failure_ = {"copy-fence", G2D_TIMED_OUT, pending_, nullptr, true};
}

uint8_t *CopyChannel::staging() const
{
    return memory_.data ? static_cast<uint8_t *>(memory_.data) + kStagingOffset : nullptr;
}

uint64_t CopyChannel::staging_va() const
{
    return kCopySystemVa + kStagingOffset;
}

CopyStaging CopyChannel::transfer_buffer() const
{
    if (transfer_count_ == 1)
        return {kCopyTransferVa, transfer_bytes_, static_cast<uint8_t *>(transfer_[0].data)};
    if (transfer_count_)
        return {kCopyTransferVa, transfer_bytes_, nullptr, transfer_};
    if (auto *data = staging()) return {staging_va(), kCopyStagingBytes, data};
    return {};
}
} // namespace gpu::nvidia

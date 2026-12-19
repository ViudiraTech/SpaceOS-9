#include "gr_channel.h"

#include <graphics/accel2d_queue.h>

#include "rm.h"

namespace gpu::nvidia {
namespace {
constexpr uint32_t kGraphicsEngine = 1, kClassSubdevice = 0x2080;
constexpr uint32_t kContextBuffers = 0x20800a32, kReservePdes = 116, kPromoteContext = 111;
constexpr uint32_t kGoldenRoot = 0xc1e00004, kLiveRoot = 0xc1230000;
constexpr uint32_t kDeviceHandle = 1, kSubdeviceHandle = 2, kVasHandle = 3, kChannelHandle = 4;
constexpr uint32_t kComputeHandle = 5, kCopyHandle = 6;
constexpr uint32_t kGoldenId = 3, kLiveId = 16;
constexpr uint32_t kPageDirectoryCoherent = 4, kPromoteVideo = 4, kPromoteCoherentSystem = 5;
constexpr uint32_t kFecsEventId = 9;
constexpr uint64_t kFecsVa = kGrSystemVa + (kCopyTransferVa - kCopySystemVa);
static_assert(kFecsVa % kGrArenaAlignment == 0);
// R570's default split VAS reserves 512 MiB at 4 GiB for server RM.
constexpr uint64_t kServerVa = 4ULL << 30, kServerCoverage = 512ULL << 20;
constexpr uint32_t kPdeShifts[]{56, 47, 38};
static_assert(kServerVa % kServerCoverage == 0 && (kServerVa >> 38) != (kGrSystemVa >> 38));
static_assert(kGrSystemVa < (1ULL << 47));

struct alignas(kPageBytes) GrMemory
{
    uint64_t fifo[kFifoEntries];
    uint64_t golden_fifo[kFifoEntries];
    alignas(512) uint32_t userd[128], golden_userd[128];
    alignas(kPageBytes) uint32_t push[kComputePushWords];
    alignas(kPageBytes) uint32_t completion;
    alignas(kPageBytes) PixelSlot slots[G2D_MAX_COMMANDS];
};
static_assert(sizeof(GrMemory) <= kChannelVideoOffset);

struct ContextRequirement
{
    uint32_t bytes, alignment;

    // R570 reports NV_U32_MAX for an unsupported context buffer.
    bool available() const { return bytes && bytes != __UINT32_MAX__; }
};

struct ContextRequirements
{
    ContextRequirement engine[8][26];
};
static_assert(sizeof(ContextRequirements) == 1664);

struct ReservePdesRpc
{
    uint32_t client, vas, subdevice, subdevice_index;
    uint64_t coverage, first, last;
    uint32_t count, reserved;
    struct Level
    {
        uint64_t physical, bytes;
        uint32_t aperture;
        uint8_t shift, reserved[3];
    } levels[6];
};
static_assert(sizeof(ReservePdesRpc) == 192 && __builtin_offsetof(ReservePdesRpc, levels) == 48);

struct PromoteRpc
{
    uint32_t client, subdevice;
    uint32_t engine, memory_client, chid, channel_client, channel, virtual_memory;
    uint64_t address, bytes;
    uint32_t count, reserved;
    struct Entry
    {
        uint64_t physical, address, bytes;
        uint32_t physical_attributes;
        uint16_t id;
        uint8_t initialize, nonmapped;
    } entries[16];
};
static_assert(sizeof(PromoteRpc) == 568 && __builtin_offsetof(PromoteRpc, entries) == 56);
static_assert(sizeof(PromoteRpc::Entry) == 32);

uint64_t align_up(uint64_t value, uint32_t alignment)
{
    return (value + alignment - 1) & ~(uint64_t(alignment) - 1);
}

bool reserve_slice(uint64_t &end, uint64_t bytes, uint32_t alignment, GrSlice &slice)
{
    // The CE allocation and both GPU mappings agree modulo 2 MiB.
    const uint64_t start = align_up(kGrVideoVa + end, alignment) - kGrVideoVa;
    if (!bytes || start >= kCopyMaxVideoBytes || bytes > kCopyMaxVideoBytes - start) return false;
    slice = {uint32_t(start), uint32_t(bytes)};
    end = start + bytes;
    return true;
}

bool valid_context_alignment(uint32_t alignment)
{
    return alignment && alignment <= kGrArenaAlignment && !(alignment & (alignment - 1));
}

bool reserve_context(uint64_t &end, ContextRequirement requested, GrSlice &slice,
                     uint32_t padding = 0, uint32_t minimum_alignment = kPageBytes)
{
    if (!requested.available() || !valid_context_alignment(requested.alignment)) return false;
    const uint32_t alignment = requested.alignment > minimum_alignment ? requested.alignment : minimum_alignment;
    return reserve_slice(end, align_up(uint64_t(requested.bytes) + padding, requested.alignment), alignment, slice);
}

BootResult open_client(GspRm &rm, uint32_t client, bool golden, bool &created)
{
    RootParams root{};
    root.client = client;
    root.pid = 0xffffffffU;
    memcpy(root.name, golden ? "XJ380 GR template" : "XJ380 GR", golden ? 18 : 9);
    BootResult result = rm.allocate(golden ? "gr-golden-client" : "gr-client", 0, client, kClassRoot,
                                   &root, sizeof(root));
    if (result.status != G2D_OK) return result;
    created = true;
    DeviceParams device{};
    device.share = client;
    result = rm.allocate("gr-device", client, client + kDeviceHandle, kClassDevice, &device, sizeof(device));
    if (result.status != G2D_OK) return result;
    uint32_t subdevice = 0;
    result = rm.allocate("gr-subdevice", client + kDeviceHandle, client + kSubdeviceHandle,
                         kClassSubdevice, &subdevice, sizeof(subdevice));
    if (result.status != G2D_OK) return result;
    VasParams vas{};
    if (!golden) vas.flags = 1U << 3;
    return rm.allocate("gr-vaspace", client + kDeviceHandle, client + kVasHandle, kClassVas, &vas, sizeof(vas));
}

BootResult reserve_golden_pdes(GspRm &rm, const GpuDmaBuffer &tables, uint32_t root_entries, uint32_t levels)
{
    ReservePdesRpc payload{};
    payload.client = kGoldenRoot;
    payload.vas = kGoldenRoot + kVasHandle;
    payload.coverage = kServerCoverage;
    payload.first = kServerVa;
    payload.last = kServerVa + kServerCoverage - 1;
    payload.count = levels;
    const uint32_t first = sizeof(kPdeShifts) / sizeof(kPdeShifts[0]) - levels;
    for (uint32_t i = 0; i < payload.count; ++i)
        payload.levels[i] = {tables.physical + uint64_t(i) * kPageBytes, i ? kPageBytes : root_entries * sizeof(uint64_t),
                             kPageDirectoryCoherent, uint8_t(kPdeShifts[first + i]), {}};
    uint32_t received;
    return rm.request("gr-golden-pdes", kReservePdes, &payload, sizeof(payload), received);
}

BootResult allocate_channel(GspRm &rm, uint32_t client, const GrContextLayout &layout, CopyPages arena,
                            uint64_t shared_physical, bool golden, uint32_t fifo_class)
{
    const GrSlice instance = layout.instance[golden ? 0 : 1], methods = layout.methods[golden ? 0 : 1];
    const uint32_t fifo_offset = golden ? __builtin_offsetof(GrMemory, golden_fifo) : __builtin_offsetof(GrMemory, fifo);
    const uint32_t userd_offset = golden ? __builtin_offsetof(GrMemory, golden_userd) :
                                         __builtin_offsetof(GrMemory, userd);
    const uint32_t chid = golden ? kGoldenId : kLiveId;
    ChannelParams channel{};
    channel.gpfifo = kGrSystemVa + fifo_offset;
    channel.entries = kFifoEntries;
    channel.flags = (1U << 6) | (1U << 7) | (1U << 21) |
                    ((chid / kChannelsPerUserdPage) << 12) | ((chid % kChannelsPerUserdPage) << 8);
    if (golden)
    {
        // Kernel utility channel. Allocating the engine object captures
        // the template before the live channel can be scheduled.
        channel.flags = 0x200320;
        channel.internal_flags = 0x1a;
    }
    else
        channel.internal_flags = (1U << 2) | (1U << 4);
    channel.vas = client + kVasHandle;
    channel.engine = kGraphicsEngine;
    channel.channel_id = chid;
    channel.instance = {arena.physical + instance.offset, kPageBytes, kVideoAperture, 0};
    channel.ramfc = {arena.physical + instance.offset, 0x200, kVideoAperture, 0};
    channel.userd = {shared_physical + userd_offset, sizeof(GrMemory::userd), kSystemAperture, 0};
    channel.methods = {arena.physical + methods.offset, methods.bytes, kVideoAperture, 0};
    return rm.allocate(golden ? "gr-golden-channel" : "gr-channel", client + kDeviceHandle,
                       client + kChannelHandle, fifo_class, &channel, sizeof(channel));
}

enum class Promotion { Golden, Initialize, Bind };

BootResult promote(GspRm &rm, uint32_t client, const GrContextLayout &layout, CopyPages arena, Promotion phase,
                   uint64_t fecs_physical = 0)
{
    PromoteRpc payload{};
    payload.client = client;
    payload.subdevice = client + kSubdeviceHandle;
    payload.engine = kGraphicsEngine;
    payload.channel_client = client;
    payload.channel = client + kChannelHandle;
    const bool golden = phase == Promotion::Golden;
    const auto *slices = golden ? layout.golden : layout.live;
    for (uint32_t id = 0; id < (golden ? 12U : 3U); ++id)
    {
        if (id == kFecsEventId)
        {
            // R570 initializes the shared event buffer in coherent system memory.
            if (fecs_physical)
                payload.entries[payload.count++] = {fecs_physical, kFecsVa, layout.fecs_bytes,
                                                     kPromoteCoherentSystem, kFecsEventId, 1, 0};
            continue;
        }
        const auto &slice = slices[id];
        if (!slice.bytes) continue;
        // GR shares the bundle, page-pool, attribute and RTV virtual addresses.
        // The live main, PM and patch buffers have their own backing.
        const bool physical = golden ? (id < 3 || id >= 9) : phase == Promotion::Initialize;
        const bool mapped = golden ? id != 10 : phase == Promotion::Bind;
        payload.entries[payload.count++] = {
            physical ? arena.physical + slice.offset : 0,
            mapped ? kGrVideoVa + slice.offset : 0,
            physical ? slice.bytes : 0U, physical ? kPromoteVideo : 0U,
            uint16_t(id), uint8_t(physical), uint8_t(physical && !mapped)};
    }
    const char *stage = golden ? "gr-golden-promote" :
                        phase == Promotion::Initialize ? "gr-context-initialize" : "gr-context-bind";
    uint32_t received;
    return rm.request(stage, kPromoteContext, &payload, sizeof(payload), received);
}

BootResult schedule(GspRm &rm, GspArchitecture architecture, uint32_t runlist, uint32_t &token)
{
    uint32_t vector = 0xffffffff;
    BootResult result = rm.control("gr-submit-token", kLiveRoot, kLiveRoot + kChannelHandle, kGetSubmitToken,
                                   &vector, sizeof(vector), true);
    if (result.status != G2D_OK) return result;
    token = channel_submit_token(architecture, runlist, kLiveId);
    if (vector != kLiveId && vector != token) return {"gr-submit-vector", G2D_DEVICE_LOST, vector};
    uint8_t enable[2]{1, 0};
    return rm.control("gr-schedule", kLiveRoot, kLiveRoot + kChannelHandle, kSchedule, enable, sizeof(enable));
}
} // namespace

BootResult query_gr_context(const BootRegisters &io, GspSession &session, uint32_t surface_bytes, GrContextLayout &out)
{
    if (!session.internal_client || !session.internal_subdevice || !surface_bytes || surface_bytes % kPageBytes ||
        surface_bytes >= kCopyMaxVideoBytes)
        return {"gr-context-query", G2D_UNSUPPORTED};
    GspRm rm(session, io, session.internal_client);
    FifoTopology topology;
    BootResult result = rm.fifo_topology("gr-fifo-table", topology);
    if (result.status != G2D_OK) return result;
    GrContextLayout layout{};
    layout.runlist = 0x7f;
    for (uint32_t i = 0; i < topology.count; ++i)
    {
        const auto &[type, runlist, host_driven] = topology.routes[i];
        if (!host_driven || type != kGraphicsEngine) continue;
        if (layout.runlist != 0x7f || runlist >= 0x7f) return {"gr-runlist", G2D_UNSUPPORTED, runlist};
        layout.runlist = runlist;
    }
    if (layout.runlist == 0x7f) return {"gr-runlist", G2D_UNSUPPORTED};

    ContextRequirements requirements{};
    result = rm.control("gr-context-sizes", session.internal_client, session.internal_subdevice, kContextBuffers,
                        &requirements, sizeof(requirements), true);
    if (result.status != G2D_OK) return result;
    uint32_t methods = 0;
    result = rm.control("gr-method-buffer-size", session.internal_client, session.internal_subdevice, kMethodBufferBytes,
                        &methods, sizeof(methods), true);
    if (result.status != G2D_OK) return result;
    if (!methods || methods > (1U << 20)) return {"gr-method-buffer-bounds", G2D_UNSUPPORTED, methods};

    const auto &r = requirements.engine[0];
    // Firmware requirement table indices are distinct from promotion buffer IDs.
    constexpr uint32_t graphics = 0, graphics_pm = 9, graphics_patch = 16, fecs_event = 23, priv_access_map = 24;
    uint64_t end = surface_bytes;
    layout.surfaces = surface_bytes;
    for (uint32_t channel = 0; channel < 2; ++channel)
    {
        if (!reserve_slice(end, kPageBytes, kPageBytes, layout.instance[channel]) ||
            !reserve_slice(end, methods, kPageBytes, layout.methods[channel]))
            return {"gr-channel-bounds", G2D_UNSUPPORTED};
    }
    if (!reserve_context(end, r[graphics], layout.golden[0], 0x40000) ||
        !reserve_context(end, r[graphics_patch], layout.golden[2]))
        return {"gr-golden-bounds", G2D_UNSUPPORTED};
    const auto access_map = r[priv_access_map];
    if (access_map.available() && (!reserve_context(end, access_map, layout.golden[10]) ||
                                   !reserve_context(end, access_map, layout.golden[11])))
        return {"gr-golden-bounds", G2D_UNSUPPORTED};
    constexpr uint32_t shared_buffers[] = {3, 4, 5, 6};
    for (uint32_t id : shared_buffers)
    {
        const auto requirement = r[id + 14];
        if (requirement.available() &&
            !reserve_context(end, requirement, layout.golden[id], 0, id == 5 ? kGrArenaAlignment : kPageBytes))
            return {"gr-context-buffer-bounds", G2D_UNSUPPORTED, id};
    }
    const auto fecs = r[fecs_event];
    if (fecs.available())
    {
        if (!valid_context_alignment(fecs.alignment) || fecs.bytes > kMaxCopyTransferBytes)
            return {"gr-context-buffer-bounds", G2D_UNSUPPORTED, kFecsEventId};
        layout.fecs_bytes = fecs.bytes;
        layout.fecs_alignment = fecs.alignment;
    }
    const auto pm = r[graphics_pm];
    if (!reserve_context(end, r[graphics], layout.live[0], 0x40000) ||
        (pm.available() && !reserve_context(end, pm, layout.live[1])) ||
        !reserve_context(end, r[graphics_patch], layout.live[2]))
        return {"gr-live-bounds", G2D_UNSUPPORTED};
    if (!reserve_slice(end, kPixelProgramBytes, kPageBytes, layout.program))
        return {"gr-program-bounds", G2D_UNSUPPORTED};
    layout.arena_bytes = uint32_t(align_up(end, kPageBytes));
    out = layout;
    return {"gr-context-layout", G2D_OK, layout.arena_bytes - layout.surfaces, nullptr, true};
}

BootResult GrChannel::open(const BootRegisters &io, GspSession &session, const GrContextLayout &layout, CopyPages arena)
{
    if (session_ || published_) return {"gr-open", G2D_BUSY, 0, nullptr, published_};
    if (!session.can_submit()) return {"gr-open", G2D_DEVICE_LOST, session.fault_event};
    if (!io.read32 || !io.write32 || layout.runlist >= 0x7f || layout.arena_bytes <= layout.surfaces ||
        layout.arena_bytes != arena.bytes || (arena.physical % kGrArenaAlignment) != (kGrVideoVa % kGrArenaAlignment) ||
        layout.program.offset < layout.surfaces || layout.program.offset > arena.bytes ||
        layout.program.offset % kPageBytes || layout.program.bytes != kPixelProgramBytes ||
        layout.program.bytes > arena.bytes - layout.program.offset ||
        (layout.fecs_bytes && (!valid_context_alignment(layout.fecs_alignment) ||
                               layout.fecs_bytes > kMaxCopyTransferBytes)))
        return {"gr-open", G2D_INVALID};
    const bool blackwell = session.architecture == GspArchitecture::Blackwell;
    const auto format = blackwell ? CopyPageFormat::Ver3 : CopyPageFormat::Ver2;
    const uint32_t root_entries = blackwell ? 2 : 4, branches = blackwell ? 3 : 2;
    const uint32_t fifo_class = fifo_object_class(session.architecture);
    const uint32_t compute_class = compute_object_class(session.architecture);
    const uint32_t copy_class = copy_object_class(session.architecture);
    session_ = &session;
    io_ = io;
    G2DStatus status = gpu_dma_allocate(sizeof(GrMemory), &memory_);
    if (status != G2D_OK) return {"gr-command-dma", status};
    CopyPages fecs{};
    if (layout.fecs_bytes)
    {
        const uint32_t alignment = layout.fecs_alignment > kPageBytes ? layout.fecs_alignment : kPageBytes;
        const uint64_t bytes = align_up(layout.fecs_bytes, kPageBytes);
        // Keep the original allocation for release, while publishing an aligned subrange.
        status = gpu_dma_allocate(bytes + alignment - kPageBytes, &fecs_);
        if (status != G2D_OK) return {"gr-fecs-dma", status};
        fecs = {align_up(fecs_.physical, alignment), bytes};
    }
    const uint32_t tables_bytes = copy_page_table_bytes(arena.bytes, 0, format, fecs.bytes);
    status = gpu_dma_allocate(tables_bytes, &tables_);
    if (status != G2D_OK) return {"gr-page-table-dma", status};
    auto *tables = static_cast<uint64_t *>(tables_.data);
    if (!build_copy_page_tables(tables, tables_.physical, tables_bytes, {memory_.physical, memory_.bytes},
                                arena, kGrSystemVa, {}, format, &fecs, fecs.bytes ? 1 : 0))
        return {"gr-page-tables", G2D_INVALID};

    GspRm golden(session, io, kGoldenRoot);
    BootResult result = open_client(golden, kGoldenRoot, true, golden_);
    if (result.status != G2D_OK) return result;
    constexpr uint32_t pde = (kGrSystemVa >> 38) & 511;
    uint64_t host_links[3]{};
    for (uint32_t i = 0; i < branches; ++i)
        host_links[i] = tables[i * 512 + (i + 1 == branches ? pde : 0)];
    published_ = true;
    result = reserve_golden_pdes(golden, tables_, root_entries, branches);
    if (result.status != G2D_OK) return result;
    // Server walker may attach reserved branches. It must preserve the
    // isolated host command and surface branch before either channel runs.
    for (uint32_t i = 0; i < branches; ++i)
    {
        const uint32_t index = i * 512 + (i + 1 == branches ? pde : 0);
        if (__atomic_load_n(tables + index, __ATOMIC_ACQUIRE) != host_links[i])
            return {"gr-reserved-pde-conflict", G2D_DEVICE_LOST, pde, nullptr, true};
    }
    result = allocate_channel(golden, kGoldenRoot, layout, arena, memory_.physical, true, fifo_class);
    if (result.status != G2D_OK) return result;
    result = promote(golden, kGoldenRoot, layout, arena, Promotion::Golden, fecs.physical);
    if (result.status != G2D_OK) return result;
    result = golden.allocate("gr-golden-compute-object", kGoldenRoot + kChannelHandle, kGoldenRoot + kComputeHandle,
                             compute_class);
    if (result.status != G2D_OK) return result;
    result = golden.allocate("gr-golden-copy-object", kGoldenRoot + kChannelHandle, kGoldenRoot + kCopyHandle,
                             copy_class);
    if (result.status != G2D_OK) return result;

    GspRm live(session, io, kLiveRoot);
    result = open_client(live, kLiveRoot, false, live_);
    if (result.status != G2D_OK) return result;
    result = live.set_page_directory("gr-set-pdb", kLiveRoot + kDeviceHandle, kLiveRoot + kVasHandle, tables_.physical,
                                     root_entries);
    if (result.status != G2D_OK) return result;
    result = allocate_channel(live, kLiveRoot, layout, arena, memory_.physical, false, fifo_class);
    if (result.status != G2D_OK) return result;
    result = live.allocate("gr-compute-object", kLiveRoot + kChannelHandle, kLiveRoot + kComputeHandle, compute_class);
    if (result.status != G2D_OK) return result;
    result = promote(live, kLiveRoot, layout, arena, Promotion::Initialize);
    if (result.status != G2D_OK) return result;
    result = promote(live, kLiveRoot, layout, arena, Promotion::Bind);
    if (result.status != G2D_OK) return result;
    uint32_t engine = kGraphicsEngine;
    result = live.control("gr-bind", kLiveRoot, kLiveRoot + kChannelHandle, kBind, &engine, sizeof(engine));
    if (result.status != G2D_OK) return result;
    result = schedule(live, session.architecture, layout.runlist, token_);
    if (result.status != G2D_OK) return result;
    if (session.fault_event) return {"gsp-fault", G2D_DEVICE_LOST, session.fault_event, nullptr, true};
    program_ = kGrVideoVa + layout.program.offset;
    next_ = put_ = pending_ = 0;
    waiting_for_gsp_ = false;
    failure_ = {"gr-channel", G2D_OK};
    active_ = true;
    return {"gr-channel", G2D_OK, token_, nullptr, true};
}

bool GrChannel::retired() const
{
    const auto *memory = static_cast<const GrMemory *>(memory_.data);
    return __atomic_load_n(&memory->completion, __ATOMIC_ACQUIRE) == pending_;
}

BootResult GrChannel::close()
{
    active_ = false;
    if (!session_) return {"gr-close", G2D_OK};
    if (pending_ && !waiting_for_gsp_ && !retired()) return {"gr-fence", G2D_TIMED_OUT, pending_, nullptr, true};
    pending_ = 0;
    waiting_for_gsp_ = false;
    if (live_)
    {
        auto result = GspRm(*session_, io_, kLiveRoot).free_client("gr-rm-free");
        result.published = published_;
        if (result.status != G2D_OK) return result;
        live_ = false;
    }
    if (golden_)
    {
        auto result = GspRm(*session_, io_, kGoldenRoot).free_client("gr-golden-rm-free");
        result.published = published_;
        if (result.status != G2D_OK) return result;
        golden_ = false;
    }
    published_ = false;
    gpu_dma_release(&tables_);
    gpu_dma_release(&fecs_);
    gpu_dma_release(&memory_);
    session_ = nullptr;
    return {"gr-close", G2D_OK};
}

BootResult GrChannel::submit(const PixelDispatch *operations, uint32_t count)
{
    if (!usable()) return {"gr-submit", G2D_DEVICE_LOST};
    if (pending_) return {"gr-submit", G2D_BUSY};

    const uint64_t started = gpu_now_ns();
    const auto events = gsp_drain_events(*session_, io_, "gr-gsp-queue");
    if (events.status != G2D_OK && events.status != G2D_PENDING) return failure_ = events;

    auto &memory = *static_cast<GrMemory *>(memory_.data);
    if (++next_ == 0) ++next_;
    const PixelCompletion end{kGrSystemVa + __builtin_offsetof(GrMemory, completion), next_};
    const auto status = encode_pixel_batch(memory.slots, kGrSystemVa + __builtin_offsetof(GrMemory, slots),
                                          program_, operations, count, end, memory.push, session_->architecture);
    if (status != G2D_OK) return {"gr-encode", status};
    uint64_t entry;
    if (!encode_copy_fifo_entry(kGrSystemVa + __builtin_offsetof(GrMemory, push), kComputePushWords, entry, kGrSystemVa))
        return {"gr-fifo-encode", G2D_INVALID};

    __atomic_store_n(&memory.completion, 0, __ATOMIC_RELAXED);
    memory.fifo[put_] = entry;
    pending_ = next_;
    // Hold the prepared batch until poll can check all of the queued
    // notifications. USERD still points to the previous end of the FIFO.
    if (events.status == G2D_PENDING)
    {
        deferred_since_ = started;
        waiting_for_gsp_ = true;
        return {"gr-gsp-queue", G2D_PENDING, pending_, nullptr, true};
    }
    publish_batch();
    return {"gr-fence", G2D_PENDING, pending_, nullptr, true};
}

void GrChannel::publish_batch()
{
    auto &memory = *static_cast<GrMemory *>(memory_.data);
    put_ = (put_ + 1) % kFifoEntries;
    waiting_for_gsp_ = false;
    __atomic_store_n(memory.userd + kUserdPutOffset / sizeof(uint32_t), put_, __ATOMIC_RELEASE);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    io_.write32(io_.context, kSubmitDoorbell, token_);
}

BootResult GrChannel::poll()
{
    if (failure_.status != G2D_OK) return failure_;
    if (!pending_) return {"gr-fence", G2D_OK, 0, nullptr, published_};
    const bool completed = !waiting_for_gsp_ && retired();
    const auto events = gsp_drain_events(*session_, io_, "gr-gsp-queue");
    if (events.status != G2D_OK && events.status != G2D_PENDING) return failure_ = events;
    if (waiting_for_gsp_)
    {
        if (gpu_now_ns() - deferred_since_ >= G2D_DEVICE_TIMEOUT_NS)
            return failure_ = {"gr-gsp-queue", G2D_TIMED_OUT, pending_, nullptr, true};
        if (events.status == G2D_PENDING) return events;
        publish_batch();
    }
    if (!completed || events.status == G2D_PENDING) return {"gr-fence", G2D_PENDING, pending_, nullptr, true};
    pending_ = 0;
    return {"gr-fence", G2D_OK, 0, nullptr, true};
}

BootResult GrChannel::wait()
{
    const uint64_t start = gpu_now_ns();
    do
    {
        const auto state = poll();
        if (state.status != G2D_PENDING) return state;
        gpu_sleep_ns(50000);
    } while (gpu_now_ns() - start < G2D_DEVICE_TIMEOUT_NS);
    return failure_ = {waiting_for_gsp_ ? "gr-gsp-queue" : "gr-fence", G2D_TIMED_OUT, pending_, nullptr, true};
}
} // namespace gpu::nvidia

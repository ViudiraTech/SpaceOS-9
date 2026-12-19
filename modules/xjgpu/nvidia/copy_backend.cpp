// G2D operations on CE-accessible surfaces in the private video allocation.
#include "copy_backend.h"

#include <graphics/diagnostic_log.h>

#include "gr_probe.h"

namespace gpu::nvidia {
namespace {
constexpr uint32_t kMaxDimension = 8192;
constexpr uint64_t kResidentBytes = G2D_DEVICE_CACHE_BYTES + G2D_DEVICE_CACHE_SURFACES * kPageBytes;
constexpr uint64_t kRelocationScratchBytes = 1ULL << 20;
constexpr uint64_t kSurfaceArenaBytes = kResidentBytes + kRelocationScratchBytes;
constexpr uint64_t kConsoleProbeIntervalNs = 250000000;
constexpr uint64_t kStartupReleaseRetryNs = 10000000;
static_assert(kSurfaceArenaBytes <= kCopyMaxVideoBytes && kRelocationScratchBytes % kPageBytes == 0);

template <class Channel>
BootResult close_after_probe(Channel &channel)
{
    // Startup has no executor recovery job yet. Only try again after RM
    // confirms the channel remains live and its release request can be retried.
    const uint64_t began = gpu_now_ns();
    BootResult result;
    do
    {
        result = channel.close();
        if (result.status != G2D_BUSY || !result.rpc_acknowledged ||
            gpu_now_ns() - began >= G2D_DEVICE_TIMEOUT_NS)
            return result;
        gpu_sleep_ns(kStartupReleaseRetryNs);
    } while (gpu_now_ns() - began < G2D_DEVICE_TIMEOUT_NS);
    return result;
}

bool supported(const G2DSurfaceDesc &desc)
{
    return desc.width && desc.height && desc.width <= kMaxDimension && desc.height <= kMaxDimension &&
           (desc.format == G2D_RGBA8888 || desc.format == G2D_BGRA8888) &&
           (desc.alpha_mode == G2D_ALPHA_STRAIGHT || desc.alpha_mode == G2D_ALPHA_OPAQUE) &&
           desc.stride_bytes >= uint64_t(desc.width) * 4 &&
           desc.stride_bytes <= __UINT64_MAX__ / desc.height &&
           uint64_t(desc.width) * desc.height * 4 <= G2D_DEVICE_CACHE_BYTES;
}

bool contains(const G2DSurfaceDesc &desc, const G2DRect &rect)
{
    return rect.width && rect.height && rect.x >= 0 && rect.y >= 0 && uint32_t(rect.x) < desc.width &&
           uint32_t(rect.y) < desc.height && rect.width <= desc.width - uint32_t(rect.x) &&
           rect.height <= desc.height - uint32_t(rect.y);
}

bool matching_view(const G2DSurfaceView *view, uint32_t width, uint32_t height, const G2DSurfaceDesc &layout,
                   uint32_t access)
{
    if (!view || view->desc.width != width || view->desc.height != height || view->desc.format != layout.format ||
        view->desc.alpha_mode != layout.alpha_mode || (view->access & access) != access)
        return false;
    G2DSurfaceView checked{};
    return g2d_surface_wrap(&checked, &view->desc, view->pixels, view->bytes, view->access) == G2D_OK;
}

struct Axis
{
    uint32_t source, target, count;
};

Axis clipped_axis(int32_t source, int32_t target, uint32_t count, uint32_t source_limit, uint32_t target_limit)
{
    int64_t first = 0;
    if (source < 0) first = -int64_t(source);
    if (target < 0 && first < -int64_t(target)) first = -int64_t(target);
    int64_t last = count;
    if (last > int64_t(source_limit) - source) last = int64_t(source_limit) - source;
    if (last > int64_t(target_limit) - target) last = int64_t(target_limit) - target;
    if (last <= first) return {};
    return {uint32_t(source + first), uint32_t(target + first), uint32_t(last - first)};
}

uint32_t packed_color(uint32_t format, G2DColor color)
{
    const uint8_t first = format == G2D_RGBA8888 ? color.r : color.b;
    const uint8_t third = format == G2D_RGBA8888 ? color.b : color.r;
    return first | (uint32_t(color.g) << 8) | (uint32_t(third) << 16) | (uint32_t(color.a) << 24);
}
} // namespace

CopyProbeResult NvidiaCopyBackend::initialize(const BootRegisters &io, GspSession &session, BootResult *graphics,
                                               const Scanout &output)
{
    registers_    = io;
    session_      = &session;
    architecture_ = session.architecture;
    return open_channels(graphics, output);
}

CopyProbeResult NvidiaCopyBackend::open_channels(BootResult *graphics, const Scanout &output)
{
    const auto &io = registers_;
    auto &session = *session_;
    retired_ = false;
    GrContextLayout layout{};
    if (graphics) *graphics = query_gr_context(io, session, kSurfaceArenaBytes, layout);
    bool try_gr = graphics && graphics->status == G2D_OK;
    const auto &display = output.framebuffer.desc;
    const uint64_t pixels = uint64_t(display.width) * display.height;
    uint64_t transfer_bytes = try_gr && output.framebuffer.pixels && pixels <= kMaxCopyTransferBytes / 4
                                  ? pixels * 4 : 0;
    for (;;)
    {
        CopyProbeResult probe{};
        probe.result = channel_.open(io, session, try_gr ? layout.arena_bytes : kSurfaceArenaBytes,
                                     try_gr ? kGrArenaAlignment : kPageBytes, output.console.pages, transfer_bytes);
        if (probe.result.status != G2D_OK)
        {
            if (try_gr && session.can_submit())
            {
                // A failed open can leave an RM client alive. Wait for its
                // release before reusing the client ID or DMA storage.
                const auto closed = close_after_probe(channel_);
                probe.result.published = channel_.published();
                if (closed.status == G2D_OK && session.can_submit())
                {
                    *graphics = probe.result;
                    // Compact staging can make room to admit both engines.
                    try_gr = probe.result.status == G2D_NO_MEMORY && transfer_bytes > kCopyStagingBytes;
                    transfer_bytes = 0;
                    continue;
                }
            }
            probe.engine = channel_.engine();
            probe.runlist = channel_.runlist();
            return probe;
        }
        probe = verify_copy(channel_);
        checked_ = probe.result.status == G2D_OK;
        if (!checked_)
        {
            close_after_probe(channel_);
            probe.result.published = channel_.published();
            return probe;
        }
        if (!try_gr) return probe;

        *graphics = prepare_gr_video(channel_, layout, architecture_);
        if (graphics->status == G2D_OK)
            *graphics = graphics_.open(io, session, layout, channel_.video_pages());
        if (graphics->status == G2D_OK)
            *graphics = verify_gr(channel_, graphics_);
        compute_ = graphics->status == G2D_OK;

        if (!compute_)
        {
            const BootResult closed = close_after_probe(graphics_);
            checked_ = closed.status == G2D_OK && channel_.usable();
        }
        graphics->published = graphics_.published();
        // Retry with regular staging once RM has released any published GR
        // mappings, so CE can safely free the arena and the optional DMA buffer.
        const bool retry = graphics->status == G2D_NO_MEMORY && !graphics->published &&
                           channel_.transfer_buffer().bytes > kCopyStagingBytes;
        if (!retry || !checked_) return probe;
        const BootResult copy_closed = close_after_probe(channel_);
        checked_ = false;
        if (copy_closed.status != G2D_OK)
        {
            *graphics = copy_closed;
            return probe;
        }
        transfer_bytes = 0;
    }
}

G2DStatus NvidiaCopyBackend::install()
{
    if (!checked_ || !channel_.usable()) return G2D_DEVICE_LOST;
    const auto binding = firmware_output_status();
    if (binding != G2D_OK) return binding;
    const uint64_t graphics_caps = compute_ ? G2D_CAP_COMPOSITE | G2D_CAP_PEEK_MASK : 0;
    const char *name = nullptr;
    switch (architecture_)
    {
    case GspArchitecture::Turing: name = compute_ ? "NVIDIA Turing GR/CE" : "NVIDIA Turing CE"; break;
    case GspArchitecture::Ampere: name = compute_ ? "NVIDIA Ampere GR/CE" : "NVIDIA Ampere CE"; break;
    case GspArchitecture::Ada: name = compute_ ? "NVIDIA Ada GR/CE" : "NVIDIA Ada CE"; break;
    case GspArchitecture::Blackwell: name = compute_ ? "NVIDIA Blackwell GR/CE" : "NVIDIA Blackwell CE"; break;
    }
    const G2DDriverDesc desc{G2D_DRIVER_ABI_VERSION_3, sizeof(G2DDriverDesc), name,
                             G2D_CAP_FILL | G2D_CAP_BLIT | graphics_caps};
    const auto display = display_ops();
    const G2DDriverDisplayOps3 ops{
        {G2D_DRIVER_ABI_VERSION_3, sizeof(G2DDriverDisplayOps3),
         {G2D_DRIVER_ABI_VERSION, sizeof(G2DDriverOps), query, create, release, upload, download, submit, poll, quiesce},
         batch, upload_region, upload_regions},
        display_.framebuffer.pixels ? &display.region.display : nullptr};
    return g2d_register_driver3(&desc, &ops.driver, this);
}

BootResult NvidiaCopyBackend::configure_display(const Scanout &output)
{
    if (!checked_ || !channel_.usable()) return {"scanout-backend", G2D_DEVICE_LOST};
    if (!compute_) return {"scanout-composite", G2D_UNSUPPORTED};
    auto result = check_scanout(channel_, output);
    Scanout selected = output;
    ConsoleScanout deferred{};
    if (output.console.pages.bytes && (result.status == G2D_BUSY || result.status == G2D_UNSUPPORTED))
    {
        selected.console = {};
        const auto gop = check_scanout(channel_, selected);
        if (gop.status != G2D_OK) return result;

        // Use the firmware mapping while the CE alias lacks pixel proof.
        // A flat or changing console can be rechecked after a frame is visible.
        if (result.status == G2D_BUSY) deferred = output.console;
        result = {deferred.pages.bytes ? "scanout-console-deferred" : "scanout-console-gop",
                  G2D_OK, gop.detail, nullptr, channel_.published()};
    }
    if (result.status != G2D_OK) return result;
    display_ = selected;
    display_verified_ = false;
    reported_transfers_ = 0;
    deferred_console_ = deferred;
    next_console_probe_ = 0;
    return result;
}

G2DStatus NvidiaCopyBackend::probe_deferred_console()
{
    if (!deferred_console_.pages.bytes) return G2D_OK;
    const uint64_t now = gpu_now_ns();
    if (now < next_console_probe_) return G2D_OK;
    next_console_probe_ = now + kConsoleProbeIntervalNs;

    // Presentation runs in the G2D executor. Both the GOP publication and
    // this retry are serialized with uploads and other CE submissions.
    const Scanout console{display_.framebuffer, deferred_console_};
    const auto result = check_scanout(channel_, console);
    if (result.status == G2D_BUSY) return G2D_OK;
    deferred_console_ = {};
    graphics_diagnostics_printf("gpu nvidia: deferred-console stage=%s status=%d detail=0x%x\n",
                               result.stage, int(result.status), result.detail);
    if (result.status == G2D_OK)
    {
        display_.console = console.console;
        display_verified_ = false;
    }
    if (result.status == G2D_TIMED_OUT || result.status == G2D_DEVICE_LOST) return result.status;
    return channel_.usable() ? G2D_OK : G2D_DEVICE_LOST;
}

G2DDisplayRegionOps2 NvidiaCopyBackend::display_ops() const
{
    // Permanent GOP output stages all split copies before touching the display.
    // A console alias or pending transition cannot offer that same guarantee.
    const uint32_t flags =
        !native_display() && !deferred_console_.pages.bytes ? G2D_DISPLAY_BUSY_PRESERVES_SCANOUT : 0U;
    return {{{G2D_DISPLAY_ABI_VERSION, sizeof(G2DDisplayRegionOps2), present, present_damage}, present_regions}, flags};
}

G2DStatus NvidiaCopyBackend::install_display()
{
    if (!display_.framebuffer.pixels) return G2D_UNSUPPORTED;
    const auto binding = firmware_output_status();
    if (binding != G2D_OK) return binding;
    const auto ops = display_ops();
    return g2d_register_display(this, &ops.region.display);
}

G2DStatus NvidiaCopyBackend::present(void *context, void *object, const G2DSurfaceDesc *desc)
{
    return present_damage(context, object, desc, nullptr);
}

G2DStatus NvidiaCopyBackend::present_damage(void *context, void *object, const G2DSurfaceDesc *desc,
                                               const G2DRect *damage)
{
    if (!desc) return G2D_INVALID;
    const G2DRect full{0, 0, desc->width, desc->height};
    return present_regions(context, object, desc, damage ? damage : &full, 1);
}

G2DStatus NvidiaCopyBackend::present_regions(void *context, void *object, const G2DSurfaceDesc *desc,
                                                const G2DRect *regions, uint32_t count)
{
    auto &self = from(context);
    const Surface *surface = self.lookup(object);
    if (!surface || !desc) return G2D_INVALID;
    const auto &layout = surface->desc;
    const auto &display = self.display_.framebuffer.desc;
    if (layout.width != desc->width || layout.height != desc->height || layout.format != desc->format ||
        layout.alpha_mode != desc->alpha_mode || layout.stride_bytes != desc->stride_bytes)
        return G2D_INVALID;
    if (display.width != layout.width || display.height != layout.height || display.format != layout.format)
        return G2D_UNSUPPORTED;
    if (self.ticket_.sequence) return G2D_BUSY;
    const auto pixels = surface->pixels(0, 0);
    const bool fixed_gop = !self.native_display() && !self.deferred_console_.pages.bytes;
    const bool full = regions && count == 1 && regions[0].x == 0 && regions[0].y == 0 &&
                      regions[0].width == layout.width && regions[0].height == layout.height;
    for (;;)
    {
        const bool native = self.native_display();
        const char *mode = native ? "console" : "hybrid";
        const uint32_t transfer_bit = 1U << (2U * unsigned(native) + unsigned(!full));
        const bool report_transfer = !(self.reported_transfers_ & transfer_bit);
        const uint64_t started = report_transfer ? gpu_now_ns() : 0;
        ScanoutTransfer transfer{};
        const auto status = present_scanout(self.channel_, self.display_, pixels, regions, count, transfer);
        if (status != G2D_OK)
            return status == G2D_NO_MEMORY && fixed_gop ? G2D_BUSY : status;
        const uint64_t present_us = report_transfer ? (gpu_now_ns() - started) / 1000 : 0;

        if (!self.display_verified_)
        {
            const auto verification = verify_scanout_pixels(self.channel_, self.display_, pixels, regions, count);
            const auto &observed = verification.result;
            const auto &first = regions[0];
            graphics_diagnostics_printf("gpu nvidia: first-present mode=%s width=%u height=%u stage=%s "
                                       "status=%d detail=0x%x region=%d,%d,%u,%u regions=%u\n",
                                       mode, layout.width, layout.height, observed.stage, int(observed.status),
                                       observed.detail, first.x, first.y, first.width, first.height, count);
            if (verification.console_mapping_mismatch)
            {
                // Both CE readbacks matched. Publish the same damaged regions via
                // GOP once. Clearing the alias prevents another direct attempt.
                self.display_.console = {};
                continue;
            }
            if (observed.status != G2D_OK)
                return observed.status == G2D_TIMED_OUT ? G2D_TIMED_OUT : G2D_DEVICE_LOST;
            self.display_verified_ = true;
        }
        if (report_transfer)
        {
            self.reported_transfers_ |= transfer_bit;
            graphics_diagnostics_printf("gpu nvidia: scanout-transfer mode=%s scope=%s regions=%u "
                                       "ce_batches=%u ce_bytes=%llu staging_bytes=%u present_us=%llu\n",
                                       mode, full ? "frame" : "damage", count, transfer.batches,
                                       transfer.bytes, transfer.staging_bytes, present_us);
        }
        break;
    }
    return self.probe_deferred_console();
}

BootResult NvidiaCopyBackend::stop()
{
    checked_ = false;
    compute_ = false;
    if (session_ && !retired_)
    {
        // BAR1 may have moved without breaking the BAR0 RM transport. Retire
        // the channels in that case, but leave GOP unavailable to the caller.
        const auto binding = check_active_pci_binding(session_->pci, false);
        if (binding.status != G2D_OK)
            return {"stop-pci-binding", G2D_DEVICE_LOST, binding.detail, nullptr,
                    graphics_.published() || channel_.published()};
    }
    const auto graphics = graphics_.close();
    // The GR page tables still name the CE allocation until RM releases
    // both graphics clients. Keep its backing even if CE itself is idle.
    if (graphics.status != G2D_OK) return graphics;
    const auto result = channel_.close();
    retired_ = result.status == G2D_OK;
    if (retired_) ticket_ = {};
    return result;
}

bool NvidiaCopyBackend::can_restart() const
{
    // stop() proves retirement of the channels. Core unregistration also
    // has to release their resident surfaces before this arena can be reused.
    return retired_ && !live_ && display_.framebuffer.pixels && session_ && session_->can_submit();
}

BootResult NvidiaCopyBackend::restart()
{
    if (!can_restart()) return {"restart-retirement", G2D_UNSUPPORTED};
    auto binding = check_active_pci_binding(session_->pci);
    if (binding.status != G2D_OK) return binding;
    // Check alarms that arrived after the last release acknowledgement,
    // before a new RM client or any device-visible allocation is created.
    auto events = gsp_drain_events(*session_, registers_, "restart-gsp-queue");
    if (events.status != G2D_OK)
    {
        if (events.status == G2D_PENDING) events.status = G2D_BUSY;
        return events;
    }
    // A sequencer record can change the binding that was just verified.
    binding = check_active_pci_binding(session_->pci);
    if (binding.status != G2D_OK) return binding;
    // Retain the selected display route. An alias that failed verification
    // was already cleared and must not be mapped again on a retry.
    const Scanout output{display_.framebuffer, deferred_console_.pages.bytes ? deferred_console_ : display_.console};
    BootResult graphics{};
    const auto copy = open_channels(&graphics, output);
    if (copy.result.status != G2D_OK) return copy.result;
    if (graphics.status != G2D_OK) return graphics;
    return configure_display(output);
}

CopyPixels NvidiaCopyBackend::Surface::pixels(uint32_t x, uint32_t y) const
{
    const uint32_t pitch = desc.width * 4;
    const uint64_t start = uint64_t(y) * pitch + uint64_t(x) * 4;
    return {kCopyVideoVa + offset + start, bytes - start, pitch};
}

NvidiaCopyBackend::Surface *NvidiaCopyBackend::lookup(void *object)
{
    const auto base = reinterpret_cast<uintptr_t>(surfaces_);
    const auto pointer = reinterpret_cast<uintptr_t>(object);
    if (pointer < base || pointer - base >= sizeof(surfaces_) || (pointer - base) % sizeof(Surface))
        return nullptr;
    auto *surface = &surfaces_[(pointer - base) / sizeof(Surface)];
    return surface->bytes ? surface : nullptr;
}

G2DStatus NvidiaCopyBackend::query(void *context, const G2DCommand *command)
{
    const auto &self = from(context);
    if (!self.channel_.usable() || (self.compute_ && !self.graphics_.usable())) return G2D_DEVICE_LOST;
    if (!command || command->struct_size < sizeof(*command)) return G2D_INVALID;
    const bool fill = command->type == G2D_OP_FILL;
    const bool blit = command->type == G2D_OP_BLIT;
    const bool blend = command->type == G2D_OP_COMPOSITE;
    if ((fill && command->mode) || (!fill && command->src == command->dst && !self.compute_) ||
        (blit && (command->mode > (self.compute_ ? G2D_COPY_RGB_OPAQUE : G2D_COPY_RGBA) ||
                  command->alpha_threshold > 255)) ||
        (blend && (!self.compute_ || command->mode > G2D_BLEND_LEGACY_PEEK_RESOLVE)) ||
        (!fill && !blit && !blend))
        return G2D_UNSUPPORTED;
    G2DSurfaceDesc target{}, source{};
    if (g2d_surface_describe(command->dst, &target) != G2D_OK ||
        (!fill && g2d_surface_describe(command->src, &source) != G2D_OK))
        return G2D_INVALID;
    if (!supported(target) || (!fill && (!supported(source) || (!self.compute_ && source.format != target.format))) ||
        (blend && (source.alpha_mode != G2D_ALPHA_STRAIGHT || target.alpha_mode != G2D_ALPHA_STRAIGHT)))
        return G2D_UNSUPPORTED;
    return G2D_OK;
}

G2DStatus NvidiaCopyBackend::create(void *context, const G2DSurfaceDesc *desc, void **object)
{
    if (!object) return G2D_INVALID;
    *object = nullptr;
    if (!desc) return G2D_INVALID;
    auto &self = from(context);
    if (!self.channel_.usable()) return G2D_DEVICE_LOST;
    if (!supported(*desc)) return G2D_UNSUPPORTED;

    Surface *slot = nullptr;
    for (auto &candidate : self.surfaces_)
    {
        if (candidate.bytes) continue;
        slot = &candidate;
        break;
    }
    if (!slot) return G2D_NO_MEMORY;
    // Keep the device layout packed; uploads and readbacks preserve each CPU
    // view's own pitch. The offset-ordered list reuses freed contiguous gaps.
    const uint64_t span = uint64_t(desc->width) * desc->height * 4;
    const uint64_t bytes = (span + kPageBytes - 1) & ~(uint64_t(kPageBytes) - 1);
    uint64_t offset = 0, occupied = 0;
    Surface **link = &self.live_;
    while (*link && bytes > (*link)->offset - offset)
    {
        offset = (*link)->offset + (*link)->bytes;
        occupied += (*link)->bytes;
        link = &(*link)->next;
    }
    if (bytes > kResidentBytes - offset)
    {
        if (bytes > kResidentBytes - occupied) return G2D_NO_MEMORY;
        const G2DStatus status = self.compact_surfaces();
        if (status != G2D_OK) return status;
        offset = occupied;
    }
    *slot = {*desc, offset, bytes, *link};
    *link = slot;
    *object = slot;
    return G2D_OK;
}

G2DStatus NvidiaCopyBackend::compact_surfaces()
{
    // The G2D executor serializes residency changes with GR, CE and scanout.
    if (ticket_.sequence || channel_.pending()) return G2D_BUSY;
    auto commands = channel_.begin_batch();
    const auto copy = [&](uint64_t source, uint64_t target, uint64_t bytes) {
        return commands.blit({kCopyVideoVa + source, bytes, kPageBytes}, {kCopyVideoVa + target, bytes, kPageBytes},
                             kPageBytes / sizeof(uint32_t), uint32_t(bytes / kPageBytes));
    };

    uint64_t target = 0;
    for (const auto *surface = live_; surface; surface = surface->next)
    {
        const uint64_t shift = surface->offset - target;
        if (shift)
        {
            // Move toward lower addresses, reading each group before a
            // later copy can overwrite it. A narrow gap uses private VRAM
            // scratch to keep the number of ordered CE launches bounded.
            const uint64_t limit = shift < kRelocationScratchBytes ? kRelocationScratchBytes : shift;
            for (uint64_t at = 0; at < surface->bytes;)
            {
                const uint64_t remaining = surface->bytes - at;
                const uint64_t count = remaining < limit ? remaining : limit;
                G2DStatus status;
                if (count > shift)
                {
                    status = copy(surface->offset + at, kResidentBytes, count);
                    if (status == G2D_OK) status = copy(kResidentBytes, target + at, count);
                }
                else
                    status = copy(surface->offset + at, target + at, count);
                if (status != G2D_OK) return status;
                at += count;
            }
        }
        target += surface->bytes;
    }
    const auto result = channel_.submit_and_wait(commands);
    graphics_diagnostics_printf("gpu nvidia: resident-compaction resident_bytes=%llu status=%d\n",
                                (unsigned long long)target, int(result.status));
    if (result.status != G2D_OK)
    {
        // Old offsets may address a partially moved image. G2D must retire
        // the channel before using any of this storage again.
        return result.status == G2D_TIMED_OUT ? result.status : G2D_DEVICE_LOST;
    }

    target = 0;
    for (auto *surface = live_; surface; surface = surface->next)
    {
        surface->offset = target;
        target += surface->bytes;
    }
    return G2D_OK;
}

void NvidiaCopyBackend::release(void *context, void *object)
{
    auto &self = from(context);
    for (Surface **link = &self.live_; *link; link = &(*link)->next)
    {
        if (*link != object) continue;
        Surface *surface = *link;
        *link = surface->next;
        *surface = {};
        return;
    }
}

G2DStatus NvidiaCopyBackend::upload(void *context, void *object, const G2DSurfaceView *host)
{
    if (!host) return G2D_INVALID;
    const G2DRect full{0, 0, host->desc.width, host->desc.height};
    return upload_regions(context, object, host, &full, 1);
}

G2DStatus NvidiaCopyBackend::upload_region(void *context, void *object, const G2DSurfaceView *host,
                                              const G2DRect *rect)
{
    return upload_regions(context, object, host, rect, 1);
}

G2DStatus NvidiaCopyBackend::upload_regions(void *context, void *object, const G2DSurfaceView *host,
                                               const G2DRect *rects, uint32_t count)
{
    auto &self = from(context);
    const auto *surface = self.lookup(object);
    if (!surface || !rects || !count || count > G2D_UPLOAD_MAX_REGIONS ||
        !matching_view(host, surface->desc.width, surface->desc.height, surface->desc, G2D_ACCESS_READ))
        return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!contains(surface->desc, rects[i])) return G2D_INVALID;
    if (!self.channel_.usable()) return G2D_DEVICE_LOST;
    if (self.channel_.pending()) return G2D_BUSY;

    const auto staging = self.channel_.transfer_buffer();
    auto commands = self.channel_.begin_batch();
    uint32_t used = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = rects[i];
        const uint32_t pitch = rect.width * 4;
        for (uint32_t row = 0; row < rect.height;)
        {
            if (staging.bytes - used < pitch)
            {
                const G2DStatus status = self.channel_.submit_and_wait(commands).status;
                if (status != G2D_OK) return status;
                commands = self.channel_.begin_batch();
                used = 0;
            }
            const uint32_t available = (staging.bytes - used) / pitch;
            const uint32_t rows = available < rect.height - row ? available : rect.height - row;
            const CopyPixels upload{staging.gpu_va + used, uint64_t(rows) * pitch, pitch};
            const uint32_t x = uint32_t(rect.x), y = uint32_t(rect.y) + row;
            const G2DStatus status = commands.blit(upload, surface->pixels(x, y), rect.width, rows);
            if (status != G2D_OK) return status;
            const auto *source = static_cast<const uint8_t *>(host->pixels) + uint64_t(y) * host->desc.stride_bytes +
                                 uint64_t(x) * 4;
            for (uint32_t copied = 0; copied < rows; ++copied)
                staging.write(used + copied * pitch, source + uint64_t(copied) * host->desc.stride_bytes, pitch);
            used += rows * pitch;
            row += rows;
        }
    }
    return self.channel_.submit_and_wait(commands).status;
}

G2DStatus NvidiaCopyBackend::download(void *context, void *object, const G2DRect *rect, G2DSurfaceView *host)
{
    auto &self = from(context);
    const auto *surface = self.lookup(object);
    if (!surface || !rect || !contains(surface->desc, *rect) ||
        !matching_view(host, rect->width, rect->height, surface->desc, G2D_ACCESS_WRITE))
        return G2D_INVALID;
    if (!self.channel_.usable()) return G2D_DEVICE_LOST;
    if (self.channel_.pending()) return G2D_BUSY;

    const auto staging = self.channel_.transfer_buffer();
    const uint32_t pitch = rect->width * 4;
    const uint32_t rows_per_copy = staging.bytes / pitch;
    for (uint32_t row = 0; row < rect->height;)
    {
        const uint32_t rows = rows_per_copy < rect->height - row ? rows_per_copy : rect->height - row;
        const CopyPixels readback{staging.gpu_va, uint64_t(rows) * pitch, pitch};
        auto commands = self.channel_.begin_batch();
        G2DStatus status = commands.blit(surface->pixels(uint32_t(rect->x), uint32_t(rect->y) + row), readback,
                                         rect->width, rows);
        if (status == G2D_OK) status = self.channel_.submit_and_wait(commands).status;
        if (status != G2D_OK) return status;
        for (uint32_t copied = 0; copied < rows; ++copied)
            staging.read(static_cast<uint8_t *>(host->pixels) + uint64_t(row + copied) * host->desc.stride_bytes,
                         copied * pitch, pitch);
        row += rows;
    }
    return G2D_OK;
}

G2DStatus NvidiaCopyBackend::encode(CopyBatch &commands, const G2DDriverOperation &op)
{
    const auto *target = lookup(op.dst);
    if (!target || op.struct_size < sizeof(op)) return G2D_INVALID;
    if (op.type == G2D_OP_FILL)
    {
        if (op.mode) return G2D_UNSUPPORTED;
        const Axis x = clipped_axis(0, op.rect.x, op.rect.width, op.rect.width, target->desc.width);
        const Axis y = clipped_axis(0, op.rect.y, op.rect.height, op.rect.height, target->desc.height);
        if (!x.count || !y.count) return G2D_OK;
        return commands.fill(target->pixels(x.target, y.target), x.count, y.count,
                             packed_color(target->desc.format, op.color));
    }
    if (op.type != G2D_OP_BLIT || op.mode != G2D_COPY_RGBA || op.alpha_threshold > 255) return G2D_UNSUPPORTED;
    const auto *source = lookup(op.src);
    if (!source) return G2D_INVALID;
    if (source == target || source->desc.format != target->desc.format) return G2D_UNSUPPORTED;
    const Axis x = clipped_axis(op.rect.x, op.dst_x, op.rect.width, source->desc.width, target->desc.width);
    const Axis y = clipped_axis(op.rect.y, op.dst_y, op.rect.height, source->desc.height, target->desc.height);
    if (!x.count || !y.count) return G2D_OK;
    return commands.blit(source->pixels(x.source, y.source), target->pixels(x.target, y.target), x.count, y.count);
}

G2DStatus NvidiaCopyBackend::submit(void *context, const G2DDriverOperation *op, G2DDriverFence ticket)
{
    return batch(context, op, 1, ticket);
}

G2DStatus NvidiaCopyBackend::encode_pixel(const G2DDriverOperation &op, PixelDispatch &job)
{
    job = {};
    const auto *target = lookup(op.dst);
    if (!target || op.struct_size < sizeof(op)) return G2D_INVALID;
    constexpr uint64_t gr_offset = kGrVideoVa - kCopyVideoVa;
    if (op.type == G2D_OP_FILL)
    {
        if (op.mode) return G2D_UNSUPPORTED;
        const Axis x = clipped_axis(0, op.rect.x, op.rect.width, op.rect.width, target->desc.width);
        const Axis y = clipped_axis(0, op.rect.y, op.rect.height, op.rect.height, target->desc.height);
        if (!x.count || !y.count) return G2D_OK;
        const CopyPixels output = target->pixels(x.target, y.target);
        job = {0, output.gpu_va + gr_offset, 0, output.pitch, x.count, y.count, G2D_OP_FILL, 0, 0, 0,
               packed_color(target->desc.format, op.color), 0};
        return G2D_OK;
    }
    const bool blend = op.type == G2D_OP_COMPOSITE;
    const bool blit = op.type == G2D_OP_BLIT;
    if ((!blend && !blit) || (blend && op.mode > G2D_BLEND_LEGACY_PEEK_RESOLVE) ||
        (blit && (op.mode > G2D_COPY_RGB_OPAQUE || op.alpha_threshold > 255)))
        return G2D_UNSUPPORTED;
    const auto *source = lookup(op.src);
    if (!source) return G2D_INVALID;
    if (blend && (source->desc.alpha_mode != G2D_ALPHA_STRAIGHT || target->desc.alpha_mode != G2D_ALPHA_STRAIGHT))
        return G2D_UNSUPPORTED;
    const Axis x = clipped_axis(op.rect.x, op.dst_x, op.rect.width, source->desc.width, target->desc.width);
    const Axis y = clipped_axis(op.rect.y, op.dst_y, op.rect.height, source->desc.height, target->desc.height);
    if (!x.count || !y.count) return G2D_OK;
    const CopyPixels input = source->pixels(x.source, y.source), output = target->pixels(x.target, y.target);
    const bool same_surface = source == target;
    if (blend && same_surface)
    {
        // A thread writing the target must never overwrite another thread's source.
        const uint64_t distance = input.gpu_va < output.gpu_va ? output.gpu_va - input.gpu_va
                                                              : input.gpu_va - output.gpu_va;
        const uint64_t span = uint64_t(y.count - 1) * input.pitch + uint64_t(x.count) * 4;
        if (distance < span) return G2D_UNSUPPORTED;
    }
    const uint32_t copy_shift = blit && same_surface
        ? pack_copy_shift(int32_t(x.target) - int32_t(x.source), int32_t(y.target) - int32_t(y.source)) : 0;
    job = {input.gpu_va + gr_offset, output.gpu_va + gr_offset, input.pitch, output.pitch, x.count, y.count, op.type,
           op.mode, op.alpha_threshold, source->desc.format != target->desc.format, 0, copy_shift};
    return G2D_OK;
}

G2DStatus NvidiaCopyBackend::batch(void *context, const G2DDriverOperation *ops, uint32_t count,
                                     G2DDriverFence ticket)
{
    auto &self = from(context);
    if (!self.channel_.usable()) return G2D_DEVICE_LOST;
    if (self.ticket_.sequence || self.channel_.pending()) return G2D_BUSY;
    if (!ops || !count || count > G2D_MAX_COMMANDS || !ticket.sequence || !ticket.device_generation)
        return G2D_INVALID;
    G2DStatus accepted;
    if (self.compute_)
    {
        uint32_t jobs = 0;
        for (uint32_t i = 0; i < count; ++i)
        {
            const auto status = self.encode_pixel(ops[i], self.jobs_[jobs]);
            if (status != G2D_OK) return status;
            jobs += self.jobs_[jobs].width != 0;
        }
        accepted = jobs ? self.graphics_.submit(self.jobs_, jobs).status : G2D_OK;
    }
    else
    {
        auto commands = self.channel_.begin_batch();
        for (uint32_t i = 0; i < count; ++i)
        {
            const G2DStatus status = self.encode(commands, ops[i]);
            if (status != G2D_OK) return status;
        }
        accepted = commands.empty() ? G2D_OK : self.channel_.submit(commands).status;
    }
    if (accepted == G2D_OK || accepted == G2D_PENDING) self.ticket_ = ticket;
    return accepted;
}

G2DStatus NvidiaCopyBackend::poll(void *context, G2DDriverFence ticket)
{
    auto &self = from(context);
    if (!self.ticket_.sequence || self.ticket_.sequence != ticket.sequence ||
        self.ticket_.device_generation != ticket.device_generation)
        return G2D_INVALID;
    const G2DStatus status = self.compute_ ? self.graphics_.poll().status : self.channel_.poll().status;
    if (status == G2D_OK) self.ticket_ = {};
    return status;
}
} // namespace gpu::nvidia

#include "vega10_backend.h"

#include <graphics/diagnostic_log.h>
#include <graphics/scanout_sample.h>

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu::amd {
namespace {
static_assert(G2D_MAX_COMMANDS == kVegaMecBatch);
static_assert(kVegaDesktopBytes - kVegaWorkspaceBytes == G2D_DEVICE_CACHE_BYTES);

bool supported(const G2DSurfaceDesc &desc)
{
    return desc.width && desc.height && desc.width <= 8192 && desc.height <= 8192 &&
           desc.stride_bytes >= uint64_t(desc.width) * 4 && desc.stride_bytes <= __SIZE_MAX__ / desc.height &&
           (desc.format == G2D_BGRA8888 || desc.format == G2D_RGBA8888) &&
           (desc.alpha_mode == G2D_ALPHA_STRAIGHT || desc.alpha_mode == G2D_ALPHA_OPAQUE);
}

uint64_t resident_size(const G2DSurfaceDesc &desc)
{
    return (uint64_t(desc.width) * desc.height * 4 + kVegaVramPageBytes - 1) & ~(kVegaVramPageBytes - 1);
}

bool region_in(const G2DSurfaceDesc &desc, const G2DRect &rect)
{
    return rect.x >= 0 && rect.y >= 0 && rect.width && rect.height && uint64_t(rect.x) + rect.width <= desc.width &&
           uint64_t(rect.y) + rect.height <= desc.height;
}

bool view_matches(const G2DSurfaceView *view, uint32_t width, uint32_t height, const G2DSurfaceDesc &desc,
                  uint32_t access)
{
    return view && view->pixels && (view->access & access) == access && supported(view->desc) &&
           view->desc.width == width && view->desc.height == height && view->desc.format == desc.format &&
           view->desc.alpha_mode == desc.alpha_mode &&
           view->bytes >= (height - 1) * view->desc.stride_bytes + uint64_t(width) * 4 &&
           view->bytes <= __UINTPTR_MAX__ - reinterpret_cast<uintptr_t>(view->pixels);
}

bool supports_op(uint32_t type, uint32_t mode, uint32_t threshold)
{
    switch (type)
    {
    case G2D_OP_FILL: return mode == 0;
    case G2D_OP_BLIT: return mode <= G2D_COPY_RGB_OPAQUE && threshold <= 255;
    case G2D_OP_COMPOSITE: return mode <= G2D_BLEND_LEGACY_PEEK_RESOLVE;
    default: return false;
    }
}

struct Axis
{
    uint32_t source, target, count;
};

Axis clip_axis(int32_t source, int32_t target, uint32_t length, uint32_t source_size, uint32_t target_size)
{
    const int64_t first = source < target ? source : target;
    const int64_t skip  = first < 0 ? -first : 0;
    const int64_t src = source + skip, dst = target + skip;
    int64_t       count = int64_t(length) - skip;
    if (count > int64_t(source_size) - src) count = int64_t(source_size) - src;
    if (count > int64_t(target_size) - dst) count = int64_t(target_size) - dst;
    return count > 0 ? Axis{uint32_t(src), uint32_t(dst), uint32_t(count)} : Axis{};
}

uint32_t color_word(uint32_t format, G2DColor color)
{
    const bool bgra = format == G2D_BGRA8888;
    return uint32_t(bgra ? color.b : color.r) | (uint32_t(color.g) << 8) | (uint32_t(bgra ? color.r : color.b) << 16) |
           (uint32_t(color.a) << 24);
}
} // namespace

VegaComputeTest VegaBackend::initialize(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram workspace,
                                        uint64_t physical, const VegaFirmwareLayout &boot,
                                        const VegaFirmwareLayout &mec, VegaPayload rlc)
{
    if (ready_ || queue_.published() || psp_.published() || workspace.bytes <= kVegaWorkspaceBytes ||
        workspace.bytes > kVegaDesktopBytes || (workspace.bytes & (kVegaTmrBytes - 1)))
        return VegaComputeTest{
            {"mec-desktop-memory", G2D_INVALID}
        };
    const auto scratch = workspace.slice(0, kVegaWorkspaceBytes);
    const auto pixels  = workspace.slice(kVegaWorkspaceBytes, workspace.bytes - kVegaWorkspaceBytes);
    auto       test    = start_vega_compute(io, doorbell, scratch, pixels, physical, boot, mec, rlc, psp_, queue_);
    if (test.result.status != G2D_OK && queue_.published()) test.mec_park = stop();
    if (psp_.published() && (!test.mec_park.stage || test.mec_park.status == G2D_OK)) test.psp_park = psp_.park();
    if (test.result.status != G2D_OK) return test;
    if (test.psp_park.status != G2D_OK)
    {
        test.result   = test.psp_park;
        test.mec_park = stop();
        return test;
    }
    io_     = io;
    pixels_ = pixels;
    ready_  = true;
    restartable_     = true;
    output_verified_ = false;
    return test;
}

G2DStatus VegaBackend::install()
{
    if (!ready_) return G2D_DEVICE_LOST;
    if (output_pending_)
    {
        // The probe kept the verified MEC queue while DCE completed a flip.
        // Re-select output before making any drawing callbacks visible.
        const auto output = configure_output(workspace_, console_);
        if (output.status != G2D_OK && output.status != G2D_UNSUPPORTED) return output.status;
    }
    const bool combined = framebuffer_.pixels != nullptr;
    if (combined)
    {
        const auto checked = firmware_output_status();
        if (checked != G2D_OK) return checked;
    }
    constexpr G2DDriverDesc desc{G2D_DRIVER_ABI_VERSION_3, sizeof(G2DDriverDesc), "AMD Vega10 MEC",
                                 G2D_CAP_FILL | G2D_CAP_BLIT | G2D_CAP_COMPOSITE | G2D_CAP_PEEK_MASK};
    const auto display = display_ops();
    const G2DDriverDisplayOps3 ops{
        {G2D_DRIVER_ABI_VERSION_3, uint32_t(combined ? sizeof(G2DDriverDisplayOps3) : sizeof(G2DDriverOps3)),
         {G2D_DRIVER_ABI_VERSION, sizeof(G2DDriverOps), query, create, release, upload, download, submit, poll, quiesce},
         batch, upload_region, upload_regions},
        combined ? &display.region.display : nullptr
    };
    return g2d_register_driver3(&desc, &ops.driver, this);
}

VegaStatus VegaBackend::stop()
{
    ready_            = false;
    const auto status = queue_.published() ? queue_.park() : VegaStatus{"mec-park", G2D_OK};
    if (status.status == G2D_OK) ticket_ = {};
    return status;
}

bool VegaBackend::can_restart() const
{
    // The G2D core must unpublish the queues and release every resident object
    // before the existing arena can be used for the restart pixel test.
    return restartable_ && retired() && !live_ && !ticket_.sequence && framebuffer_.pixels;
}

VegaComputeTest VegaBackend::restart()
{
    VegaComputeTest test{{"mec-restart-retirement", G2D_BUSY}};
    if (!can_restart()) return test;
    test.reserved = psp_.published();
    if (!psp_.firmware_retained())
    {
        restartable_ = false;
        test.result = {"mec-restart-psp-continuity", G2D_UNSUPPORTED};
        return test;
    }
    const auto binding = firmware_output_status();
    if (binding != G2D_OK)
    {
        test.result = {"mec-restart-display-binding", binding};
        return test;
    }
    test.result = queue_.restart();
    if (test.result.status == G2D_OK)
    {
        test = verify_vega_compute(queue_, pixels_);
        test.reserved = true;
    }
    if (test.result.status != G2D_OK)
    {
        if (queue_.published()) test.mec_park = stop();
        return test;
    }
    ready_ = true;
    output_verified_ = false;
    return test;
}

G2DStatus VegaBackend::query(void *context, const G2DCommand *command)
{
    const auto &self = from(context);
    if (!self.ready_) return G2D_DEVICE_LOST;
    if (!command || command->struct_size < sizeof(*command)) return G2D_INVALID;
    const bool fill = command->type == G2D_OP_FILL;
    if (!supports_op(command->type, command->mode, command->alpha_threshold))
        return G2D_UNSUPPORTED;
    G2DSurfaceDesc target{}, source{};
    if (g2d_surface_describe(command->dst, &target) != G2D_OK ||
        (!fill && g2d_surface_describe(command->src, &source) != G2D_OK))
        return G2D_INVALID;
    if (!supported(target) || (!fill && !supported(source)) ||
        (command->type == G2D_OP_COMPOSITE &&
         (target.alpha_mode != G2D_ALPHA_STRAIGHT || source.alpha_mode != G2D_ALPHA_STRAIGHT)))
        return G2D_UNSUPPORTED;
    // The core retries fragmented allocations by evicting cached surfaces.
    // Reject a surface that cannot fit even in an empty arena before that retry.
    if (resident_size(target) > self.pixels_.bytes || (!fill && resident_size(source) > self.pixels_.bytes))
        return G2D_NO_MEMORY;
    return G2D_OK;
}

VegaBackend::Surface *VegaBackend::find(void *object) const
{
    for (auto *slot = live_; slot; slot = slot->next)
        if (slot == object) return slot;
    return nullptr;
}

G2DStatus VegaBackend::create(void *context, const G2DSurfaceDesc *desc, void **object)
{
    if (!object) return G2D_INVALID;
    *object    = nullptr;
    auto &self = from(context);
    if (!self.ready_) return G2D_DEVICE_LOST;
    if (!desc || !supported(*desc)) return G2D_UNSUPPORTED;
    Surface *slot = nullptr;
    for (auto &entry : self.surfaces_)
        if (!entry.bytes)
        {
            slot = &entry;
            break;
        }
    if (!slot) return G2D_NO_MEMORY;

    // A stable device object has its own packed VRAM allocation even when
    // the managed surface has a different host pitch or no CPU pixels.
    const uint64_t bytes  = resident_size(*desc);
    uint64_t       offset = 0;
    Surface      **link   = &self.live_;
    while (*link && bytes > (*link)->offset - offset)
    {
        offset = (*link)->offset + (*link)->bytes;
        link   = &(*link)->next;
    }
    if (bytes > self.pixels_.bytes - offset) return G2D_NO_MEMORY;
    *slot   = {*desc, offset, bytes, *link};
    *link   = slot;
    *object = slot;
    return G2D_OK;
}

void VegaBackend::release(void *context, void *object)
{
    auto &self = from(context);
    for (Surface **link = &self.live_; *link; link = &(*link)->next)
        if (*link == object)
        {
            Surface *surface = *link;
            *link            = surface->next;
            *surface         = {};
            return;
        }
}

G2DStatus VegaBackend::upload(void *context, void *object, const G2DSurfaceView *host)
{
    if (!host) return G2D_INVALID;
    const G2DRect full{0, 0, host->desc.width, host->desc.height};
    return upload_regions(context, object, host, &full, 1);
}

G2DStatus VegaBackend::upload_region(void *context, void *object, const G2DSurfaceView *host, const G2DRect *rect)
{
    return upload_regions(context, object, host, rect, 1);
}

G2DStatus VegaBackend::upload_regions(void *context, void *object, const G2DSurfaceView *host, const G2DRect *rects,
                                      uint32_t count)
{
    auto       &self    = from(context);
    const auto *surface = self.find(object);
    if (!self.ready_) return G2D_DEVICE_LOST;
    if (self.ticket_.sequence) return G2D_BUSY;
    if (!surface || !rects || !count || count > G2D_UPLOAD_MAX_REGIONS ||
        !view_matches(host, surface->desc.width, surface->desc.height, surface->desc, G2D_ACCESS_READ))
        return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!region_in(surface->desc, rects[i])) return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = rects[i];
        for (uint32_t y = uint32_t(rect.y); y < uint32_t(rect.y) + rect.height; ++y)
        {
            const auto *row = static_cast<const uint8_t *>(host->pixels) + y * host->desc.stride_bytes + 4 * rect.x;
            self.pixels_.slice(surface->at(rect.x, y), rect.width * 4).copy_from(row, rect.width * 4);
        }
    }
    self.io_.flush_writes();
    return G2D_OK;
}

void VegaBackend::read_pixels(const Surface &surface, const G2DRect &rect, const G2DSurfaceView &view, uint32_t x,
                              uint32_t y) const
{
    auto *destination = static_cast<uint8_t *>(view.pixels) + uint64_t(y) * view.desc.stride_bytes + 4 * x;
    for (uint32_t row = 0; row < rect.height; ++row)
    {
        const auto *from = pixels_.words + surface.at(rect.x, uint32_t(rect.y) + row) / 4;
        auto       *to   = destination + row * view.desc.stride_bytes;
        for (uint32_t column = 0; column < rect.width; ++column)
        {
            const uint32_t pixel = from[column];
            memcpy(to + column * 4, &pixel, 4);
        }
    }
}

G2DStatus VegaBackend::download(void *context, void *object, const G2DRect *rect, G2DSurfaceView *host)
{
    auto       &self    = from(context);
    const auto *surface = self.find(object);
    if (!self.ready_) return G2D_DEVICE_LOST;
    if (self.ticket_.sequence) return G2D_BUSY;
    if (!surface || !rect || !region_in(surface->desc, *rect) ||
        !view_matches(host, rect->width, rect->height, surface->desc, G2D_ACCESS_WRITE))
        return G2D_INVALID;
    self.io_.invalidate_reads();
    self.read_pixels(*surface, *rect, *host, 0, 0);
    return G2D_OK;
}

G2DStatus VegaBackend::encode(const G2DDriverOperation &op, VegaPixels &job) const
{
    job                = {};
    const auto *target = find(op.dst);
    if (!target || op.struct_size < sizeof(op)) return G2D_INVALID;
    if (!supports_op(op.type, op.mode, op.alpha_threshold)) return G2D_UNSUPPORTED;
    if (op.type == G2D_OP_FILL)
    {
        const auto x = clip_axis(0, op.rect.x, op.rect.width, op.rect.width, target->desc.width);
        const auto y = clip_axis(0, op.rect.y, op.rect.height, op.rect.height, target->desc.height);
        if (x.count && y.count)
            job = {0,
                   pixels_.address + target->at(x.target, y.target),
                   0,
                   target->pitch(),
                   x.count,
                   y.count,
                   G2D_OP_FILL,
                   0,
                   0,
                   0,
                   color_word(target->desc.format, op.color),
                   0};
        return G2D_OK;
    }

    const auto *source = find(op.src);
    if (!source) return G2D_INVALID;
    const bool blend = op.type == G2D_OP_COMPOSITE;
    if (blend && (source->desc.alpha_mode != G2D_ALPHA_STRAIGHT || target->desc.alpha_mode != G2D_ALPHA_STRAIGHT))
        return G2D_UNSUPPORTED;
    const auto x = clip_axis(op.rect.x, op.dst_x, op.rect.width, source->desc.width, target->desc.width);
    const auto y = clip_axis(op.rect.y, op.dst_y, op.rect.height, source->desc.height, target->desc.height);
    if (!x.count || !y.count) return G2D_OK;
    const uint64_t from = source->at(x.source, y.source);
    const uint64_t to = target->at(x.target, y.target);
    const bool same_surface = source == target;
    if (blend && same_surface)
    {
        // Test the clipped byte spans in the packed device layout.
        const uint64_t distance = from < to ? to - from : from - to;
        const uint64_t span = uint64_t(y.count - 1) * source->pitch() + uint64_t(x.count) * 4;
        if (distance < span) return G2D_UNSUPPORTED;
    }
    const uint32_t copy_shift = op.type == G2D_OP_BLIT && same_surface
        ? gpu::nvidia::pack_copy_shift(int32_t(x.target) - int32_t(x.source), int32_t(y.target) - int32_t(y.source))
        : 0;
    job = {pixels_.address + from,
           pixels_.address + to,
           source->pitch(),
           target->pitch(),
           x.count,
           y.count,
           op.type,
           op.mode,
           op.alpha_threshold,
           source->desc.format != target->desc.format,
           0,
           copy_shift};
    return G2D_OK;
}

G2DStatus VegaBackend::submit(void *context, const G2DDriverOperation *op, G2DDriverFence ticket)
{
    return batch(context, op, 1, ticket);
}

G2DStatus VegaBackend::batch(void *context, const G2DDriverOperation *ops, uint32_t count, G2DDriverFence ticket)
{
    auto &self = from(context);
    if (!self.ready_) return G2D_DEVICE_LOST;
    if (self.ticket_.sequence) return G2D_BUSY;
    if (!ops || !count || count > G2D_MAX_COMMANDS || !ticket.sequence || !ticket.device_generation) return G2D_INVALID;
    uint32_t jobs = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto status = self.encode(ops[i], self.jobs_[jobs]);
        if (status != G2D_OK) return status;
        jobs += self.jobs_[jobs].width != 0;
    }
    const G2DStatus status = jobs ? self.queue_.submit(self.jobs_, jobs) : G2D_OK;
    if (status == G2D_OK || status == G2D_PENDING)
    {
        self.ticket_    = ticket;
        self.submitted_ = status == G2D_PENDING;
    }
    return status;
}

G2DStatus VegaBackend::poll(void *context, G2DDriverFence ticket)
{
    auto &self = from(context);
    if (!ticket.sequence || ticket.sequence != self.ticket_.sequence ||
        ticket.device_generation != self.ticket_.device_generation)
        return G2D_INVALID;
    const auto status = self.submitted_ ? self.queue_.poll() : G2D_OK;
    if (status == G2D_OK) self.ticket_ = {};
    return status;
}

G2DStatus VegaBackend::configure_display(const G2DSurfaceView &framebuffer)
{
    if (output_pending_ || device_display_copy()) return G2D_BUSY;
    if (!view_matches(&framebuffer, framebuffer.desc.width, framebuffer.desc.height, framebuffer.desc,
                      G2D_ACCESS_WRITE))
        return G2D_UNSUPPORTED;
    framebuffer_ = framebuffer;
    return G2D_OK;
}

bool VegaBackend::owns_workspace(const VegaWorkspace &workspace) const
{
    return workspace.gpu_address == pixels_.address - kVegaWorkspaceBytes &&
           workspace.bytes == kVegaWorkspaceBytes + pixels_.bytes;
}

VegaStatus VegaBackend::configure_output(const VegaWorkspace &workspace, VegaVramRange console)
{
    if (!ready_ || !framebuffer_.pixels || device_display_copy() || !owns_workspace(workspace))
        return {"display-configure", G2D_INVALID};
    if (console.bytes > framebuffer_.bytes || (reinterpret_cast<uintptr_t>(framebuffer_.pixels) & 3))
        return {"gop-copy-aperture", G2D_UNSUPPORTED};
    workspace_ = workspace;
    console_   = console;
    auto result = find_vega_scanout(io_, workspace_, console_, framebuffer_.desc, scanout_);
    // A busy display can become eligible for DCE at the next latch. The
    // raw GOP route is reserved for a stable layout with no DCE binding.
    if (result.status == G2D_UNSUPPORTED)
        result = find_vega_firmware_copy(io_, workspace_, console_, framebuffer_.desc, firmware_copy_);
    output_pending_ = result.status == G2D_BUSY;
    return result;
}

G2DStatus VegaBackend::firmware_output_status() const
{
    if (direct_scanout())
    {
        VegaScanout observed{};
        const auto result = find_vega_scanout(io_, workspace_, console_, framebuffer_.desc, observed);
        if (result.status == G2D_BUSY) return G2D_BUSY;
        // The command writes a VRAM range. A different head can scan the
        // same range once its address and layout have been checked again.
        if (result.status != G2D_OK || observed.address != scanout_.address || observed.bytes != scanout_.bytes)
            return G2D_DEVICE_LOST;
    }
    if (firmware_copy_.bytes)
    {
        VegaOutputBuffer observed{};
        const auto result = find_vega_firmware_copy(io_, workspace_, console_, framebuffer_.desc, observed);
        if (result.status == G2D_BUSY) return G2D_BUSY;
        if (result.status != G2D_OK || observed.address != firmware_copy_.address ||
            observed.bytes != firmware_copy_.bytes)
            return G2D_DEVICE_LOST;
    }
    return G2D_OK;
}

G2DDisplayRegionOps2 VegaBackend::display_ops() const
{
    // The output binding check can defer before MEC submits. An accepted
    // write waits for retirement and reports any later binding failure.
    return {
        {{G2D_DISPLAY_ABI_VERSION, sizeof(G2DDisplayRegionOps2), present, present_damage}, present_regions},
        device_display_copy() ? G2D_DISPLAY_BUSY_PRESERVES_SCANOUT : 0U
    };
}

G2DStatus VegaBackend::install_display()
{
    if (!framebuffer_.pixels) return G2D_UNSUPPORTED;
    const auto checked = firmware_output_status();
    if (checked != G2D_OK) return checked;
    const auto ops = display_ops();
    return g2d_register_display(this, &ops.region.display);
}

G2DStatus VegaBackend::present_device_output(const Surface &surface, const G2DRect *regions, uint32_t count)
{
    const auto binding = firmware_output_status();
    if (binding != G2D_OK) return binding;
    const uint64_t address = direct_scanout() ? scanout_.address : firmware_copy_.address;
    const uint32_t pitch   = uint32_t(framebuffer_.desc.stride_bytes);
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        jobs_[i]         = {pixels_.address + surface.at(rect.x, rect.y),
                            address + uint64_t(rect.y) * pitch + uint64_t(rect.x) * 4,
                            surface.pitch(),
                            pitch,
                            rect.width,
                            rect.height,
                            G2D_OP_BLIT,
                            G2D_COPY_RGBA,
                            0,
                            0,
                            0,
                            0};
    }
    auto status = direct_scanout() ? queue_.submit_scanout(jobs_, count, scanout_)
                                  : queue_.submit_display_copy(jobs_, count, firmware_copy_);
    if (status == G2D_PENDING) status = queue_.wait();
    if (status != G2D_OK) return status;
    // After publication, a changed output binding is a lost presentation, even
    // when the command itself has already retired.
    if (firmware_output_status() != G2D_OK) return G2D_DEVICE_LOST;
    if (!output_verified_)
    {
        // The fence proves MEC stopped writing. Compare the resident source
        // with the firmware CPU alias of the output whose binding just passed.
        io_.invalidate_reads();
        const auto *visible = static_cast<const volatile uint32_t *>(framebuffer_.pixels);
        const uint32_t samples = scanout_samples(regions, count, [&](const G2DRect &row) {
            const auto *from = pixels_.words + surface.at(row.x, row.y) / 4;
            const auto *to   = visible + uint64_t(row.y) * (pitch / 4) + row.x;
            return scanout_rgb_matches(from, to, row.width);
        });
        output_verified_ = samples != 0;
        status = output_verified_ ? G2D_OK : G2D_DEVICE_LOST;
        graphics_diagnostics_printf("gpu amd: first-present mode=%s transfer=mec status=%d "
                                    "width=%u height=%u regions=%u samples=%u\n",
                                    direct_scanout() ? "dce" : "gop", int(status), framebuffer_.desc.width,
                                    framebuffer_.desc.height, count, samples);
    }
    return status;
}

G2DStatus VegaBackend::present(void *context, void *object, const G2DSurfaceDesc *desc)
{
    return present_damage(context, object, desc, nullptr);
}

G2DStatus VegaBackend::present_damage(void *context, void *object, const G2DSurfaceDesc *desc, const G2DRect *damage)
{
    if (!desc) return G2D_INVALID;
    const G2DRect full{0, 0, desc->width, desc->height};
    return present_regions(context, object, desc, damage ? damage : &full, 1);
}

G2DStatus VegaBackend::present_regions(void *context, void *object, const G2DSurfaceDesc *desc, const G2DRect *regions,
                                       uint32_t count)
{
    auto       &self    = from(context);
    const auto *surface = self.find(object);
    if (!self.ready_) return G2D_DEVICE_LOST;
    if (self.ticket_.sequence) return G2D_BUSY;
    if (!surface || !desc || !regions || !count || count > G2D_MAX_DAMAGE_REGIONS) return G2D_INVALID;
    const auto &layout = surface->desc;
    const auto &output = self.framebuffer_;
    if (desc->width != layout.width || desc->height != layout.height || desc->format != layout.format ||
        desc->alpha_mode != layout.alpha_mode || desc->stride_bytes != layout.stride_bytes ||
        output.desc.width != layout.width || output.desc.height != layout.height || output.desc.format != layout.format)
        return G2D_UNSUPPORTED;
    for (uint32_t i = 0; i < count; ++i)
        if (!region_in(layout, regions[i])) return G2D_INVALID;
    if (self.device_display_copy()) return self.present_device_output(*surface, regions, count);
    self.io_.invalidate_reads();
    for (uint32_t i = 0; i < count; ++i)
        self.read_pixels(*surface, regions[i], output, regions[i].x, regions[i].y);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    return G2D_OK;
}
} // namespace gpu::amd

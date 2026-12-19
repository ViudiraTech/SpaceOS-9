#include "intel_skylake_backend.h"
#include <graphics/accel2d_damage.h>
#include <graphics/cadence_policy.h>
#include <graphics/diagnostic_log.h>
#include <graphics/perf.h>

extern void      write_serial_fmt(const char *, ...);
extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);
extern "C" int   memcmp(const void *, const void *, __SIZE_TYPE__);

namespace {
struct CallbackObservation
{
    bool submit;
    uint8_t policy;
    uint64_t began;
    CallbackObservation(bool value, uint8_t mode) : submit(value), policy(mode), began(gpu_now_ns()) {}
    ~CallbackObservation() { graphics_cadence_callback_record(began, gpu_now_ns(), submit, policy); }
};
}

namespace gpu {
namespace {
struct Region
{
    uint32_t sx, sy, dx, dy, width, height;
};

Region clip(const G2DDriverOperation &op)
{
    const auto &dst = *static_cast<const IntelSurface *>(op.dst);
    const auto *src = op.type == G2D_OP_FILL ? nullptr : static_cast<const IntelSurface *>(op.src);
    int64_t     sx = src ? op.rect.x : 0, sy = src ? op.rect.y : 0;
    int64_t     dx = src ? op.dst_x : op.rect.x, dy = src ? op.dst_y : op.rect.y;
    int64_t     width = op.rect.width, height = op.rect.height;
    if (src)
    {
        if (sx < 0)
        {
            width += sx;
            dx    -= sx;
            sx     = 0;
        }
        if (sy < 0)
        {
            height += sy;
            dy     -= sy;
            sy      = 0;
        }
    }
    if (dx < 0)
    {
        width += dx;
        sx    -= dx;
        dx     = 0;
    }
    if (dy < 0)
    {
        height += dy;
        sy     -= dy;
        dy      = 0;
    }
    if (width > int64_t(dst.desc.width) - dx) width = int64_t(dst.desc.width) - dx;
    if (height > int64_t(dst.desc.height) - dy) height = int64_t(dst.desc.height) - dy;
    if (src)
    {
        if (width > int64_t(src->desc.width) - sx) width = int64_t(src->desc.width) - sx;
        if (height > int64_t(src->desc.height) - sy) height = int64_t(src->desc.height) - sy;
    }
    if (width <= 0 || height <= 0) return {};
    return {uint32_t(sx), uint32_t(sy), uint32_t(dx), uint32_t(dy), uint32_t(width), uint32_t(height)};
}

} // namespace

G2DStatus SkylakeBackend::initialize(const GpuPciDevice &pci, const IntelRegisterIo *transport, bool gen95,
                                     SkylakeFirmwareRange firmware)
{
    if (checked_ || device_.healthy() || pending_.sequence) return G2D_BUSY;
    G2DStatus result = device_.start(pci, transport, gen95, firmware);
    write_serial_fmt("gpu skylake: device start status=%d\n", int(result));
    if (result != G2D_OK)
    {
        write_serial_fmt("gpu skylake: BCS self-test skipped reason=device-start status=%d\n", int(result));
        stop();
        return result;
    }
    result = self_test();
    write_serial_fmt("gpu skylake: Gen9 BCS self-test status=%d\n", int(result));
    render_checked_ = peek_mask_checked_ = false;
    if (result == G2D_OK)
    {
        const G2DStatus admission = device_.enable_render();
        if (admission == G2D_OK)
        {
            bool pixel_mismatch = false;
            result              = render_self_test(pixel_mismatch);
            if (result == G2D_OK) write_serial_fmt("gpu skylake: data-cache profile=UC (v7 policy) self-test=0\n");
            render_checked_ = result == G2D_OK;
            write_serial_fmt("gpu skylake: Gen9 Execlists exact-pixel self-test status=%d\n", int(result));
            if (render_checked_)
            {
                bool       mixed_mismatch = false;
                const auto mixed_status   = mixed_self_test(mixed_mismatch);
                mixed_checked_            = mixed_status == G2D_OK;
                write_serial_fmt("gpu skylake: ordered BCS/RCS self-test status=%d enabled=%u\n", int(mixed_status),
                                 unsigned(mixed_checked_));
                // Resource rejection before publication or a completed pixel
                // rejection disables only this optimization. Retain the tested
                // RCS path. Faulted/unacknowledged DMA still needs full stop.
                if (mixed_status != G2D_OK)
                {
                    if (!device_.healthy() || pending_.sequence)
                        result = mixed_status;
                    else
                        for (auto *&surface : render_test_)
                        {
                            result = device_.release(surface);
                            if (result != G2D_OK) break;
                            surface = nullptr;
                        }
                }
            }
            if (pixel_mismatch)
            {
                // A completed pixel rejection concerns RCS correctness. Keep
                // the already tested BCS owner instead of tearing it down and
                // making recovery depend on a second full-device startup.
                result = disable_render();
                write_serial_fmt("gpu skylake: RCS pixel rejection disable status=%d\n", int(result));
                if (result == G2D_OK)
                {
                    // BCS keeps its ring/fence sequence. Use a separate private
                    // test generation, never replay its earlier accepted ticket.
                    result = self_test(~uint64_t(76));
                    write_serial_fmt("gpu skylake: retained BCS self-test status=%d\n", int(result));
                }
            }
        }
        else if (admission != G2D_UNSUPPORTED)
            result = admission;
        else
            write_serial_fmt("gpu skylake: RCS firmware/context admission unavailable; BCS active\n");
    }
    checked_ = result == G2D_OK;
    if (result != G2D_OK) stop();
    return result;
}

G2DStatus SkylakeBackend::install(bool include_display)
{
    if (!checked_ || !device_.healthy()) return G2D_DEVICE_LOST;
    const char *const name = device_.gen95() ? (render_checked_ ? "Intel Gen9.5 RCS/BLT" : "Intel Gen9.5 BLT") :
                            render_checked_ ? "Intel Skylake RCS/BLT" : "Intel Skylake BLT";
    const G2DDriverDesc desc{G2D_DRIVER_ABI_VERSION_3, sizeof(G2DDriverDesc),
                             name,
                             G2D_CAP_FILL | G2D_CAP_BLIT | (render_checked_ ? G2D_CAP_COMPOSITE : 0) |
                                 (render_checked_ && peek_mask_checked_ ? G2D_CAP_PEEK_MASK : 0)};
    const bool combined = include_display && device_.gen95() &&
                          (device_.display_configured() || firmware_output_.pixels);
    const auto display = display_ops();
    const G2DDriverDisplayOps3 ops{
        {G2D_DRIVER_ABI_VERSION_3, uint32_t(combined ? sizeof(G2DDriverDisplayOps3) : sizeof(G2DDriverOps3)),
         {G2D_DRIVER_ABI_VERSION, sizeof(G2DDriverOps), query, create, release, upload, download, submit, poll, quiesce},
         batch, upload_region, upload_regions},
        combined ? &display.display : nullptr
    };
    const auto status = g2d_register_driver3(&desc, &ops.driver, this);
    if (status == G2D_OK && device_.gen95())
        write_serial_fmt("gpu intel gen9.5: renderer draw=%s ordered=%u\n",
                         render_checked_ ? "rcs-blend" : "bcs-only", unsigned(render_checked_ && mixed_checked_));
    return status;
}

G2DStatus SkylakeBackend::query(void *context, const G2DCommand *command)
{
    auto &self = *static_cast<SkylakeBackend *>(context);
    if (!self.checked_ || !self.device_.healthy()) return G2D_DEVICE_LOST;
    if (!command || command->struct_size < sizeof(*command)) return G2D_INVALID;
    const auto copy_limit = self.peek_mask_checked_ ? G2D_COPY_RGB_OPAQUE : G2D_COPY_RGB_ZERO_ALPHA;
    const auto blend_limit = self.peek_mask_checked_ ? G2D_BLEND_LEGACY_PEEK_RESOLVE : G2D_BLEND_LEGACY_PEEK;
    if (command->alpha_threshold > 255 ||
        (command->type == G2D_OP_FILL ? command->mode != 0
         : command->type == G2D_OP_BLIT
             ? command->mode > (self.render_checked_ ? uint32_t(copy_limit) : 0U)
         : command->type == G2D_OP_COMPOSITE ? !self.render_checked_ || command->mode > blend_limit
                                             : true))
        return G2D_UNSUPPORTED;
    G2DSurfaceDesc dst{}, src{};
    if (g2d_surface_describe(command->dst, &dst) != G2D_OK) return G2D_INVALID;
    if (!SkylakeGpu::supports_surface(dst)) return G2D_UNSUPPORTED;
    if (command->type != G2D_OP_FILL)
    {
        if (g2d_surface_describe(command->src, &src) != G2D_OK) return G2D_INVALID;
        if (!SkylakeGpu::supports_surface(src) || (!self.render_checked_ && src.format != dst.format))
            return G2D_UNSUPPORTED;
    }
    return G2D_OK;
}

G2DStatus SkylakeBackend::configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical)
{
    if (!checked_ || !device_.healthy()) return G2D_DEVICE_LOST;
    if (firmware_output_.pixels) return G2D_BUSY;
    return device_.configure_display(desc, aperture_physical);
}

G2DDisplayRegionOps SkylakeBackend::display_ops()
{
    return {{G2D_DISPLAY_ABI_VERSION, sizeof(G2DDisplayRegionOps), present, present_damage}, present_regions};
}

G2DStatus SkylakeBackend::install_display()
{
    if (!checked_ || !device_.healthy()) return G2D_DEVICE_LOST;
    if (!device_.display_configured() && !firmware_output_.pixels) return G2D_UNSUPPORTED;
    const auto ops = display_ops();
    return g2d_register_display(this, &ops.display);
}

G2DStatus SkylakeBackend::configure_firmware_display(const G2DSurfaceView &framebuffer, uint64_t aperture_physical)
{
    if (!checked_ || !device_.healthy()) return G2D_DEVICE_LOST;
    if (!device_.gen95() || !render_checked_ || device_.display_configured()) return G2D_UNSUPPORTED;
    if (firmware_output_.pixels) return G2D_BUSY;
    if (!(framebuffer.access & G2D_ACCESS_WRITE)) return G2D_INVALID;
    auto result = g2d_surface_wrap(&firmware_output_, &framebuffer.desc, framebuffer.pixels, framebuffer.bytes,
                                   G2D_ACCESS_WRITE);
    if (result != G2D_OK) return result;
    if (!(reinterpret_cast<uintptr_t>(firmware_output_.pixels) & 3) &&
        firmware_output_.desc.stride_bytes <= firmware_output_.bytes / firmware_output_.desc.height)
    {
        const auto copy = device_.configure_firmware_copy(firmware_output_.desc, aperture_physical);
        if (copy == G2D_DEVICE_LOST || copy == G2D_TIMED_OUT)
        {
            firmware_output_ = {};
            return copy;
        }
    }
    return G2D_OK;
}

G2DStatus SkylakeBackend::install_firmware_display(const G2DSurfaceView &framebuffer, uint64_t aperture_physical)
{
    const auto configured = configure_firmware_display(framebuffer, aperture_physical);
    if (configured != G2D_OK) return configured;
    const auto result = install_display();
    if (result != G2D_OK)
    {
        device_.clear_firmware_copy();
        firmware_output_ = {};
    }
    return result;
}

G2DStatus SkylakeBackend::present_firmware(IntelSurface *surface, const G2DRect *regions, uint32_t count)
{
    const auto &output = firmware_output_.desc;
    if (surface->desc.width != output.width || surface->desc.height != output.height ||
        surface->desc.format != output.format || surface->desc.alpha_mode != output.alpha_mode)
        return G2D_UNSUPPORTED;

    const G2DRect full{0, 0, output.width, output.height};
    if (!regions && count == 1) regions = &full; // The legacy full-present callback passes no rectangle.
    if (!regions || !count || count > G2D_DISPLAY_MAX_REGIONS) return G2D_INVALID;
    if (firmware_device_copy())
    {
        GraphicsPerfScope performance(GFXPERF_INTEL_PRESENT);
        const auto result = device_.present_firmware_copy(surface, firmware_output_.pixels, regions, count);
        performance.finish(result == G2D_OK);
        return result;
    }
    G2DSurfaceView patches[G2D_DISPLAY_MAX_REGIONS]{};
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        if (!g2d_damage_valid(rect, output)) return G2D_INVALID;
        const uint64_t offset = uint64_t(rect.y) * output.stride_bytes + uint64_t(rect.x) * 4;
        const G2DSurfaceDesc desc{rect.width, rect.height, output.stride_bytes, output.format, output.alpha_mode};
        const auto result = g2d_surface_wrap(&patches[i], &desc,
                                             static_cast<uint8_t *>(firmware_output_.pixels) + offset,
                                             firmware_output_.bytes - offset, G2D_ACCESS_WRITE);
        if (result != G2D_OK) return result;
    }
    GraphicsPerfScope performance(GFXPERF_INTEL_PRESENT);
    G2DStatus result = G2D_OK;
    uint64_t bytes = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        result = device_.download(surface, regions[i], patches[i]);
        if (result != G2D_OK) break;
        bytes += g2d_damage_pixels(regions[i]) * 4;
    }
    __asm__ volatile("sfence" ::: "memory"); // Complete writes to the firmware aperture before acknowledgement.
    performance.finish(result == G2D_OK, bytes);
    return result;
}

G2DStatus SkylakeBackend::present(void *context, void *object, const G2DSurfaceDesc *desc)
{
    return present_damage(context, object, desc, nullptr);
}

G2DStatus SkylakeBackend::present_damage(void *context, void *object, const G2DSurfaceDesc *desc, const G2DRect *damage)
{
    return present_regions(context, object, desc, damage, 1);
}

G2DStatus SkylakeBackend::present_regions(void *context, void *object, const G2DSurfaceDesc *desc,
                                          const G2DRect *regions, uint32_t count)
{
    auto &self    = *static_cast<SkylakeBackend *>(context);
    auto *surface = static_cast<IntelSurface *>(object);
    if (!desc || !self.device_.owns(surface)) return G2D_INVALID;
    if (desc->width != surface->desc.width || desc->height != surface->desc.height ||
        desc->format != surface->desc.format || desc->alpha_mode != surface->desc.alpha_mode ||
        desc->stride_bytes != surface->desc.stride_bytes)
        return G2D_INVALID;
    if (self.pending_.sequence) return G2D_BUSY;
    if (self.firmware_output_.pixels) return self.present_firmware(surface, regions, count);
    return self.device_.present(surface, regions, count);
}

G2DStatus SkylakeBackend::create(void *context, const G2DSurfaceDesc *desc, void **object)
{
    if (!object) return G2D_INVALID;
    *object = nullptr;
    if (!desc) return G2D_INVALID;
    IntelSurface   *surface{};
    const G2DStatus result = static_cast<SkylakeBackend *>(context)->device_.create(*desc, &surface);
    if (result == G2D_OK) *object = surface;
    return result;
}

void SkylakeBackend::release(void *context, void *object)
{
    auto &self = *static_cast<SkylakeBackend *>(context);
    // stop() may already have retired all native objects after proving DMA idle.
    // Pointer membership is checked without dereferencing a retired ABI handle.
    if (self.device_.owns(static_cast<IntelSurface *>(object)))
        self.device_.release(static_cast<IntelSurface *>(object));
}

G2DStatus SkylakeBackend::upload(void *context, void *object, const G2DSurfaceView *view)
{
    return view ? static_cast<SkylakeBackend *>(context)->device_.upload(static_cast<IntelSurface *>(object), *view)
                : G2D_INVALID;
}

G2DStatus SkylakeBackend::upload_region(void *context, void *object, const G2DSurfaceView *view, const G2DRect *rect)
{
    return view && rect ? static_cast<SkylakeBackend *>(context)->device_.upload_region(
                              static_cast<IntelSurface *>(object), *view, *rect)
                        : G2D_INVALID;
}

G2DStatus SkylakeBackend::upload_regions(void *context, void *object, const G2DSurfaceView *view,
                                        const G2DRect *regions, uint32_t count)
{
    return view ? static_cast<SkylakeBackend *>(context)->device_.upload_regions(
                      static_cast<IntelSurface *>(object), *view, regions, count)
                : G2D_INVALID;
}

G2DStatus SkylakeBackend::download(void *context, void *object, const G2DRect *rect, G2DSurfaceView *view)
{
    return rect && view ? static_cast<SkylakeBackend *>(context)->device_.download(static_cast<IntelSurface *>(object),
                                                                                   *rect, *view)
                        : G2D_INVALID;
}

G2DStatus SkylakeBackend::scratch(uint32_t format, uint32_t width, uint32_t height)
{
    auto *&previous = scratch_[format == G2D_BGRA8888 ? 1 : 0];
    if (previous && previous->desc.width >= width && previous->desc.height >= height) return G2D_OK;
    IntelSurface        *replacement{};
    const G2DSurfaceDesc desc{width, height, uint64_t(width) * 4, format, G2D_ALPHA_STRAIGHT};
    G2DStatus            result = device_.create(desc, &replacement);
    if (result != G2D_OK) return result;
    result = device_.release(previous);
    if (result != G2D_OK) return result;
    previous = replacement;
    return G2D_OK;
}

void SkylakeBackend::clear_groups()
{
    for (auto &group : groups_)
    {
        free(group.words);
        group = {};
    }
    group_count_ = group_next_ = 0;
    group_ticket_              = {};
    group_error_               = G2D_OK;
    group_fast_poll_           = false;
}

G2DStatus SkylakeBackend::submit_group()
{
    if (group_next_ >= group_count_ || group_sequence_ == ~uint64_t(0)) return G2D_DEVICE_LOST;
    const auto &group = groups_[group_next_];
    // Core tickets name the entire frame. Private monotonically increasing
    // tickets distinguish each physical submission, including a repeated engine
    // after a BCS/RCS transition. Never report an intermediate fence to the core.
    group_ticket_     = {~uint64_t(85), ++group_sequence_};
    const bool trace  = group.render && sample_render_batch();
    const auto began  = trace ? gpu_now_ns() : 0;
    const auto result = group.render ? device_.submit_render(group.words, group.count, group_ticket_,
                                                              group.compute_address, group.compute_pages)
                                     : device_.submit(group.words, group.count, group_ticket_);
    group_fast_poll_  = result == G2D_OK || result == G2D_PENDING;
    trace_pending_    = trace && group_fast_poll_;
    if (trace_pending_)
    {
        trace_began_      = began;
        trace_accepted_   = gpu_now_ns();
        trace_first_poll_ = trace_polls_ = 0;
        trace_operations_                = group.operations;
        trace_words_                     = group.count;
        trace_core_sequence_             = pending_.sequence;
        trace_pixels_                    = group.pixels;
        trace_group_                     = group_next_;
        trace_groups_                    = group_count_;
    }
    return result;
}

G2DStatus SkylakeBackend::encode_mixed(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket)
{
    if (pending_.sequence || group_count_) return G2D_BUSY;
    // encode() checked no pending batch before reaching this private path.
    legacy_observation_ = graphics_cadence_policy_requested() == 1;
    graphics_cadence_policy_latched(legacy_observation_ ? 1 : 0, ticket.sequence);
    CallbackObservation observation(true, legacy_observation_ ? 1 : 0);
    const auto render = [](const G2DDriverOperation &op) {
        return op.type == G2D_OP_COMPOSITE || op.mode ||
               (op.type != G2D_OP_FILL &&
                static_cast<IntelSurface *>(op.src)->desc.format != static_cast<IntelSurface *>(op.dst)->desc.format);
    };
    uint32_t first[G2D_MAX_COMMANDS]{}, length[G2D_MAX_COMMANDS]{}, pages[G2D_MAX_COMMANDS]{};
    uint64_t pixels[G2D_MAX_COMMANDS]{};
    uint32_t width[2]{}, height[2]{}, total_pages = 0;
    for (uint32_t begin = 0; begin < count;)
    {
        const bool is_render = render(operations[begin]);
        uint32_t   end       = begin + 1;
        while (end < count && render(operations[end]) == is_render)
            ++end;
        const auto group      = group_count_++;
        first[group]          = begin;
        length[group]         = end - begin;
        groups_[group].render = is_render;
        for (uint32_t i = begin; i < end; ++i)
        {
            const auto &op   = operations[i];
            const auto  area = clip(op);
            if (!area.width || !area.height) continue;
            const auto area_pixels  = uint64_t(area.width) * area.height;
            pixels[group]          += area_pixels;
            if (is_render) ++pages[group];
            if (op.type != G2D_OP_FILL && op.src == op.dst)
            {
                pixels[group] += area_pixels;
                if (is_render) ++pages[group];
                const auto format = static_cast<IntelSurface *>(op.dst)->desc.format == G2D_BGRA8888 ? 1U : 0U;
                if (width[format] < area.width) width[format] = area.width;
                if (height[format] < area.height) height[format] = area.height;
            }
        }
        total_pages += pages[group];
        begin        = end;
    }
    // Preflight all scratch and immutable state before either engine can see
    // this frame. Later groups must not move addresses baked into earlier ones.
    G2DStatus result = G2D_OK;
    for (uint32_t format = 0; format < 2 && result == G2D_OK; ++format)
        if (width[format]) result = scratch(format ? G2D_BGRA8888 : G2D_RGBA8888, width[format], height[format]);
    IntelComputeStorage storage{};
    if (result == G2D_OK && total_pages) result = device_.prepare_compute(total_pages, &storage);
    uint64_t offset = 0;
    for (uint32_t i = 0; i < group_count_ && result == G2D_OK; ++i)
    {
        if (groups_[i].render)
        {
            IntelComputeStorage part{};
            if (pages[i])
                part = {storage.address + offset, uint64_t(pages[i]) * 4096,
                        static_cast<uint8_t *>(storage.data) + offset};
            result = encode_compute(operations + first[i], length[i], ticket, &groups_[i], &part);
            offset += part.bytes;
        }
        else
            result = encode_blt(operations + first[i], length[i], ticket, &groups_[i]);
        groups_[i].pixels = pixels[i];
    }
    if (result == G2D_OK) result = submit_group();
    if (result == G2D_OK || result == G2D_PENDING)
    {
        pending_ = ticket;
        if (trace_pending_) trace_core_sequence_ = ticket.sequence;
        if (legacy_observation_) return result;
        const auto progress = poll(this, ticket);
        // Publication already accepted the array. A later failure belongs to
        // its fence, never to a write-free rejection of submit_batch.
        if (progress != G2D_OK && progress != G2D_PENDING)
        {
            group_error_ = progress;
            return G2D_PENDING;
        }
        return progress;
    }
    clear_groups();
    return result;
}

G2DStatus SkylakeBackend::encode(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket)
{
    if (!device_.healthy()) return G2D_DEVICE_LOST;
    if (pending_.sequence) return G2D_BUSY;
    if (!operations || !count || count > G2D_MAX_COMMANDS) return G2D_INVALID;
    bool compute = false, direct = false;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &op = operations[i];
        if (op.struct_size < sizeof(op) || !device_.owns(static_cast<IntelSurface *>(op.dst))) return G2D_INVALID;
        if (op.alpha_threshold > 255 || (op.type == G2D_OP_FILL        ? op.mode != 0
                                         : op.type == G2D_OP_BLIT      ? op.mode > G2D_COPY_RGB_OPAQUE
                                         : op.type == G2D_OP_COMPOSITE ? op.mode > G2D_BLEND_LEGACY_PEEK_RESOLVE
                                                                       : true))
            return G2D_UNSUPPORTED;
        if (op.type != G2D_OP_FILL)
        {
            if (!device_.owns(static_cast<IntelSurface *>(op.src))) return G2D_INVALID;
            compute |=
                op.type == G2D_OP_COMPOSITE || op.mode ||
                static_cast<IntelSurface *>(op.src)->desc.format != static_cast<IntelSurface *>(op.dst)->desc.format;
        }
    }
    if (compute && !device_.render_enabled()) return G2D_UNSUPPORTED;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &op  = operations[i];
        direct         |= op.type == G2D_OP_FILL || (op.type == G2D_OP_BLIT && !op.mode &&
                                             static_cast<IntelSurface *>(op.src)->desc.format ==
                                                 static_cast<IntelSurface *>(op.dst)->desc.format);
    }
    if (compute && direct && mixed_checked_) return encode_mixed(operations, count, ticket);
    return compute ? encode_compute(operations, count, ticket) : encode_blt(operations, count, ticket);
}

G2DStatus SkylakeBackend::encode_compute(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket,
                                         PreparedGroup *prepared, const IntelComputeStorage *storage)
{
    if (!device_.healthy()) return G2D_DEVICE_LOST;
    if (pending_.sequence) return G2D_BUSY;
    if (!operations || !count || count > G2D_MAX_COMMANDS) return G2D_INVALID;
    const bool     trace = !prepared && sample_render_batch();
    const uint64_t began = trace ? gpu_now_ns() : 0;
    uint32_t       width[2]{}, height[2]{}, dispatches = 0;
    uint64_t       pixels = 0;
    // An alias is snapshotted immediately before its operation in GPU order,
    // so preceding writes in the same client frame remain visible. No CPU
    // readback is needed and no source/target race is exposed to SIMD groups.
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &op = operations[i];
        if (op.struct_size < sizeof(op) || !device_.owns(static_cast<IntelSurface *>(op.dst)) ||
            (op.type != G2D_OP_FILL && !device_.owns(static_cast<IntelSurface *>(op.src))))
            return G2D_INVALID;
        const Region area = clip(op);
        if (!area.width || !area.height) continue;
        ++dispatches;
        const auto area_pixels  = uint64_t(area.width) * area.height;
        pixels                 += area_pixels;
        if (op.type != G2D_OP_FILL && op.src == op.dst)
        {
            ++dispatches;
            pixels            += area_pixels;
            const auto format  = static_cast<IntelSurface *>(op.dst)->desc.format == G2D_BGRA8888 ? 1U : 0U;
            if (width[format] < area.width) width[format] = area.width;
            if (height[format] < area.height) height[format] = area.height;
        }
    }
    const uint32_t capacity = dispatches * 128;
    auto          *words    = capacity ? static_cast<uint32_t *>(malloc(uint64_t(capacity) * 4)) : nullptr;
    if (capacity && !words) return G2D_NO_MEMORY;
    G2DStatus result = G2D_OK;
    for (uint32_t format = 0; format < 2 && result == G2D_OK; ++format)
        if (width[format]) result = scratch(format ? G2D_BGRA8888 : G2D_RGBA8888, width[format], height[format]);
    IntelComputeStorage heap{};
    if (dispatches && storage)
        heap = *storage;
    else if (dispatches && result == G2D_OK)
        result = device_.prepare_compute(dispatches, &heap);
    uint32_t   page = 0, used = 0;
    const auto append = [&](const IntelPixelDispatch &dispatch) {
        // Binding table offsets are only sixteen bits. Share pipeline, SBA and
        // VFE state within each bounded 64 KiB group, then establish a fresh
        // group before that offset would overflow. Every dispatch still owns
        // its immutable page through completion, including alias snapshots.
        const uint64_t            group_offset = uint64_t(page & ~15U) * 4096;
        const uint64_t            remaining    = heap.bytes - group_offset;
        const IntelComputeStorage state{heap.address + group_offset, remaining < 65536 ? remaining : 65536,
                                        static_cast<uint8_t *>(heap.data) + group_offset};
        uint32_t                  count_words{};
        const auto                status =
            intel_skylake_compute(state, dispatch, words + used, capacity - used, &count_words, page & 15U,
                                   device_.render_threads());
        if (status == G2D_OK)
        {
            used += count_words;
            ++page;
        }
        return status;
    };
    for (uint32_t i = 0; i < count && result == G2D_OK; ++i)
    {
        const auto  &op   = operations[i];
        const Region area = clip(op);
        if (!area.width || !area.height) continue;
        auto   *dst = static_cast<IntelSurface *>(op.dst);
        auto   *src = op.type == G2D_OP_FILL ? nullptr : static_cast<IntelSurface *>(op.src);
        G2DRect rect{src ? int32_t(area.sx) : 0, src ? int32_t(area.sy) : 0, area.width, area.height};
        if (src == dst)
        {
            src    = scratch_[dst->desc.format == G2D_BGRA8888 ? 1 : 0];
            result = append({G2D_OP_BLIT, G2D_COPY_RGBA, src->linear, dst->linear, rect, 0, 0, 0});
            rect.x = rect.y = 0;
        }
        if (result == G2D_OK)
            result = append({op.type, op.mode, dst->linear, src ? src->linear : IntelLinearSurface{}, rect, area.dx,
                             area.dy, op.alpha_threshold, op.color});
    }
    // Even a fully clipped group stays on RCS and submits an ordered fence.
    if (prepared)
    {
        if (result == G2D_OK)
            *prepared = {words, used, count, true, pixels, heap.address, page};
        else
            free(words);
        return result;
    }
    if (result == G2D_OK) result = device_.submit_render(words, used, ticket, heap.address, page);
    if (result == G2D_OK || result == G2D_PENDING)
    {
        pending_       = ticket;
        trace_pending_ = trace;
        if (trace)
        {
            trace_began_      = began;
            trace_accepted_   = gpu_now_ns();
            trace_first_poll_ = trace_polls_ = 0;
            trace_operations_                = count;
            trace_words_                     = used;
            trace_core_sequence_             = ticket.sequence;
            trace_pixels_                    = pixels;
            trace_group_                     = 0;
            trace_groups_                    = 1;
        }
    }
    free(words);
    return result;
}

G2DStatus SkylakeBackend::encode_blt(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket,
                                     PreparedGroup *prepared)
{
    if (!device_.healthy()) return G2D_DEVICE_LOST;
    if (pending_.sequence) return G2D_BUSY;
    if (!operations || !count || count > G2D_MAX_COMMANDS) return G2D_INVALID;
    uint32_t width[2]{}, height[2]{};
    // Validate the entire batch and materialize all scratch before publication.
    // No later allocation/rejection may expose a prefix of a client frame.
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &op = operations[i];
        if (op.struct_size < sizeof(op) || !device_.owns(static_cast<IntelSurface *>(op.dst))) return G2D_INVALID;
        if ((op.type != G2D_OP_FILL && op.type != G2D_OP_BLIT) || op.mode || op.alpha_threshold > 255)
            return G2D_UNSUPPORTED;
        auto &dst = *static_cast<IntelSurface *>(op.dst);
        if (op.type == G2D_OP_BLIT)
        {
            if (!device_.owns(static_cast<IntelSurface *>(op.src))) return G2D_INVALID;
            if (static_cast<IntelSurface *>(op.src)->desc.format != dst.desc.format) return G2D_UNSUPPORTED;
        }
        const Region area = clip(op);
        if (op.type == G2D_OP_BLIT && op.dst == op.src && area.width && area.height)
        {
            const uint32_t f = dst.desc.format == G2D_BGRA8888 ? 1 : 0;
            if (width[f] < area.width) width[f] = area.width;
            if (height[f] < area.height) height[f] = area.height;
        }
    }
    // A same-surface Gen9 copy expands to two ten-DWord BLTs plus two
    // five-DWord barriers; reserve the full worst-case before the sole tail write.
    const uint32_t capacity = count * 40 + 2;
    auto          *words    = static_cast<uint32_t *>(malloc(uint64_t(capacity) * 4));
    if (!words) return G2D_NO_MEMORY;
    G2DStatus result = G2D_OK;
    for (uint32_t f = 0; f < 2 && result == G2D_OK; ++f)
        if (width[f]) result = scratch(f ? G2D_BGRA8888 : G2D_RGBA8888, width[f], height[f]);
    IntelBltEncoder encoder(IntelGeneration::Skylake, words, capacity);
    for (uint32_t i = 0; i < count && result == G2D_OK; ++i)
    {
        const auto  &op   = operations[i];
        auto        &dst  = *static_cast<IntelSurface *>(op.dst);
        const Region area = clip(op);
        if (!area.width || !area.height) continue;
        if (op.type == G2D_OP_FILL)
            result = encoder.fill(dst.linear, {int32_t(area.dx), int32_t(area.dy), area.width, area.height}, op.color);
        else
        {
            auto   *src = static_cast<IntelSurface *>(op.src);
            G2DRect source{int32_t(area.sx), int32_t(area.sy), area.width, area.height};
            if (src == &dst)
            {
                src    = scratch_[dst.desc.format == G2D_BGRA8888 ? 1 : 0];
                result = encoder.copy(src->linear, 0, 0, dst.linear, source);
                if (result == G2D_OK) result = encoder.blt_barrier();
                source.x = source.y = 0;
            }
            if (result == G2D_OK) result = encoder.copy(dst.linear, area.dx, area.dy, src->linear, source);
        }
        if (result == G2D_OK) result = encoder.blt_barrier();
    }
    if (result == G2D_OK) result = encoder.finish(false);
    if (prepared)
    {
        if (result == G2D_OK)
            *prepared = {words, encoder.count(), count, false};
        else
            free(words);
        return result;
    }
    if (result == G2D_OK) result = device_.submit(words, encoder.count(), ticket);
    if (result == G2D_OK || result == G2D_PENDING) pending_ = ticket;
    free(words);
    return result;
}

G2DStatus SkylakeBackend::submit(void *context, const G2DDriverOperation *operation, G2DDriverFence ticket)
{
    return static_cast<SkylakeBackend *>(context)->encode(operation, 1, ticket);
}

G2DStatus SkylakeBackend::batch(void *context, const G2DDriverOperation *operations, uint32_t count,
                                G2DDriverFence ticket)
{
    return static_cast<SkylakeBackend *>(context)->encode(operations, count, ticket);
}

G2DStatus SkylakeBackend::poll_device(G2DDriverFence ticket)
{
    const bool traced = trace_pending_;
    if (traced && !trace_polls_++) trace_first_poll_ = gpu_now_ns();
    G2DStatus result = device_.poll(ticket);
    if (traced && result != G2D_PENDING)
    {
        const uint64_t done = gpu_now_ns();
        trace_records_.push({ticket.device_generation, ticket.sequence, trace_began_, trace_accepted_,
                             trace_first_poll_, done, trace_operations_, trace_words_, trace_polls_, int(result),
                             trace_core_sequence_, trace_pixels_, trace_group_, trace_groups_});
        trace_pending_ = false;
    }
    return result;
}

G2DStatus SkylakeBackend::poll(void *context, G2DDriverFence ticket)
{
    auto      &self = *static_cast<SkylakeBackend *>(context);
    CallbackObservation observation(false, self.legacy_observation_ ? 1 : 0);
    const auto same = [](G2DDriverFence a, G2DDriverFence b) {
        return a.sequence && a.sequence == b.sequence && a.device_generation == b.device_generation;
    };
    if (same(ticket, self.completed_)) return G2D_OK;
    if (!same(ticket, self.pending_)) return G2D_INVALID;
    if (self.group_error_ != G2D_OK) return self.group_error_;
    if (self.legacy_observation_)
    {
        // v12 observation semantics only. Command words, preflight, ownership,
        // device deadlines and later compositor optimizations remain shared.
        const G2DStatus result = self.poll_device(self.group_count_ ? self.group_ticket_ : ticket);
        if (result != G2D_OK) return result;
        if (self.group_count_ && ++self.group_next_ < self.group_count_)
        {
            const auto next = self.submit_group();
            if (next == G2D_OK || next == G2D_PENDING) return G2D_PENDING;
            self.group_error_ = next;
            return next;
        }
        self.completed_ = self.pending_;
        self.pending_ = {};
        self.clear_groups();
        return G2D_OK;
    }
    uint64_t began       = gpu_now_ns();
    uint32_t transitions = 0;
    for (uint32_t probes = 0; probes < kFastPollProbes; ++probes)
    {
        if (probes)
        {
            const auto now = gpu_now_ns();
            if (now < began || now - began >= kFastPollNs)
            {
                self.group_fast_poll_ = false;
                return G2D_PENDING;
            }
        }
        const G2DStatus result = self.poll_device(self.group_count_ ? self.group_ticket_ : ticket);
        if (result == G2D_PENDING)
        {
            const uint64_t now = gpu_now_ns();
            if (!self.group_fast_poll_ || now < began || now - began >= kFastPollNs)
            {
                self.group_fast_poll_ = false;
                return G2D_PENDING;
            }
            // Probe a newly published group briefly. Once this window expires,
            // later observations stay nonblocking until that group completes.
            // Never sleep here: old kernels round each engine transition's
            // idle wait to a timer tick, even for an already finished small draw.
            __asm__ volatile("pause" : : : "memory");
            continue;
        }
        if (result != G2D_OK) return result;
        if (self.group_count_ && self.group_next_ + 1 < self.group_count_)
        {
            // Completed groups can be observed again without replaying them.
            // Bound publication work as well as repeated completion probes.
            if (transitions == kFastPollTransitions) return G2D_PENDING;
            ++self.group_next_;
            const auto next = self.submit_group();
            if (next == G2D_OK || next == G2D_PENDING)
            {
                ++transitions;
                // Real engine publication can itself exceed the short probe
                // window. Start the new group's window after acceptance so it
                // receives an immediate observation instead of a timer sleep.
                began = gpu_now_ns();
                continue;
            }
            self.group_error_ = next;
            return next;
        }
        self.completed_ = self.pending_;
        self.pending_   = {};
        self.clear_groups();
        return G2D_OK;
    }
    self.group_fast_poll_ = false; // A stopped/backward clock also has a finite probe count.
    return G2D_PENDING;
}

G2DStatus SkylakeBackend::quiesce(void *context)
{
    return static_cast<SkylakeBackend *>(context)->stop();
}

G2DStatus SkylakeBackend::stop()
{
    checked_ = render_checked_ = mixed_checked_ = peek_mask_checked_ = false;
    G2DStatus result                            = device_.stop();
    if (result == G2D_OK)
    {
        firmware_output_ = {};
        scratch_[0] = scratch_[1] = nullptr;
        render_test_[0] = render_test_[1] = nullptr;
        pending_                          = {};
        completed_                        = {};
        trace_pending_                    = false;
        clear_groups();
    }
    return result;
}

G2DStatus SkylakeBackend::disable_render()
{
    G2DStatus result = device_.disable_render();
    if (result != G2D_OK) return result;
    // These are unpublished self-test objects. Do not reclaim any of them
    // until the RCS stop/reset above has acknowledged their final use.
    IntelSurface **objects[]{render_test_, scratch_};
    for (auto **group : objects)
        for (unsigned i = 0; i < 2; ++i)
        {
            result = device_.release(group[i]);
            if (result != G2D_OK) return result;
            group[i] = nullptr;
        }
    pending_        = {};
    render_checked_ = peek_mask_checked_ = false;
    return G2D_OK;
}

G2DStatus SkylakeBackend::mixed_self_test(bool &pixel_mismatch)
{
    pixel_mismatch           = false;
    constexpr uint32_t width = 16, height = 12, pitch = 80, bytes = pitch * height;
    uint8_t            input[bytes], expected[bytes], observed[bytes], alias[bytes];
    for (uint32_t format = G2D_RGBA8888; format <= G2D_BGRA8888; ++format)
    {
        const G2DSurfaceDesc desc{width, height, pitch, format, G2D_ALPHA_STRAIGHT};
        for (uint32_t i = 0; i < bytes; ++i)
        {
            input[i]    = uint8_t(i * 37 + i / 17);
            expected[i] = observed[i] = uint8_t(i * 19 + i / 23);
        }
        const G2DSurfaceView source{desc, input, bytes, G2D_ACCESS_READ};
        G2DSurfaceView       reference{desc, expected, bytes, G2D_ACCESS_READ_WRITE};
        G2DSurfaceView       output{desc, observed, bytes, G2D_ACCESS_READ_WRITE};
        auto               *&src    = render_test_[0];
        auto               *&dst    = render_test_[1];
        auto                 result = device_.create(desc, &src);
        if (result == G2D_OK) result = device_.create(desc, &dst);
        if (result == G2D_OK) result = device_.upload(src, source);
        if (result == G2D_OK) result = device_.upload(dst, reference);
        const G2DDriverOperation operations[]{
            {sizeof(G2DDriverOperation),
             G2D_OP_FILL,                                  0,
             dst,                                                                       nullptr,
             {0, 0, width, height},
             0,                                                                                                     0,
             {29, 73, 113, 251},
             0                                                                                                                               },
            {sizeof(G2DDriverOperation),
             G2D_OP_COMPOSITE,                             G2D_BLEND_LEGACY_SHEET,
             dst,                                                                       src,
             {-1, 1, 15, 11},
             2,                                                                                                     -2,
             {},
             0                                                                                                                               },
            {sizeof(G2DDriverOperation), G2D_OP_BLIT,      0,                      dst, src,     {0, 0, 11, 9},  3, 2,  {},                 0},
            {sizeof(G2DDriverOperation), G2D_OP_COMPOSITE, G2D_BLEND_SOURCE_OVER,  dst, dst,     {1, 0, 8, 5},   2, 3,  {},                 0},
            {sizeof(G2DDriverOperation), G2D_OP_BLIT,      0,                      dst, dst,     {0, 0, 15, 12}, 1, 0,  {},                 0},
            {sizeof(G2DDriverOperation),
             G2D_OP_COMPOSITE,                             G2D_BLEND_LEGACY_SHEET,
             dst,                                                                       src,
             {0, 0, 16, 12},
             0,                                                                                                     0,
             {},
             0                                                                                                                               },
            {sizeof(G2DDriverOperation), G2D_OP_FILL,      0,                      dst, nullptr, {15, 0, 1, 12}, 0, 0,  {179, 23, 47, 255}, 0}
        };
        for (const auto &op : operations)
        {
            memcpy(alias, expected, bytes);
            const G2DSurfaceView snapshot{desc, alias, bytes, G2D_ACCESS_READ};
            const G2DOperation   cpu{op.type,           op.mode,  &reference, op.src == dst ? &snapshot : &source,
                                   op.rect,           op.dst_x, op.dst_y,   op.color,
                                   op.alpha_threshold};
            if (result == G2D_OK) result = g2d_execute(&cpu);
        }
        const G2DDriverFence ticket{~uint64_t(86), uint64_t(format) + 1};
        if (result == G2D_OK) result = encode_mixed(operations, sizeof(operations) / sizeof(*operations), ticket);
        while (result == G2D_OK || result == G2D_PENDING)
        {
            // Startup is synchronous. Use the device's bounded wait and its
            // selected transport, then advance exactly one acknowledged group.
            if (pending_.sequence) result = device_.wait(group_ticket_);
            if (result != G2D_OK && result != G2D_PENDING) break;
            result = poll(this, ticket);
            if (result != G2D_PENDING) break;
        }
        if (result == G2D_OK) result = device_.download(dst, {0, 0, width, height}, output);
        if (result == G2D_OK && memcmp(expected, observed, bytes)) pixel_mismatch = true;
        if (result == G2D_OK) result = device_.release(src);
        if (result == G2D_OK) src = nullptr;
        if (result == G2D_OK) result = device_.release(dst);
        if (result == G2D_OK) dst = nullptr;
        if (result != G2D_OK) return result;
        if (pixel_mismatch) return G2D_DEVICE_LOST; // All DMA completed; original RCS path remains usable.
    }
    return G2D_OK;
}

G2DStatus SkylakeBackend::self_test(uint64_t generation)
{
    uint64_t sequence = 0;
    for (uint32_t format = G2D_RGBA8888; format <= G2D_BGRA8888; ++format)
    {
        const G2DSurfaceDesc desc{23, 17, 23 * 4 + 12, format, G2D_ALPHA_STRAIGHT};
        uint8_t              input[(23 * 4 + 12) * 17], expected[sizeof(input)], observed[sizeof(input)];
        for (uint32_t i = 0; i < sizeof(input); ++i)
        {
            input[i]    = uint8_t(i * 37 + i / 23);
            expected[i] = observed[i] = uint8_t(i * 13 + i / 17);
        }
        G2DSurfaceView source{desc, input, sizeof(input), G2D_ACCESS_READ_WRITE};
        G2DSurfaceView reference{desc, expected, sizeof(expected), G2D_ACCESS_READ_WRITE};
        G2DSurfaceView output{desc, observed, sizeof(observed), G2D_ACCESS_READ_WRITE};
        IntelSurface  *src{}, *dst{};
        G2DStatus      result = device_.create(desc, &src);
        if (result == G2D_OK) result = device_.create(desc, &dst);
        if (result == G2D_OK) result = device_.upload(src, source);
        if (result == G2D_OK) result = device_.upload(dst, reference);
        G2DDriverOperation operations[3]{
            {sizeof(G2DDriverOperation), G2D_OP_FILL, 0, dst, nullptr, {-3, 2, 16, 12}, 0,  0, {207, 51, 99, 128}, 0},
            {sizeof(G2DDriverOperation), G2D_OP_BLIT, 0, dst, src,     {2, -2, 31, 17}, -5, 6, {},                 0},
            {sizeof(G2DDriverOperation), G2D_OP_BLIT, 0, dst, dst,     {1, 3, 15, 9},   4,  5, {},                 0}
        };
        for (const auto &op : operations)
        {
            G2DOperation cpu{op.type,           op.mode,  &reference, op.src == dst ? &reference : &source,
                             op.rect,           op.dst_x, op.dst_y,   op.color,
                             op.alpha_threshold};
            if (result == G2D_OK) result = g2d_execute(&cpu);
        }
        const G2DDriverFence ticket{generation, ++sequence};
        if (result == G2D_OK) result = encode(operations, 3, ticket);
        if (result == G2D_OK || result == G2D_PENDING) result = device_.wait(ticket);
        if (result == G2D_OK) pending_ = {};
        if (result == G2D_OK) result = device_.download(dst, {0, 0, desc.width, desc.height}, output);
        if (result == G2D_OK && memcmp(expected, observed, sizeof(expected))) result = G2D_DEVICE_LOST;
        if (result == G2D_OK) result = device_.release(src);
        if (result == G2D_OK) result = device_.release(dst);
        if (result != G2D_OK) return result; // stop() owns cleanup, with faulted DMA still pinned.
    }
    return G2D_OK;
}
G2DStatus SkylakeBackend::render_probe(bool &pixel_mismatch, uint64_t generation)
{
    // Small, source-free kernels separate dispatch/write failures from blend
    // arithmetic. Seventeen distinct draws also check state reuse and the
    // next 64 KiB group's prologue before desktop admission. The sentinel cannot
    // pass merely because pixel (0,0) has zero source/destination alpha.
    const G2DSurfaceDesc desc{8, 2, 64, G2D_RGBA8888, G2D_ALPHA_STRAIGHT};
    uint8_t              expected[128], observed[128];
    for (uint32_t i = 0; i < sizeof(expected); ++i)
        expected[i] = observed[i] = 0x5a;
    G2DSurfaceView reference{desc, expected, sizeof(expected), G2D_ACCESS_READ_WRITE};
    G2DSurfaceView output{desc, observed, sizeof(observed), G2D_ACCESS_READ_WRITE};
    IntelSurface *&surface = render_test_[0];
    G2DStatus      result  = device_.create(desc, &surface);
    if (result == G2D_OK) result = device_.upload(surface, reference);
    const G2DColor color{207, 51, 99, 128};
    const G2DRect  area{0, 0, desc.width, desc.height};
    if (result == G2D_OK) result = g2d_fill_rect(&reference, &area, color);
    G2DDriverOperation operations[17]{};
    operations[0] = {sizeof(G2DDriverOperation), G2D_OP_FILL, 0, surface, nullptr, area, 0, 0, color, 0};
    for (uint32_t i = 0; i < 16; ++i)
    {
        const G2DColor value{uint8_t(207 - i), uint8_t(51 + i), uint8_t(99 + 2 * i), uint8_t(128 + i)};
        const G2DRect  pixel{int32_t(i % 8), int32_t(i / 8), 1, 1};
        if (result == G2D_OK) result = g2d_fill_rect(&reference, &pixel, value);
        operations[i + 1] = {sizeof(G2DDriverOperation), G2D_OP_FILL, 0, surface, nullptr, pixel, 0, 0, value, 0};
    }
    const G2DDriverFence ticket{generation, 1};
    if (result == G2D_OK) result = encode_compute(operations, 17, ticket);
    if (result == G2D_OK || result == G2D_PENDING) result = device_.wait(ticket);
    if (result == G2D_OK) pending_ = {};
    if (result == G2D_OK) result = device_.download(surface, area, output);
    if (result == G2D_OK)
    {
        uint32_t changed = 0, first = sizeof(expected);
        for (uint32_t i = 0; i < sizeof(expected); ++i)
        {
            if (observed[i] != 0x5a) ++changed;
            if (first == sizeof(expected) && expected[i] != observed[i]) first = i;
        }
        write_serial_fmt("gpu skylake: RCS fill probe changed=%u expected=64 first-mismatch=%u\n", changed, first);
        if (first != sizeof(expected))
        {
            uint32_t rows[2]{};
            for (uint32_t y = 0; y < 2; ++y)
                for (uint32_t x = 0; x < 8; ++x)
                    if (!memcmp(observed + y * 64 + x * 4, expected + y * 64 + x * 4, 4)) rows[y] |= 1U << x;
            write_serial_fmt("gpu skylake: RCS fill probe byte=%u expected=%u observed=%u\n", first,
                             uint32_t(expected[first]), uint32_t(observed[first]));
            write_serial_fmt("gpu skylake: RCS fill probe row-masks=%02x,%02x expected=ff,ff\n", rows[0], rows[1]);
            pixel_mismatch = true;
            result         = G2D_DEVICE_LOST;
        }
    }
    if (result == G2D_OK)
    {
        result = device_.release(surface);
        if (result == G2D_OK) surface = nullptr;
    }
    return result; // stop owns all failed or unacknowledged native resources.
}

G2DStatus SkylakeBackend::render_self_test(bool &pixel_mismatch, uint64_t generation)
{
    peek_mask_checked_ = true;
    pixel_mismatch  = false;
    G2DStatus probe = render_probe(pixel_mismatch, generation);
    if (probe != G2D_OK) return probe;
    // Device acceptance uses all 65536 source/destination alpha pairs, byte
    // order conversion, every exact mode, row padding and GPU source snapshots.
    // These are private native objects, never a visible desktop or firmware plane.
    constexpr uint32_t width = 256, height = 256, pitch = width * 4 + 16, bytes = pitch * height;
    auto              *memory = static_cast<uint8_t *>(malloc(uint64_t(bytes) * 3));
    if (!memory) return G2D_NO_MEMORY;
    uint8_t  *input = memory, *expected = memory + bytes, *observed = memory + bytes * 2;
    uint64_t  sequence = 1; // The completed fill probe used ticket one in this private generation.
    G2DStatus result   = G2D_OK;
    for (uint32_t format = G2D_RGBA8888; format <= G2D_BGRA8888 && result == G2D_OK; ++format)
        for (uint32_t swap = 0; swap < 2 && result == G2D_OK; ++swap)
        {
            const G2DSurfaceDesc src_desc{
                width, height, pitch, swap ? uint32_t(format == G2D_RGBA8888 ? G2D_BGRA8888 : G2D_RGBA8888) : format,
                G2D_ALPHA_STRAIGHT};
            const G2DSurfaceDesc dst_desc{width, height, pitch, format, G2D_ALPHA_STRAIGHT};
            G2DSurfaceView       source{src_desc, input, bytes, G2D_ACCESS_READ_WRITE};
            G2DSurfaceView       reference{dst_desc, expected, bytes, G2D_ACCESS_READ_WRITE};
            G2DSurfaceView       output{dst_desc, observed, bytes, G2D_ACCESS_READ_WRITE};
            IntelSurface       *&src = render_test_[0], *&dst = render_test_[1];
            result = device_.create(src_desc, &src);
            if (result == G2D_OK) result = device_.create(dst_desc, &dst);
            for (uint32_t y = 0; y < height; ++y)
                for (uint32_t x = 0; x < pitch; ++x)
                    input[y * pitch + x] = uint8_t(x * 37 + y * 29);
            for (uint32_t y = 0; y < height; ++y)
                for (uint32_t x = 0; x < width; ++x)
                    input[y * pitch + x * 4 + 3] = uint8_t(x);
            if (result == G2D_OK) result = device_.upload(src, source);
            for (uint32_t mode = 0; mode < 11 && result == G2D_OK; ++mode)
            {
                const bool peek_mode = mode >= 8;
                if (peek_mode && !peek_mask_checked_) continue;
                const bool fill = mode == 7, copy_opaque = mode == 10;
                const auto verify = [&](bool alias) {
                    if (result != G2D_OK)
                    {
                        write_serial_fmt("gpu skylake: RCS test format=%u swap=%u mode=%u alias=%u status=%d\n", format,
                                         swap, mode, uint32_t(alias), int(result));
                        return;
                    }
                    for (uint32_t byte = 0; byte < bytes; ++byte)
                        if (expected[byte] != observed[byte])
                        {
                            write_serial_fmt("gpu skylake: RCS pixel format=%u swap=%u mode=%u alias=%u "
                                             "byte=%u expected=%u observed=%u\n",
                                             format, swap, mode, uint32_t(alias), byte, uint32_t(expected[byte]),
                                             uint32_t(observed[byte]));
                            if (peek_mode)
                            {
                                // Completion was proven. Reject only the optional mask.
                                peek_mask_checked_ = false;
                                break;
                            }
                            pixel_mismatch = true;
                            result         = G2D_DEVICE_LOST;
                            break;
                        }
                };
                for (uint32_t y = 0; y < height; ++y)
                    for (uint32_t x = 0; x < pitch; ++x)
                        expected[y * pitch + x] = observed[y * pitch + x] = uint8_t(x * 17 + y * 41);
                for (uint32_t y = 0; y < height; ++y)
                    for (uint32_t x = 0; x < width; ++x)
                        expected[y * pitch + x * 4 + 3] = observed[y * pitch + x * 4 + 3] = uint8_t(y);
                result = device_.upload(dst, reference);
                G2DDriverOperation op{
                    sizeof(G2DDriverOperation),
                    fill ? G2D_OP_FILL : mode < 4 || (peek_mode && !copy_opaque) ? G2D_OP_COMPOSITE : G2D_OP_BLIT,
                    copy_opaque ? uint32_t(G2D_COPY_RGB_OPAQUE) : fill ? 0 : mode < 4 ? mode : mode - 4,
                    dst,
                    fill ? nullptr : src,
                    {0,   0,  width, height},
                    0,
                    0,
                    {207, 51, 99,    128   },
                    123
                };
                G2DOperation cpu{op.type,  op.mode,  &reference, &source,           op.rect,
                                 op.dst_x, op.dst_y, op.color,   op.alpha_threshold};
                if (result == G2D_OK) result = g2d_execute(&cpu);
                G2DDriverFence ticket{generation, ++sequence};
                // Explicitly choose RCS even for direct-copy/fill self-tests.
                if (result == G2D_OK) result = encode_compute(&op, 1, ticket);
                if (result == G2D_OK || result == G2D_PENDING) result = device_.wait(ticket);
                if (result == G2D_OK) pending_ = {};
                if (result == G2D_OK) result = device_.download(dst, {0, 0, width, height}, output);
                verify(false);
                if (!fill && result == G2D_OK && (!peek_mode || peek_mask_checked_))
                {
                    op.src   = dst;
                    op.rect  = {1, 3, 241, 249};
                    op.dst_x = 7;
                    op.dst_y = 5;
                    // The synchronous CPU API rejects overlapping composite
                    // views. The prior readback is an independent immutable
                    // snapshot, which defines the native source semantics.
                    const G2DSurfaceView snapshot{dst_desc, observed, bytes, G2D_ACCESS_READ};
                    cpu.src         = &snapshot;
                    cpu.rect        = op.rect;
                    cpu.dst_x       = op.dst_x;
                    cpu.dst_y       = op.dst_y;
                    result          = g2d_execute(&cpu);
                    ticket.sequence = ++sequence;
                    if (result == G2D_OK) result = encode_compute(&op, 1, ticket);
                    if (result == G2D_OK || result == G2D_PENDING) result = device_.wait(ticket);
                    if (result == G2D_OK) pending_ = {};
                    if (result == G2D_OK) result = device_.download(dst, {0, 0, width, height}, output);
                    verify(true);
                }
            }
            if (result == G2D_OK)
            {
                result = device_.release(src);
                if (result == G2D_OK) src = nullptr;
            }
            if (result == G2D_OK)
            {
                result = device_.release(dst);
                if (result == G2D_OK) dst = nullptr;
            }
        }
    if (result == G2D_OK) write_serial_fmt("gpu skylake: Peek mask enabled=%u\n", unsigned(peek_mask_checked_));
    free(memory); // CPU staging was copied by upload and is never a DMA reference.
    return result;
}
} // namespace gpu

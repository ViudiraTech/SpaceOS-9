#include "intel_backend.h"

extern void      write_serial_fmt(const char *, ...);
extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);
extern "C" int   memcmp(const void *, const void *, __SIZE_TYPE__);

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

G2DStatus HaswellBackend::initialize(const GpuPciDevice &pci, const IntelRegisterIo *transport)
{
    if (checked_ || device_.healthy() || pending_.sequence) return G2D_BUSY;
    G2DStatus result = device_.start(pci, transport);
    write_serial_fmt("gpu haswell: device start status=%d\n", int(result));
    if (result == G2D_OK) result = self_test();
    write_serial_fmt("gpu haswell: BLT self-test status=%d\n", int(result));
    render_checked_ = peek_mask_checked_ = false;
    if (result == G2D_OK)
    {
        const G2DStatus admission = device_.enable_render();
        if (admission == G2D_OK)
        {
            write_serial_fmt("gpu haswell: RCS max_root_threads=%u\n", device_.render_threads());
            IntelSurface *rejected[2]{};
            result          = render_self_test(rejected);
            write_serial_fmt("gpu haswell: RCS exact-pixel self-test status=%d\n", int(result));
            if (result == G2D_OK)
            {
                result = handoff_self_test(rejected);
                write_serial_fmt("gpu haswell: BLT/RCS resident handoff self-test status=%d\n", int(result));
            }
            render_checked_ = result == G2D_OK;
            if (rejected[0])
            {
                // Only a mismatch after successful fence and readback reaches
                // here. Retire RCS before releasing its last test targets.
                peek_mask_checked_ = false;
                result = device_.disable_render();
                write_serial_fmt("gpu haswell: RCS pixel rejection disable status=%d\n", int(result));
                for (auto *surface : rejected)
                    if (result == G2D_OK) result = device_.release(surface);
                if (result == G2D_OK)
                {
                    // BCS retains its ring and may not reuse the original tickets.
                    result = self_test(~uint64_t(77));
                    write_serial_fmt("gpu haswell: retained BLT self-test status=%d\n", int(result));
                }
            }
        }
        else if (admission != G2D_UNSUPPORTED)
            result = admission;
        else
            write_serial_fmt("gpu haswell: RCS firmware/context admission unavailable; BLT active\n");
    }
    checked_ = result == G2D_OK;
    if (result != G2D_OK) stop();
    return result;
}

G2DStatus HaswellBackend::install()
{
    if (!checked_ || !device_.healthy()) return G2D_DEVICE_LOST;
    const G2DDriverDesc desc{G2D_DRIVER_ABI_VERSION_3, sizeof(G2DDriverDesc),
                             render_checked_ ? "Intel Haswell RCS/BLT" : "Intel Haswell BLT",
                             G2D_CAP_FILL | G2D_CAP_BLIT | (render_checked_ ? G2D_CAP_COMPOSITE : 0) |
                                 (render_checked_ && peek_mask_checked_ ? G2D_CAP_PEEK_MASK : 0)};
    const G2DDriverOps3 ops{
        G2D_DRIVER_ABI_VERSION_3,
        sizeof(G2DDriverOps3),
        {G2D_DRIVER_ABI_VERSION, sizeof(G2DDriverOps), query, create, release, upload, download, submit, poll, quiesce},
        batch,
        upload_region,
        upload_regions
    };
    return g2d_register_driver3(&desc, &ops, this);
}

G2DStatus HaswellBackend::query(void *context, const G2DCommand *command)
{
    auto &self = *static_cast<HaswellBackend *>(context);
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
    if (!HaswellGpu::supports_surface(dst)) return G2D_UNSUPPORTED;
    if (command->type != G2D_OP_FILL)
    {
        if (g2d_surface_describe(command->src, &src) != G2D_OK) return G2D_INVALID;
        if (!HaswellGpu::supports_surface(src) || (!self.render_checked_ && src.format != dst.format))
            return G2D_UNSUPPORTED;
    }
    return G2D_OK;
}

G2DStatus HaswellBackend::configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical)
{
    if (!checked_) return G2D_DEVICE_LOST;
    return device_.configure_display(desc, aperture_physical);
}

G2DStatus HaswellBackend::install_display()
{
    if (!checked_ || !device_.healthy()) return G2D_DEVICE_LOST;
    if (!device_.display_configured()) return G2D_UNSUPPORTED;
    const G2DDisplayRegionOps ops{{G2D_DISPLAY_ABI_VERSION, sizeof(G2DDisplayRegionOps), present, present_damage},
                                  present_regions};
    return g2d_register_display(this, &ops.display);
}

G2DStatus HaswellBackend::present(void *context, void *object, const G2DSurfaceDesc *desc)
{
    return present_damage(context, object, desc, nullptr);
}

G2DStatus HaswellBackend::present_damage(void *context, void *object, const G2DSurfaceDesc *desc, const G2DRect *damage)
{
    return present_regions(context, object, desc, damage, 1);
}

G2DStatus HaswellBackend::present_regions(void *context, void *object, const G2DSurfaceDesc *desc,
                                          const G2DRect *regions, uint32_t count)
{
    auto &self    = *static_cast<HaswellBackend *>(context);
    auto *surface = static_cast<IntelSurface *>(object);
    if (!desc || !self.device_.owns(surface)) return G2D_INVALID;
    if (desc->width != surface->desc.width || desc->height != surface->desc.height ||
        desc->format != surface->desc.format || desc->alpha_mode != surface->desc.alpha_mode ||
        desc->stride_bytes != surface->desc.stride_bytes)
        return G2D_INVALID;
    if (self.pending_.sequence) return G2D_BUSY;
    return self.device_.present(surface, regions, count);
}

G2DStatus HaswellBackend::create(void *context, const G2DSurfaceDesc *desc, void **object)
{
    if (!object) return G2D_INVALID;
    *object = nullptr;
    if (!desc) return G2D_INVALID;
    IntelSurface   *surface{};
    const G2DStatus result = static_cast<HaswellBackend *>(context)->device_.create(*desc, &surface);
    if (result == G2D_OK) *object = surface;
    return result;
}

void HaswellBackend::release(void *context, void *object)
{
    auto &self = *static_cast<HaswellBackend *>(context);
    // stop() may already have retired all native objects after proving DMA idle.
    // Pointer membership is checked without dereferencing a retired ABI handle.
    if (self.device_.owns(static_cast<IntelSurface *>(object)))
        self.device_.release(static_cast<IntelSurface *>(object));
}

G2DStatus HaswellBackend::upload(void *context, void *object, const G2DSurfaceView *view)
{
    return view ? static_cast<HaswellBackend *>(context)->device_.upload(static_cast<IntelSurface *>(object), *view)
                : G2D_INVALID;
}

G2DStatus HaswellBackend::upload_region(void *context, void *object, const G2DSurfaceView *view, const G2DRect *rect)
{
    return view && rect ? static_cast<HaswellBackend *>(context)->device_.upload_region(
                              static_cast<IntelSurface *>(object), *view, *rect)
                        : G2D_INVALID;
}

G2DStatus HaswellBackend::upload_regions(void *context, void *object, const G2DSurfaceView *view,
                                        const G2DRect *regions, uint32_t count)
{
    return view ? static_cast<HaswellBackend *>(context)->device_.upload_regions(
                      static_cast<IntelSurface *>(object), *view, regions, count)
                : G2D_INVALID;
}

G2DStatus HaswellBackend::download(void *context, void *object, const G2DRect *rect, G2DSurfaceView *view)
{
    return rect && view ? static_cast<HaswellBackend *>(context)->device_.download(static_cast<IntelSurface *>(object),
                                                                                   *rect, *view)
                        : G2D_INVALID;
}

G2DStatus HaswellBackend::scratch(uint32_t format, uint32_t width, uint32_t height)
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

G2DStatus HaswellBackend::encode(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket)
{
    if (!device_.healthy()) return G2D_DEVICE_LOST;
    if (pending_.sequence) return G2D_BUSY;
    if (!operations || !count || count > G2D_MAX_COMMANDS) return G2D_INVALID;
    bool compute = false;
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
    return compute ? encode_compute(operations, count, ticket) : encode_blt(operations, count, ticket);
}

G2DStatus HaswellBackend::encode_compute(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket)
{
    if (!device_.healthy()) return G2D_DEVICE_LOST;
    if (pending_.sequence) return G2D_BUSY;
    if (!operations || !count || count > G2D_MAX_COMMANDS) return G2D_INVALID;
    uint32_t width[2]{}, height[2]{}, dispatches = 0;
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
        if (op.type != G2D_OP_FILL && op.src == op.dst)
        {
            ++dispatches;
            const auto format = static_cast<IntelSurface *>(op.dst)->desc.format == G2D_BGRA8888 ? 1U : 0U;
            if (width[format] < area.width) width[format] = area.width;
            if (height[format] < area.height) height[format] = area.height;
        }
    }
    if (!dispatches)
    {
        // Retire the empty batch through the same RCS fence without building a compute heap.
        const G2DStatus result = device_.submit_render(nullptr, 0, ticket, 0);
        if (result == G2D_OK || result == G2D_PENDING) pending_ = ticket;
        return result;
    }
    const uint32_t capacity = dispatches * 96;
    auto          *words    = static_cast<uint32_t *>(malloc(uint64_t(capacity) * 4));
    if (!words) return G2D_NO_MEMORY;
    G2DStatus result = G2D_OK;
    for (uint32_t format = 0; format < 2 && result == G2D_OK; ++format)
        if (width[format]) result = scratch(format ? G2D_BGRA8888 : G2D_RGBA8888, width[format], height[format]);
    IntelComputeStorage heap{};
    if (result == G2D_OK) result = device_.prepare_compute(dispatches, &heap);
    uint32_t   page = 0, used = 0;
    const auto append = [&](const IntelPixelDispatch &dispatch) {
        const IntelComputeStorage state{heap.address + uint64_t(page) * 4096, 4096,
                                        static_cast<uint8_t *>(heap.data) + uint64_t(page) * 4096};
        uint32_t                  count_words{};
        const auto status = intel_haswell_compute(state, dispatch, words + used, capacity - used, &count_words,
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
    if (result == G2D_OK) result = device_.submit_render(words, used, ticket, page);
    if (result == G2D_OK || result == G2D_PENDING) pending_ = ticket;
    free(words);
    return result;
}

G2DStatus HaswellBackend::encode_blt(const G2DDriverOperation *operations, uint32_t count, G2DDriverFence ticket)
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
    const uint32_t capacity = count * 24 + 2;
    auto          *words    = static_cast<uint32_t *>(malloc(uint64_t(capacity) * 4));
    if (!words) return G2D_NO_MEMORY;
    G2DStatus result = G2D_OK;
    for (uint32_t f = 0; f < 2 && result == G2D_OK; ++f)
        if (width[f]) result = scratch(f ? G2D_BGRA8888 : G2D_RGBA8888, width[f], height[f]);
    IntelBltEncoder encoder(IntelGeneration::Haswell, words, capacity);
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
    if (result == G2D_OK) result = device_.submit(words, encoder.count(), ticket);
    if (result == G2D_OK || result == G2D_PENDING) pending_ = ticket;
    free(words);
    return result;
}

G2DStatus HaswellBackend::submit(void *context, const G2DDriverOperation *operation, G2DDriverFence ticket)
{
    return static_cast<HaswellBackend *>(context)->encode(operation, 1, ticket);
}

G2DStatus HaswellBackend::batch(void *context, const G2DDriverOperation *operations, uint32_t count,
                                G2DDriverFence ticket)
{
    return static_cast<HaswellBackend *>(context)->encode(operations, count, ticket);
}

G2DStatus HaswellBackend::poll(void *context, G2DDriverFence ticket)
{
    auto     &self   = *static_cast<HaswellBackend *>(context);
    G2DStatus result = self.device_.poll(ticket);
    if (result == G2D_OK && ticket.device_generation == self.pending_.device_generation &&
        ticket.sequence == self.pending_.sequence)
        self.pending_ = {};
    return result;
}

G2DStatus HaswellBackend::quiesce(void *context)
{
    return static_cast<HaswellBackend *>(context)->stop();
}

G2DStatus HaswellBackend::stop()
{
    checked_         = false;
    render_checked_ = peek_mask_checked_ = false;
    G2DStatus result = device_.stop();
    if (result == G2D_OK)
    {
        scratch_[0] = scratch_[1] = nullptr;
        pending_                  = {};
    }
    return result;
}

G2DStatus HaswellBackend::self_test(uint64_t generation)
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

G2DStatus HaswellBackend::handoff_self_test(IntelSurface *(&rejected)[2])
{
    constexpr uint32_t width = 17, height = 5, pitch = 80, bytes = pitch * height;
    const G2DSurfaceDesc desc{width, height, pitch, G2D_BGRA8888, G2D_ALPHA_STRAIGHT};
    const G2DRect        full{0, 0, width, height}, blend{0, 0, width, height - 1};
    const G2DColor       color{207, 51, 99, 128};
    uint8_t              input[bytes], expected[bytes]{}, observed[bytes]{};
    for (uint32_t i = 0; i < bytes; ++i)
        input[i] = uint8_t(i * 23 + 97);
    const G2DSurfaceView source{desc, input, bytes, G2D_ACCESS_READ};
    G2DSurfaceView       reference{desc, expected, bytes, G2D_ACCESS_READ_WRITE};
    G2DSurfaceView       output{desc, observed, bytes, G2D_ACCESS_READ_WRITE};
    const G2DOperation   fill{G2D_OP_FILL, 0, &reference, nullptr, full, 0, 0, color, 0};
    const G2DOperation   composite{G2D_OP_COMPOSITE, G2D_BLEND_SOURCE_OVER, &reference, &source, blend, 0, 0, {}, 0};
    G2DStatus result = g2d_execute(&fill);
    if (result == G2D_OK) result = g2d_execute(&composite);

    IntelSurface *src{}, *dst{};
    if (result == G2D_OK) result = device_.create(desc, &src);
    if (result == G2D_OK) result = device_.create(desc, &dst);
    if (result == G2D_OK) result = device_.upload(src, source);
    if (result != G2D_OK) return result;

    // Paint can write with BLT before RCS blends into the same target. Native
    // scanout then uses BLT to read it. No CPU transfer may mask either handoff.
    const G2DDriverOperation operations[]{
        {sizeof(G2DDriverOperation), G2D_OP_FILL, 0, dst, nullptr, full, 0, 0, color, 0},
        {sizeof(G2DDriverOperation), G2D_OP_COMPOSITE, G2D_BLEND_SOURCE_OVER, dst, src, blend, 0, 0, {}, 0},
        {sizeof(G2DDriverOperation), G2D_OP_BLIT, G2D_COPY_RGBA, src, dst, full, 0, 0, {}, 0},
    };
    uint64_t sequence = 0;
    for (const auto &op : operations)
    {
        const G2DDriverFence ticket{~uint64_t(78), ++sequence};
        result = encode(&op, 1, ticket);
        if (result == G2D_OK || result == G2D_PENDING) result = device_.wait(ticket);
        if (result != G2D_OK)
        {
            write_serial_fmt("gpu haswell: handoff command type=%u status=%d\n", op.type, int(result));
            return result; // Owner stop handles unretired DMA.
        }
        pending_ = {};
    }
    // Read after the last fence so neither readback can affect the BLT copy.
    IntelSurface *const targets[]{dst, src};
    for (auto *target : targets)
    {
        result = device_.download(target, full, output);
        if (result != G2D_OK) return result;
        for (uint32_t byte = 0; byte < bytes; ++byte)
            if (expected[byte] != observed[byte])
            {
                write_serial_fmt("gpu haswell: handoff pixel output=%s byte=%u expected=%u observed=%u\n",
                                 target == dst ? "render" : "blt-copy", byte, unsigned(expected[byte]),
                                 unsigned(observed[byte]));
                rejected[0] = src;
                rejected[1] = dst;
                return G2D_DEVICE_LOST;
            }
    }
    result = device_.release(src);
    return result == G2D_OK ? device_.release(dst) : result;
}

G2DStatus HaswellBackend::render_self_test(IntelSurface *(&rejected)[2])
{
    peek_mask_checked_ = true;
    // Device acceptance uses all 65536 source/destination alpha pairs, byte
    // order conversion, every exact mode, row padding and GPU source snapshots.
    // These are private native objects, never a visible desktop or firmware plane.
    constexpr uint32_t width = 256, height = 256, pitch = width * 4 + 16, bytes = pitch * height;
    auto              *memory = static_cast<uint8_t *>(malloc(uint64_t(bytes) * 3));
    if (!memory) return G2D_NO_MEMORY;
    uint8_t  *input = memory, *expected = memory + bytes, *observed = memory + bytes * 2;
    uint64_t  sequence = 0;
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
            IntelSurface        *src{}, *dst{};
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
                        write_serial_fmt("gpu haswell: RCS test format=%u swap=%u mode=%u alias=%u status=%d\n", format,
                                         swap, mode, uint32_t(alias), int(result));
                        return;
                    }
                    for (uint32_t byte = 0; byte < bytes; ++byte)
                        if (expected[byte] != observed[byte])
                        {
                            write_serial_fmt("gpu haswell: RCS pixel format=%u swap=%u mode=%u alias=%u "
                                             "byte=%u expected=%u observed=%u\n",
                                             format, swap, mode, uint32_t(alias), byte, uint32_t(expected[byte]),
                                             uint32_t(observed[byte]));
                            if (peek_mode)
                            {
                                // Completion was proven. Reject only the optional mask.
                                peek_mask_checked_ = false;
                                break;
                            }
                            rejected[0] = src;
                            rejected[1] = dst;
                            result = G2D_DEVICE_LOST;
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
                G2DDriverFence ticket{~uint64_t(74), ++sequence};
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
            if (result == G2D_OK) result = device_.release(src);
            if (result == G2D_OK) result = device_.release(dst);
        }
    if (result == G2D_OK) write_serial_fmt("gpu haswell: Peek mask enabled=%u\n", unsigned(peek_mask_checked_));
    free(memory); // CPU staging was copied by upload and is never a DMA reference.
    return result;
}
} // namespace gpu

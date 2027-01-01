#include "svga_guest.h"
#include <graphics/accel2d_damage.h>

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);
extern void      write_serial_fmt(const char *, ...);

namespace gpu {
namespace {
constexpr uint32_t kDxContext = 1;

uint32_t reserve_id(uint32_t *ids)
{
    for (uint32_t id = 1; id <= 511; ++id)
        if (!(ids[id / 32] & (1U << (id % 32))))
        {
            ids[id / 32] |= 1U << (id % 32);
            return id;
        }
    return 0;
}

void release_id(uint32_t *ids, uint32_t id)
{
    ids[id / 32] &= ~(1U << (id % 32));
}

// Bit-exact integer IEEE-754 float32 for uint8_t(c) / 255.0f (no x87/SSE).
uint32_t unorm8_bits(uint8_t c)
{
    if (c == 0) return 0x00000000U;
    if (c == 255) return 0x3f800000U;
    uint32_t k = 1;
    while ((uint32_t(c) << k) < 255U)
        ++k;
    const uint64_t scaled = uint64_t(c) << (k + 23U);
    uint64_t       q      = scaled / 255U;
    const uint64_t r      = scaled % 255U;
    if (r * 2U > 255U) ++q;
    return ((127U - k) << 23) | (uint32_t(q) & 0x7fffffU);
}

bool valid_layout(const G2DSurfaceDesc &desc)
{
    return desc.width && desc.height && desc.width <= 8192 && desc.height <= 8192 &&
           desc.stride_bytes >= uint64_t(desc.width) * 4 && desc.stride_bytes <= uint64_t(-1) / desc.height &&
           uint64_t(desc.width) * desc.height * 4 <= 32U * 1024 * 1024 &&
           (desc.format == G2D_RGBA8888 || desc.format == G2D_BGRA8888) &&
           (desc.alpha_mode == G2D_ALPHA_STRAIGHT || desc.alpha_mode == G2D_ALPHA_OPAQUE);
}
} // namespace

G2DStatus SvgaGuest::execute(const uint32_t *words, uint32_t count, bool context)
{
    if (fault_) return G2D_DEVICE_LOST;
    G2DStatus status = device_->execute_context(words, count, context ? kDxContext : uint32_t(-1));
    if (status != G2D_OK && status != G2D_NO_MEMORY && status != G2D_BUSY && status != G2D_UNSUPPORTED) fault_ = true;
    return status;
}

G2DStatus SvgaGuest::initialize(VmwareSvga &device)
{
    if (device_) return G2D_BUSY;
    // As in Linux vmwgfx, check the device-level flags before querying
    // the guest-backed 3D and DX context capabilities.
    constexpr uint32_t k3D = 0x00004000U, kGuestBackedObjects = 0x08000000U, kDx = 0x10000000U;
    constexpr uint32_t kDevCap3D = 0, kDevCapDxContext = 95;
    const uint32_t caps = device.capabilities();
    constexpr uint32_t required = k3D | kGuestBackedObjects | kDx;
    if ((caps & required) != required ||
        !device.device_capability(kDevCap3D) || !device.device_capability(kDevCapDxContext))
        return G2D_UNSUPPORTED;
    device_          = &device;
    G2DStatus status = device.start_command_queue();
    if (status != G2D_OK) return status;
    // Bounded OTables: 512 MOBs/surfaces/shaders, 128 contexts, 16 screen targets.
    // Entries have the public wire sizes 16,64,8,16,64,8; host updates remain private DMA.
    const uint32_t bytes[]{8192, 32768, 1024, 8192, 1024, 1024};
    for (uint32_t i = 0; i < 6; ++i)
    {
        status = svga_memory_allocate(bytes[i], &tables_[i]);
        if (status != G2D_OK)
        {
            for (auto &table : tables_)
                svga_memory_release(&table);
            return status; // No table address has reached the device.
        }
    }
    uint32_t  words[42];
    uint32_t *next = words;
    for (uint32_t i = 0; i < 6; ++i)
    {
        *next++ = 1091;
        *next++ = 20;
        *next++ = i;
        *next++ = tables_[i].root_pfn;
        *next++ = tables_[i].bytes;
        *next++ = 0;
        *next++ = tables_[i].depth;
    }
    published_ = true; // Journal the entire set before any subset can be accepted.
    status     = execute(words, uint32_t(next - words));
    if (status != G2D_OK) return status;
    status = create_mob(64 * 1024, &context_memory_);
    if (status == G2D_OK) status = create_mob(16384, &render_views_);
    if (status == G2D_OK) status = create_mob(16384, &shader_views_);
    if (status != G2D_OK) return status;
    const uint32_t context[]{1143,
                             4,
                             kDxContext,
                             1145,
                             12,
                             kDxContext,
                             context_memory_->id,
                             0,
                             1207,
                             16,
                             kDxContext,
                             render_views_->id,
                             0,
                             0,
                             1207,
                             16,
                             kDxContext,
                             shader_views_->id,
                             2,
                             0};
    context_ = true;
    status   = execute(context, sizeof(context) / 4);
    if (status == G2D_OK) ready_ = true;
    return status;
}

G2DStatus SvgaGuest::restart(VmwareSvga &device)
{
    if (device_ != &device || published_ || context_ || screen_ || ready_ || fault_ || mobs_ || surfaces_ || front_ ||
        readback_ || context_memory_ || render_views_ || shader_views_)
        return G2D_BUSY;
    for (const auto &table : tables_)
        if (table.data.data || table.tables.data) return G2D_BUSY;
    // The core and pixel/display owners must have released every retired CPU
    // wrapper. A new context never makes an old external handle live again.
    device_ = nullptr;
    const G2DStatus status = initialize(device);
    // Capability admission can reject before initialize binds anything. Keep
    // the stopped owner's device identity so a later retry can recheck it.
    if (!device_) device_ = &device;
    return status;
}

G2DStatus SvgaGuest::create_mob(uint32_t bytes, SvgaMob **result)
{
    *result           = nullptr;
    const uint32_t id = reserve_id(mob_ids_);
    if (!id) return G2D_NO_MEMORY;
    auto *mob = static_cast<SvgaMob *>(malloc(sizeof(SvgaMob)));
    if (!mob)
    {
        release_id(mob_ids_, id);
        return G2D_NO_MEMORY;
    }
    *mob             = {};
    G2DStatus status = svga_memory_allocate(bytes, &mob->memory);
    if (status != G2D_OK)
    {
        free(mob);
        release_id(mob_ids_, id);
        return status;
    }
    mob->id   = id;
    mob->next = mobs_;
    mobs_     = mob;
    const uint32_t command[]{1093, 16, mob->id, mob->memory.depth, mob->memory.root_pfn, mob->memory.bytes};
    status = execute(command, sizeof(command) / 4);
    if (status == G2D_OK) *result = mob;
    else if (status == G2D_BUSY)
    {
        // No command was accepted. Drop the unpublished MOB before a retry.
        mobs_ = mob->next;
        release_id(mob_ids_, id);
        svga_memory_release(&mob->memory);
        free(mob);
    }
    return status;
}

G2DStatus SvgaGuest::destroy_mob(SvgaMob *mob)
{
    if (!mob) return G2D_OK;
    SvgaMob **link = &mobs_;
    while (*link && *link != mob)
        link = &(*link)->next;
    if (!*link) return G2D_INVALID;
    const uint32_t command[]{1094, 4, mob->id};
    G2DStatus      status = execute(command, 3);
    if (status != G2D_OK) return status;
    *link = mob->next;
    release_id(mob_ids_, mob->id);
    svga_memory_release(&mob->memory);
    free(mob);
    return G2D_OK;
}

G2DStatus SvgaGuest::create(const G2DSurfaceDesc &desc, SvgaGuestSurface **result, bool scanout)
{
    if (!result) return G2D_INVALID;
    *result = nullptr;
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!valid_layout(desc)) return G2D_UNSUPPORTED;
    if (scanout && (desc.width != device_->width() || desc.height != device_->height())) return G2D_UNSUPPORTED;
    const uint32_t id = reserve_id(surface_ids_);
    if (!id) return G2D_NO_MEMORY;
    auto *surface = static_cast<SvgaGuestSurface *>(malloc(sizeof(SvgaGuestSurface)));
    if (!surface)
    {
        release_id(surface_ids_, id);
        return G2D_NO_MEMORY;
    }
    *surface         = {};
    G2DStatus status = create_mob(desc.width * desc.height * 4, &surface->mob);
    if (status != G2D_OK)
    {
        free(surface);
        release_id(surface_ids_, id);
        return status;
    }
    surface->desc        = desc;
    surface->id          = id;
    surface->view        = id;
    surface->next        = surfaces_;
    surfaces_            = surface;
    const uint32_t flags = (1U << 23) | (1U << 24) | (scanout ? 1U << 16 : 0);
    const uint32_t command[]{1097, 36, surface->id, flags,           68, 1, 1, 0, desc.width, desc.height, 1,
                             1099, 8,  surface->id, surface->mob->id};
    status = execute(command, sizeof(command) / 4);
    const bool surface_defined = status == G2D_OK;
    const uint32_t view[]{1187, 28, surface->view, surface->id, 68, 3, 0, 0, 1};
    if (status == G2D_OK) status = execute(view, sizeof(view) / 4, true);
    const bool view_defined = status == G2D_OK;
    const uint32_t shader_view[]{1185, 32, surface->view, surface->id, 68, 3, 0, 0, 1, 1};
    if (status == G2D_OK) status = execute(shader_view, sizeof(shader_view) / 4, true);
    if (status == G2D_OK)
    {
        surface->exposed = true;
        *result          = surface;
    }
    else if (status == G2D_BUSY)
    {
        // BUSY rejected only the most recent command. Retire the acknowledged
        // prefix before allowing the caller to retry the whole creation.
        G2DStatus retired = G2D_OK;
        if (view_defined)
        {
            const uint32_t destroy_view[]{1186, 4, surface->view};
            retired = execute(destroy_view, sizeof(destroy_view) / 4, true);
        }
        if (retired == G2D_OK && surface_defined)
        {
            const uint32_t destroy_surface[]{1099, 8, surface->id, uint32_t(-1), 1098, 4, surface->id};
            retired = execute(destroy_surface, sizeof(destroy_surface) / 4);
        }
        if (retired == G2D_OK) retired = destroy_mob(surface->mob);
        if (retired != G2D_OK)
        {
            fault_ = true; // Keep the journal and any storage the host can still access.
            return retired == G2D_TIMED_OUT ? retired : G2D_DEVICE_LOST;
        }
        surfaces_ = surface->next;
        release_id(surface_ids_, id);
        free(surface);
    }
    return status;
}

G2DStatus SvgaGuest::upload(SvgaGuestSurface *surface, const G2DSurfaceView &source)
{
    if (!surface) return G2D_INVALID;
    const G2DRect full{0, 0, surface->desc.width, surface->desc.height};
    return upload_region(surface, source, full);
}

G2DStatus SvgaGuest::upload_region(SvgaGuestSurface *surface, const G2DSurfaceView &source, const G2DRect &region)
{
    return upload_regions(surface, source, &region, 1);
}

G2DStatus SvgaGuest::upload_regions(SvgaGuestSurface *surface, const G2DSurfaceView &source, const G2DRect *regions,
                                   uint32_t count)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!surface || !regions || !count || count > G2D_UPLOAD_MAX_REGIONS ||
        !source.pixels || !valid_layout(source.desc) || !(source.access & G2D_ACCESS_READ) ||
        source.desc.width != surface->desc.width || source.desc.height != surface->desc.height ||
        source.bytes < source.desc.stride_bytes * (source.desc.height - 1) + uint64_t(source.desc.width) * 4)
        return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!g2d_damage_valid(regions[i], surface->desc)) return G2D_INVALID;

    uint32_t commands[11 * G2D_UPLOAD_MAX_REGIONS];
    uint32_t *next = commands;
    auto *dst = static_cast<uint8_t *>(surface->mob->memory.data.data);
    const auto *pixels = static_cast<const uint8_t *>(source.pixels);
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &region = regions[i];
        for (uint32_t y = uint32_t(region.y); y < uint32_t(region.y) + region.height; ++y)
            for (uint32_t x = uint32_t(region.x); x < uint32_t(region.x) + region.width; ++x)
            {
                const auto *pixel = pixels + uint64_t(y) * source.desc.stride_bytes + x * 4;
                const uint64_t off = (uint64_t(y) * source.desc.width + x) * 4;
                dst[off]           = pixel[source.desc.format == G2D_RGBA8888 ? 0 : 2];
                dst[off + 1]       = pixel[1];
                dst[off + 2]       = pixel[source.desc.format == G2D_RGBA8888 ? 2 : 0];
                dst[off + 3]       = pixel[3];
            }
        if (region.width == surface->desc.width && region.height == surface->desc.height)
        {
            const uint32_t command[]{1102, 4, surface->id};
            for (uint32_t word : command) *next++ = word;
        }
        else
        {
            // UpdateGBImage carries a GB image ID followed by a half-open SVGA3dBox.
            const uint32_t command[]{1101, 36, surface->id, 0, 0, uint32_t(region.x), uint32_t(region.y), 0,
                                     region.width, region.height, 1};
            for (uint32_t word : command) *next++ = word;
        }
    }
    __atomic_thread_fence(__ATOMIC_RELEASE);
    return execute(commands, uint32_t(next - commands));
}

G2DStatus SvgaGuest::download(SvgaGuestSurface *surface, const G2DRect &rect, G2DSurfaceView &target)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!surface || !target.pixels || !(target.access & G2D_ACCESS_WRITE) || !valid_layout(target.desc) ||
        !g2d_damage_valid(rect, surface->desc) || target.desc.width != rect.width || target.desc.height != rect.height ||
        target.bytes < target.desc.stride_bytes * (rect.height - 1) + uint64_t(rect.width) * 4)
        return G2D_INVALID;

    const SvgaGuestSurface *transfer = surface;
    uint32_t x_start = uint32_t(rect.x), y_start = uint32_t(rect.y);
    if (!surface->buffer && (rect.width != surface->desc.width || rect.height != surface->desc.height))
    {
        // Copy the crop into a tightly packed guest-backed texture. A whole-surface
        // readback then transfers just that rectangle and leaves the source resident.
        if (readback_ && (readback_->desc.width != rect.width || readback_->desc.height != rect.height))
        {
            const G2DStatus status = release(readback_);
            if (status != G2D_OK) return status;
            readback_ = nullptr;
        }
        if (!readback_)
        {
            const G2DSurfaceDesc desc{rect.width, rect.height, uint64_t(rect.width) * 4, G2D_RGBA8888,
                                      G2D_ALPHA_STRAIGHT};
            const G2DStatus status = create(desc, &readback_);
            if (status != G2D_OK && status != G2D_NO_MEMORY) return status;
            // An allocation shortage can still use the original texture's existing MOB.
            if (readback_) readback_->exposed = false;
        }
        if (readback_)
        {
            const G2DStatus status = copy(*readback_, 0, 0, *surface, rect);
            if (status != G2D_OK) return status;
            transfer          = readback_;
            x_start = y_start = 0;
        }
    }
    const uint32_t command[]{1104, 4, transfer->id};
    G2DStatus      status = execute(command, 3);
    if (status != G2D_OK) return status;
    const auto *source = static_cast<const uint8_t *>(transfer->mob->memory.data.data);
    for (uint32_t y = 0; y < rect.height; ++y)
        for (uint32_t x = 0; x < rect.width; ++x)
        {
            const auto *pixel = source + ((uint64_t(y_start) + y) * transfer->desc.width + x_start + x) * 4;
            auto       *dst   = static_cast<uint8_t *>(target.pixels) + uint64_t(y) * target.desc.stride_bytes + x * 4;
            dst[0]            = pixel[target.desc.format == G2D_RGBA8888 ? 0 : 2];
            dst[1]            = pixel[1];
            dst[2]            = pixel[target.desc.format == G2D_RGBA8888 ? 2 : 0];
            dst[3]            = pixel[3];
        }
    return G2D_OK;
}

uint32_t *SvgaGuest::clear_words(uint32_t *words, SvgaGuestSurface &dst, G2DColor color)
{
    const uint32_t packet[]{1176,
                            20,
                            dst.view,
                            unorm8_bits(color.r),
                            unorm8_bits(color.g),
                            unorm8_bits(color.b),
                            unorm8_bits(color.a)};
    for (uint32_t word : packet)
        *words++ = word;
    return words;
}

uint32_t *SvgaGuest::copy_words(uint32_t *words, SvgaGuestSurface &dst, uint32_t x, uint32_t y, SvgaGuestSurface &src,
                                const G2DRect &rect)
{
    const uint32_t packet[]{
        1178, 52, dst.id, 0, src.id, 0, x, y, 0, rect.width, rect.height, 1, uint32_t(rect.x), uint32_t(rect.y), 0};
    for (uint32_t word : packet)
        *words++ = word;
    return words;
}

G2DStatus SvgaGuest::clear(SvgaGuestSurface &surface, G2DColor color)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    uint32_t words[7];
    clear_words(words, surface, color);
    return execute(words, 7, true);
}

G2DStatus SvgaGuest::copy(SvgaGuestSurface &dst, uint32_t x, uint32_t y, SvgaGuestSurface &src, const G2DRect &rect)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (rect.x < 0 || rect.y < 0 || !rect.width || !rect.height || uint64_t(rect.x) + rect.width > src.desc.width ||
        uint64_t(rect.y) + rect.height > src.desc.height || uint64_t(x) + rect.width > dst.desc.width ||
        uint64_t(y) + rect.height > dst.desc.height || &src == &dst)
        return G2D_UNSUPPORTED;
    uint32_t words[15];
    copy_words(words, dst, x, y, src, rect);
    return execute(words, 15, true);
}

G2DStatus SvgaGuest::present(SvgaGuestSurface &surface, const G2DRect *regions, uint32_t count)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (surface.desc.width != device_->width() || surface.desc.height != device_->height()) return G2D_UNSUPPORTED;
    const G2DRect full{0, 0, surface.desc.width, surface.desc.height};
    if (!regions)
    {
        regions = &full;
        count   = 1;
    }
    if (!count || count > G2D_DISPLAY_MAX_REGIONS) return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!g2d_damage_valid(regions[i], surface.desc)) return G2D_INVALID;
    G2DStatus status = G2D_OK;
    if (!screen_)
    {
        const uint32_t define[]{1124, 28, 0, surface.desc.width, surface.desc.height, 0, 0, 1, 96};
        status  = execute(define, sizeof(define) / 4);
        screen_ = status == G2D_OK;
    }
    if (status != G2D_OK) return status;
    uint32_t  command[6 + 7 * G2D_DISPLAY_MAX_REGIONS]{1126, 16, 0, surface.id, 0, 0};
    uint32_t *out = command + 6;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        const uint32_t update[]{1127, 20, 0, uint32_t(rect.x), uint32_t(rect.y), rect.width, rect.height};
        for (uint32_t word : update)
            *out++ = word;
    }
    status = execute(command, uint32_t(out - command));
    if (status == G2D_OK) front_ = &surface;
    return status;
}

G2DStatus SvgaGuest::retire_host(SvgaGuestSurface *surface)
{
    if (!surface->id) return G2D_OK;
    if (fault_) return G2D_DEVICE_LOST;
    // Drop the fixed renderer's bindings before destroying resources or their DMA MOBs.
    const uint32_t unbind[]{1161, 4, uint32_t(-1), 1149, 16, 0, 2, uint32_t(-1), uint32_t(-1), 1148, 20,
                            0,    2, uint32_t(-1), 0,    0};
    G2DStatus      status = execute(unbind, sizeof(unbind) / 4, true);
    if (status != G2D_OK) return status;
    if (!surface->buffer)
    {
        const uint32_t view[]{1188, 4, surface->view, 1186, 4, surface->view};
        status = execute(view, sizeof(view) / 4, true);
    }
    const uint32_t command[]{1099, 8, surface->id, uint32_t(-1), 1098, 4, surface->id};
    if (status == G2D_OK) status = execute(command, sizeof(command) / 4);
    if (status == G2D_OK) status = destroy_mob(surface->mob);
    if (status != G2D_OK) return status;
    release_id(surface_ids_, surface->id);
    surface->id = surface->view = 0;
    surface->mob                = nullptr;
    return G2D_OK;
}

G2DStatus SvgaGuest::release(SvgaGuestSurface *surface)
{
    if (!surface) return G2D_OK;
    if (surface == front_) return G2D_BUSY;
    SvgaGuestSurface **link = &surfaces_;
    while (*link && *link != surface)
        link = &(*link)->next;
    if (!*link) return G2D_INVALID;
    G2DStatus status = retire_host(surface);
    if (status != G2D_OK) return status;
    *link = surface->next;
    free(surface);
    return G2D_OK;
}

G2DStatus SvgaGuest::create_constant_buffer(uint32_t bytes, SvgaGuestSurface **result)
{
    if (!result) return G2D_INVALID;
    *result = nullptr;
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!bytes || bytes > 65536 || (bytes & 255)) return G2D_INVALID;
    const uint32_t id = reserve_id(surface_ids_);
    if (!id) return G2D_NO_MEMORY;
    auto *surface = static_cast<SvgaGuestSurface *>(malloc(sizeof(SvgaGuestSurface)));
    if (!surface)
    {
        release_id(surface_ids_, id);
        return G2D_NO_MEMORY;
    }
    *surface         = {};
    G2DStatus status = create_mob(bytes, &surface->mob);
    if (status != G2D_OK)
    {
        release_id(surface_ids_, id);
        free(surface);
        return status;
    }
    surface->buffer = true;
    surface->id     = id;
    surface->desc   = {bytes / 4, 1, bytes, G2D_RGBA8888, G2D_ALPHA_STRAIGHT};
    surface->next   = surfaces_;
    surfaces_       = surface;
    // DX buffers require an explicit one-element array and zero samples.
    const uint32_t command[]{1134, 44, surface->id, 1U << 22,        37, 1, 0, 0, bytes, 1, 1, 1, 0,
                             1099, 8,  surface->id, surface->mob->id};
    status = execute(command, sizeof(command) / 4);
    if (status == G2D_OK)
    {
        surface->exposed = true;
        *result          = surface;
    }
    return status;
}

G2DStatus SvgaGuest::stop()
{
    if (!device_) return G2D_OK;
    if (fault_) return G2D_DEVICE_LOST; // Preserve every published DMA object after ambiguous execution.
    G2DStatus status = device_->quiesce_pending();
    if (status != G2D_OK) return status;
    if (screen_)
    {
        const uint32_t command[]{1125, 4, 0};
        status = execute(command, 3);
        if (status != G2D_OK) return status;
        screen_ = false;
        front_  = nullptr;
    }
    // Quiesce retires host objects, but the core still owns its CPU wrapper handles.
    // Exposed wrappers survive until release_surface after successful quiesce.
    for (SvgaGuestSurface *surface = surfaces_; surface; surface = surface->next)
    {
        status = retire_host(surface);
        if (status != G2D_OK) return status;
    }
    readback_ = nullptr;
    for (SvgaGuestSurface **link = &surfaces_; *link;)
    {
        if ((*link)->exposed)
        {
            link = &(*link)->next;
            continue;
        }
        auto *orphan = *link;
        *link        = orphan->next;
        free(orphan);
    }
    if (context_)
    {
        const uint32_t command[]{1144, 4, kDxContext};
        status = execute(command, 3);
        if (status != G2D_OK) return status;
        context_ = false;
    }
    while (mobs_)
    {
        status = destroy_mob(mobs_);
        if (status != G2D_OK) return status;
    }
    if (published_)
    {
        uint32_t  words[42];
        uint32_t *next = words;
        for (uint32_t i = 6; i-- > 0;)
        {
            *next++ = 1091;
            *next++ = 20;
            *next++ = i;
            *next++ = 0;
            *next++ = 0;
            *next++ = 0;
            *next++ = uint32_t(-1);
        }
        status = execute(words, uint32_t(next - words));
        if (status != G2D_OK) return status;
        published_ = false;
    }
    status = device_->stop();
    if (status != G2D_OK) return status;
    for (auto &table : tables_)
        svga_memory_release(&table);
    ready_          = false;
    context_memory_ = render_views_ = shader_views_ = nullptr;
    return G2D_OK;
}
} // namespace gpu

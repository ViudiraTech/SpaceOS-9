#include "vmware_svga.h"
#include "../display_patch.h"

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern void      write_serial_fmt(const char *, ...);

namespace gpu {
namespace {
constexpr uint32_t kVersion2 = 0x90000002;
constexpr uint32_t kCap3D = 0x4000, kCapExtended = 0x8000, kCapIrqMask = 0x40000;
constexpr uint32_t kFifoFence = 1;
constexpr uint32_t kContext   = 1;

uint32_t bgra(const uint8_t *pixel, uint32_t format)
{
    const uint32_t r = pixel[format == G2D_RGBA8888 ? 0 : 2];
    const uint32_t b = pixel[format == G2D_RGBA8888 ? 2 : 0];
    return b | uint32_t(pixel[1]) << 8 | r << 16 | uint32_t(pixel[3]) << 24;
}

// Only pixel storage uses this helper; FIFO and register access remain scalar.
// SpaceKernel modules run without SSE/FP state, so assemble 64-bit scalar stores
// when aligned and drain with SFENCE before UPDATE in the caller.
void write_cpu_pixels(volatile uint32_t *destination, const uint32_t *source, uint32_t count)
{
    if (count && (reinterpret_cast<uintptr_t>(destination) & 7U))
    {
        *destination++ = *source++;
        --count;
    }
    auto *dst64 = reinterpret_cast<volatile uint64_t *>(destination);
    while (count >= 2)
    {
        const uint64_t pair = uint64_t(source[0]) | (uint64_t(source[1]) << 32);
        *dst64++ = pair;
        source += 2;
        count -= 2;
    }
    destination = reinterpret_cast<volatile uint32_t *>(dst64);
    while (count--)
        *destination++ = *source++;
}

bool layout(const G2DSurfaceDesc &desc)
{
    return desc.width && desc.height && desc.width <= 8192 && desc.height <= 8192 &&
           desc.stride_bytes >= uint64_t(desc.width) * 4 &&
           desc.stride_bytes <= uint64_t((__SIZE_TYPE__)-1) / desc.height &&
           (desc.format == G2D_RGBA8888 || desc.format == G2D_BGRA8888) &&
           (desc.alpha_mode == G2D_ALPHA_STRAIGHT || desc.alpha_mode == G2D_ALPHA_OPAQUE);
}
} // namespace

G2DStatus VmwareSvga::wait_idle()
{
    const uint64_t start = gpu_now_ns();
    write(21, 1); // SYNC kicks the FIFO. BUSY drains command parsing, not a substitute for a 3D fence.
    while (read(22) || (started_ && fifo_.progress() == G2D_PENDING))
    {
        if (gpu_now_ns() - start >= G2D_DEVICE_TIMEOUT_NS) return G2D_TIMED_OUT;
        gpu_sleep_ns(100000);
    }
    if (started_ && fifo_.progress() != G2D_OK) return G2D_DEVICE_LOST;
    return G2D_OK;
}

G2DStatus VmwareSvga::start(const GpuPciDevice &pci, uint32_t width, uint32_t height)
{
    if (started_ || io_base_) return G2D_BUSY; // No implicit reset/rebind; restart validates a stopped owner.
    if (pci.vendor != 0x15ad || pci.device != 0x0405) return G2D_UNSUPPORTED;
    if (pci.bars[0].memory || !pci.bars[0].address || pci.bars[0].address > 65520 ||
        (pci.bars[0].bytes && pci.bars[0].bytes < 8) || !pci.bars[1].memory || !pci.bars[2].memory ||
        ((width == 0) != (height == 0)))
        return G2D_UNSUPPORTED;
    // PCI discovery intentionally does not size I/O BARs. The assigned BAR must still
    // match this known SVGA II index/value register layout; do not probe a live BAR.
    const uint32_t io_bar = gpu_pci_read32(&pci, 0x10);
    if (!(io_bar & 1) || (io_bar & ~3U) != pci.bars[0].address) return G2D_UNSUPPORTED;
    const bool restarting = bound_;
    pci_                  = pci;
    for (uint32_t i = 0; i < 6; ++i)
        bound_bars_[i] = gpu_pci_read32(&pci, 0x10 + i * 4);
    bound_   = true;
    stopped_ = false;
    gpu_pci_write32(&pci, 4, (gpu_pci_read32(&pci, 4) & 0xffffU) | 7U | (1U << 10));
    io_base_ = uint16_t(pci.bars[0].address);
    write(0, kVersion2);
    if (read(0) != kVersion2) return G2D_UNSUPPORTED;
    // A FIFO parsing fence is not a display-mode-change acknowledgement. Preserve
    // the firmware mode during initial takeover; live modesetting is a separate path.
    const uint32_t boot_width = read(2), boot_height = read(3);
    const bool     native_firmware = (read(1) & 1) != 0;
    if (!width)
    {
        if (!native_firmware) return G2D_UNSUPPORTED; // VBE firmware leaves stale SVGA mode registers.
        width  = boot_width;
        height = boot_height;
    }
    if ((native_firmware && (width != boot_width || height != boot_height)) || !width || !height || width > 8192 ||
        height > 8192 || uint64_t(width) * height > 8 * 1024 * 1024)
        return G2D_UNSUPPORTED;
    capabilities_ = read(17);
    if (width > read(4) || height > read(5)) return G2D_UNSUPPORTED;
    if (capabilities_ & kCapIrqMask) write(33, 0);
    G2DStatus status = wait_idle();
    if (status != G2D_OK) return status;
    write(20, 0); // CONFIG_DONE: stop firmware FIFO ownership before initializing our ring.
    write(1, 0);
    const uint32_t fifo_bytes = read(19), registers = (capabilities_ & kCapExtended) ? read(30) : 4;
    vram_bytes_ = read(15);
    if (vram_bytes_ > pci.bars[1].bytes) vram_bytes_ = uint32_t(pci.bars[1].bytes);
    // FB_SIZE describes the current primary image, not the addressable VRAM staging window.
    if (!vram_bytes_ || vram_bytes_ > 256U * 1024 * 1024 || fifo_bytes < 4096 || fifo_bytes > pci.bars[2].bytes ||
        fifo_bytes > 16U * 1024 * 1024 || (fifo_bytes & 3) || registers < 4 || registers > 4096 ||
        uint64_t(registers) * 4 + 8 > fifo_bytes || read(13) != pci.bars[1].address || read(18) != pci.bars[2].address)
        return G2D_UNSUPPORTED;
    void *mapped = nullptr;
    if (restarting)
    {
        if (!vram_ || !fifo_mapping_ || vram_bytes_ != mapped_vram_bytes_ || fifo_bytes != mapped_fifo_bytes_)
            return G2D_DEVICE_LOST;
        mapped = const_cast<uint32_t *>(fifo_mapping_);
    }
    else
    {
        status = gpu_mmio_map(&pci, 1, 0, vram_bytes_, &mapped);
        if (status != G2D_OK) return status;
        vram_              = static_cast<volatile uint8_t *>(mapped);
        mapped_vram_bytes_ = vram_bytes_;
        status             = gpu_mmio_map(&pci, 2, 0, fifo_bytes, &mapped);
        if (status != G2D_OK) return status;
        fifo_mapping_      = static_cast<volatile uint32_t *>(mapped);
        mapped_fifo_bytes_ = fifo_bytes;
    }
    status = fifo_.initialize(static_cast<volatile uint32_t *>(mapped), fifo_bytes, registers * 4);
    if (status != G2D_OK) return status;
    // Report the binary-compatible 2.1 guest protocol before enabling the device/FIFO.
    // A nonzero general 3D capability does not replace this host/guest negotiation.
    if ((capabilities_ & kCap3D) && registers > 288)
    {
        static_cast<volatile uint32_t *>(mapped)[288] = 0x00020001;
        __asm__ volatile("sfence" ::: "memory");
    }
    // The intervening CPU owner also emits fences on this device. Advance past
    // its last observed value, while preserving our sequence if the host reset
    // its FIFO fence register. Comparisons use the protocol's 32-bit serial order.
    const uint32_t observed_fence = fifo_.fence();
    if (!restarting || int32_t(observed_fence - next_fence_) > 0) next_fence_ = observed_fence;
    write(2, width);
    write(3, height);
    write(7, 32);
    write(1, 1);
    started_            = true;
    pitch_              = read(12);
    framebuffer_offset_ = read(14);
    if (read(2) != width || read(3) != height || read(7) != 32 || read(9) != 0xff0000 || read(10) != 0xff00 ||
        read(11) != 0xff || pitch_ < uint64_t(width) * 4 || (pitch_ & 3) || (framebuffer_offset_ & 3) ||
        uint64_t(framebuffer_offset_) + uint64_t(pitch_) * height > vram_bytes_)
        return G2D_UNSUPPORTED;
    width_  = width;
    height_ = height;
    cpu_shadow_valid_ = false;
    // VRAM staging is outside the primary display and never aliases a managed CPU Surface.
    staging_offset_ = uint32_t((uint64_t(framebuffer_offset_) + uint64_t(pitch_) * height + 4095) & ~4095ULL);
    staging_bytes_  = staging_offset_ <= vram_bytes_ ? vram_bytes_ - staging_offset_ : 0;
    if (staging_bytes_ > 32U * 1024 * 1024) staging_bytes_ = 32U * 1024 * 1024;
    write(20, 1);
    started_ = healthy_ = true;
    const uint32_t legacy_version =
        registers > 17 ? static_cast<volatile uint32_t *>(mapped)[(fifo_.capabilities() & (1U << 8)) ? 17 : 7] : 0;
    uint32_t device_3d = 0;
    if (capabilities_ & 0x08000000U) // GBOBJECTS devices expose capabilities through DEV_CAP.
    {
        write(52, 0); // SVGA3D_DEVCAP_3D.
        device_3d = read(52);
    }
    write_serial_fmt("gpu svga: fifo_registers=%u legacy_hw=%x devcap_3d=%u pitch=%u offset=%u\n", registers,
                     legacy_version, device_3d, pitch_, framebuffer_offset_);
    three_dimensional_ = (capabilities_ & kCap3D) && (fifo_.capabilities() & kFifoFence) &&
                         legacy_version >= 0x00020000 && staging_bytes_ >= 4096;
    if (three_dimensional_)
    {
        const uint32_t command[] = {1045, 4, kContext};
        status                   = execute(command, 3);
        if (status != G2D_OK) return status;
        context_ = true;
    }
    return G2D_OK;
}

G2DStatus VmwareSvga::restart()
{
    if (!bound_ || !stopped_ || started_ || healthy_ || native_started_ || native_pending_ || native_fault_ ||
        device_pending_ || recovery_started_ || recovery_failed_ || context_ || pending_fence_ || surfaces_ ||
        device_commands_.data || native_commands_.data || recovery_commands_.data)
        return G2D_BUSY;
    if (gpu_pci_read32(&pci_, 0) != (uint32_t(pci_.device) << 16 | pci_.vendor)) return G2D_DEVICE_LOST;
    for (uint32_t i = 0; i < 6; ++i)
        if (gpu_pci_read32(&pci_, 0x10 + i * 4) != bound_bars_[i]) return G2D_DEVICE_LOST;
    // A historical stop is not ownership of the device. The intervening CPU
    // display owner must have disabled its FIFO and primary before we touch it.
    if (read(20) || (read(1) & 1)) return G2D_BUSY;
    const GpuPciDevice pci   = pci_;
    const uint32_t     width = width_, height = height_;
    io_base_ = 0;
    return start(pci, width, height);
}

G2DStatus VmwareSvga::enqueue(const uint32_t *words, uint32_t count)
{
    const uint64_t start = gpu_now_ns();
    for (;;)
    {
        G2DStatus status = fifo_.write(words, count);
        if (status != G2D_BUSY) return status;
        write(21, 1);
        if (gpu_now_ns() - start >= G2D_DEVICE_TIMEOUT_NS) return G2D_TIMED_OUT;
        gpu_sleep_ns(100000);
    }
}

G2DStatus VmwareSvga::submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket)
{
    if (!healthy_) return G2D_DEVICE_LOST;
    if (!words || !count || count > 64 * 1024 / 4) return G2D_INVALID;
    if (!(fifo_.capabilities() & kFifoFence)) return G2D_UNSUPPORTED;
    if (pending_fence_) return G2D_BUSY;
    // Publish body and its completion fence together. A rejected FIFO reservation has no
    // writes; callers can discard their stream as soon as it has been copied into MMIO.
    auto *stream = static_cast<uint32_t *>(malloc((count + 2) * sizeof(uint32_t)));
    if (!stream) return G2D_NO_MEMORY;
    for (uint32_t i = 0; i < count; ++i)
        stream[i] = words[i];
    uint32_t fence = ++next_fence_;
    if (!fence) fence = ++next_fence_;
    stream[count]     = 30; // SVGA_CMD_FENCE.
    stream[count + 1] = fence;
    G2DStatus status  = enqueue(stream, count + 2);
    free(stream);
    if (status != G2D_OK)
    {
        if (status == G2D_DEVICE_LOST || status == G2D_TIMED_OUT) healthy_ = false;
        return status;
    }
    pending_fence_  = fence;
    pending_ticket_ = ticket;
    write(21, 1);
    return G2D_PENDING;
}

G2DStatus VmwareSvga::poll(G2DDriverFence ticket)
{
    if (native_pending_) return poll_context(ticket);
    if (!pending_fence_ || ticket.device_generation != pending_ticket_.device_generation ||
        ticket.sequence != pending_ticket_.sequence)
        return G2D_INVALID;
    if (int32_t(fifo_.fence() - pending_fence_) < 0) return G2D_PENDING;
    __atomic_thread_fence(__ATOMIC_ACQUIRE);
    pending_fence_  = 0;
    pending_ticket_ = {};
    return G2D_OK;
}

G2DStatus VmwareSvga::execute(const uint32_t *words, uint32_t count)
{
    if (!(fifo_.capabilities() & kFifoFence))
    {
        G2DStatus status = enqueue(words, count);
        if (status == G2D_OK) status = wait_idle();
        if (status == G2D_DEVICE_LOST || status == G2D_TIMED_OUT) healthy_ = false;
        return status;
    }
    const G2DDriverFence ticket{uint64_t(-1), uint64_t(next_fence_) + 1};
    G2DStatus            status = submit(words, count, ticket);
    if (status != G2D_PENDING) return status;
    const uint64_t start = gpu_now_ns();
    do
    {
        status = poll(ticket);
        if (status == G2D_PENDING)
        {
            if (gpu_now_ns() - start >= G2D_DEVICE_TIMEOUT_NS)
            {
                healthy_ = false;
                return G2D_TIMED_OUT;
            }
            gpu_sleep_ns(100000);
        }
    } while (status == G2D_PENDING);
    return status;
}

G2DStatus VmwareSvga::create(const G2DSurfaceDesc &desc, SvgaSurface **surface)
{
    if (!surface) return G2D_INVALID;
    *surface = nullptr;
    if (!has_3d()) return healthy_ ? G2D_UNSUPPORTED : G2D_DEVICE_LOST;
    if (!layout(desc) || uint64_t(desc.width) * desc.height * 4 > staging_bytes_) return G2D_UNSUPPORTED;
    if (next_surface_ == uint32_t(-1)) return G2D_NO_MEMORY;
    auto *resource = static_cast<SvgaSurface *>(malloc(sizeof(SvgaSurface)));
    if (!resource) return G2D_NO_MEMORY;
    *resource = {desc, ++next_surface_, surfaces_};
    surfaces_ = resource; // Journal before acceptance; a timeout cannot orphan an accepted host allocation.
    const uint32_t command[] = {1040, 48, resource->id, (1U << 5) | (1U << 6), 2, 1, 0, 0, 0,
                                0,    0,  desc.width,   desc.height,           1};
    G2DStatus      status    = execute(command, sizeof(command) / 4);
    if (status == G2D_OK) *surface = resource;
    return status;
}

G2DStatus VmwareSvga::release(SvgaSurface *surface)
{
    SvgaSurface **link = &surfaces_;
    while (*link && *link != surface)
        link = &(*link)->next;
    if (!*link) return G2D_INVALID;
    if (surface->id)
    {
        if (!healthy_) return G2D_DEVICE_LOST;
        const uint32_t command[] = {1041, 4, surface->id};
        G2DStatus      status    = execute(command, 3);
        if (status != G2D_OK) return status;
    }
    *link = surface->next;
    free(surface);
    return G2D_OK;
}

G2DStatus VmwareSvga::transfer(SvgaSurface &surface, const G2DRect &rect, bool to_host)
{
    // Guest framebuffer memory is the protocol's reserved GMR id -2. Transfer boxes
    // address a private packed staging image, never arbitrary process physical pages.
    const uint32_t command[] = {1044,
                                64,
                                uint32_t(-1) - 1,
                                staging_offset_,
                                rect.width * 4,
                                surface.id,
                                0,
                                0,
                                to_host ? 1U : 2U,
                                uint32_t(rect.x),
                                uint32_t(rect.y),
                                0,
                                rect.width,
                                rect.height,
                                1,
                                0,
                                0,
                                0};
    return execute(command, sizeof(command) / 4);
}

G2DStatus VmwareSvga::upload(SvgaSurface *surface, const G2DSurfaceView &source)
{
    if (!has_3d()) return G2D_DEVICE_LOST;
    if (!surface || !source.pixels || !layout(source.desc) || !(source.access & G2D_ACCESS_READ) ||
        source.desc.width != surface->desc.width || source.desc.height != surface->desc.height ||
        source.bytes < source.desc.stride_bytes * (source.desc.height - 1) + uint64_t(source.desc.width) * 4)
        return G2D_INVALID;
    auto *stage = reinterpret_cast<volatile uint32_t *>(vram_ + staging_offset_);
    for (uint32_t y = 0; y < source.desc.height; ++y)
        for (uint32_t x = 0; x < source.desc.width; ++x)
            stage[uint64_t(y) * source.desc.width + x] =
                bgra(static_cast<const uint8_t *>(source.pixels) + uint64_t(y) * source.desc.stride_bytes + x * 4,
                     source.desc.format);
    __asm__ volatile("sfence" ::: "memory");
    return transfer(*surface, {0, 0, source.desc.width, source.desc.height}, true);
}

G2DStatus VmwareSvga::download(SvgaSurface *surface, const G2DRect &rect, G2DSurfaceView &target)
{
    if (!has_3d()) return G2D_DEVICE_LOST;
    if (!surface || !target.pixels || !(target.access & G2D_ACCESS_WRITE) || !layout(target.desc) || rect.x < 0 ||
        rect.y < 0 || !rect.width || !rect.height || target.desc.width != rect.width ||
        target.desc.height != rect.height || uint64_t(rect.x) + rect.width > surface->desc.width ||
        uint64_t(rect.y) + rect.height > surface->desc.height ||
        target.bytes < target.desc.stride_bytes * (rect.height - 1) + uint64_t(rect.width) * 4)
        return G2D_INVALID;
    G2DStatus status = transfer(*surface, rect, false);
    if (status != G2D_OK) return status;
    const auto *stage = reinterpret_cast<volatile const uint32_t *>(vram_ + staging_offset_);
    for (uint32_t y = 0; y < rect.height; ++y)
        for (uint32_t x = 0; x < rect.width; ++x)
        {
            const uint32_t value = stage[uint64_t(y) * rect.width + x];
            auto *pixel = static_cast<uint8_t *>(target.pixels) + uint64_t(y) * target.desc.stride_bytes + x * 4;
            pixel[0]    = uint8_t(value >> (target.desc.format == G2D_RGBA8888 ? 16 : 0));
            pixel[1]    = uint8_t(value >> 8);
            pixel[2]    = uint8_t(value >> (target.desc.format == G2D_RGBA8888 ? 0 : 16));
            pixel[3]    = uint8_t(value >> 24);
        }
    return G2D_OK;
}

uint32_t *VmwareSvga::clear_words(uint32_t *words, SvgaSurface &dst, const G2DRect &rect, G2DColor color)
{
    const uint32_t packet[] = {1050,
                               20,
                               kContext,
                               2,
                               dst.id,
                               0,
                               0,
                               1055,
                               20,
                               kContext,
                               0,
                               0,
                               dst.desc.width,
                               dst.desc.height,
                               1057,
                               36,
                               kContext,
                               1,
                               uint32_t(color.b) | uint32_t(color.g) << 8 | uint32_t(color.r) << 16 |
                                   uint32_t(color.a) << 24,
                               0x3f800000,
                               0,
                               uint32_t(rect.x),
                               uint32_t(rect.y),
                               rect.width,
                               rect.height};
    for (uint32_t word : packet)
        *words++ = word;
    return words;
}

uint32_t *VmwareSvga::copy_words(uint32_t *words, SvgaSurface &dst, uint32_t dx, uint32_t dy, SvgaSurface &src,
                                 const G2DRect &rect)
{
    const uint32_t packet[] = {
        1042, 60, src.id, 0, 0, dst.id, 0, 0, dx, dy, 0, rect.width, rect.height, 1, uint32_t(rect.x), uint32_t(rect.y),
        0};
    for (uint32_t word : packet)
        *words++ = word;
    return words;
}

G2DStatus VmwareSvga::present(SvgaSurface *surface)
{
    if (!has_3d()) return G2D_DEVICE_LOST;
    if (!surface || surface->desc.width != width_ || surface->desc.height != height_) return G2D_UNSUPPORTED;
    const uint32_t command[] = {1058, 28, surface->id, 0, 0, width_, height_, 0, 0};
    return execute(command, sizeof(command) / 4);
}

G2DStatus VmwareSvga::present_cpu(const G2DSurfaceView &source, const G2DRect *damage, const DisplayPatch *patch)
{
    if (!healthy_) return G2D_DEVICE_LOST;
    if (!source.pixels || !layout(source.desc) || !(source.access & G2D_ACCESS_READ) || source.desc.width != width_ ||
        source.desc.height != height_ ||
        source.bytes < source.desc.stride_bytes * (height_ - 1) + uint64_t(width_) * 4 || pending_fence_ ||
        (patch && !patch->fits(source.desc)))
        return G2D_INVALID;
    const uint64_t shadow_bytes = uint64_t(width_) * height_ * sizeof(uint32_t);
    if (!cpu_shadow_ || cpu_shadow_bytes_ != shadow_bytes)
    {
        auto *shadow = static_cast<uint32_t *>(malloc((__SIZE_TYPE__)shadow_bytes));
        if (!shadow) return G2D_NO_MEMORY;
        // The old shadow remains intentionally unreclaimed: a stopped display
        // owner may still be observed by a late caller during recovery.
        cpu_shadow_       = shadow;
        cpu_shadow_bytes_ = shadow_bytes;
        cpu_shadow_valid_ = false;
    }

    uint32_t scan_x1 = 0, scan_y1 = 0, scan_x2 = width_, scan_y2 = height_;
    if (cpu_shadow_valid_ && damage != nullptr)
    {
        if (damage->x < 0 || damage->y < 0 || damage->width == 0 || damage->height == 0 ||
            uint64_t(damage->x) + damage->width > width_ || uint64_t(damage->y) + damage->height > height_)
            return G2D_INVALID;
        scan_x1 = uint32_t(damage->x);
        scan_y1 = uint32_t(damage->y);
        scan_x2 = scan_x1 + damage->width;
        scan_y2 = scan_y1 + damage->height;
    }

    struct DirtyRect
    {
        uint32_t x1, y1, x2, y2;
    };
    constexpr uint32_t kMaxDirtyRects = 64;
    DirtyRect           dirty[kMaxDirtyRects]{};
    uint32_t            dirty_count = 0;
    bool                dirty_overflow = false;
    const auto         *pixels = static_cast<const uint8_t *>(source.pixels);
    const uint32_t panel_x = patch ? uint32_t(patch->x) : 0;
    const uint32_t panel_width = patch ? patch->source.desc.width : 0;
    for (uint32_t y = scan_y1; y < scan_y2; ++y)
    {
        const auto *src = pixels + uint64_t(y) * source.desc.stride_bytes;
        const auto *panel = patch ? patch->row(y) : nullptr;
        const auto pixel = [&](uint32_t x) {
            const auto *p = panel && x - panel_x < panel_width ? panel + uint64_t(x - panel_x) * 4
                                                              : src + uint64_t(x) * 4;
            return bgra(p, source.desc.format) | 0xff000000U;
        };
        auto       *old = cpu_shadow_ + uint64_t(y) * width_;
        uint32_t    x1 = scan_x2, x2 = scan_x1;
        for (uint32_t x = scan_x1; x < scan_x2; ++x)
        {
            const uint32_t value = pixel(x);
            if (!cpu_shadow_valid_ || old[x] != value)
            {
                if (x1 == scan_x2) x1 = x;
                x2 = x + 1;
            }
        }
        if (x1 == scan_x2) continue;

        auto *dst = reinterpret_cast<volatile uint32_t *>(vram_ + framebuffer_offset_ + uint64_t(y) * pitch_);
        for (uint32_t x = x1; x < x2;)
        {
            uint32_t value = pixel(x);
            if (cpu_shadow_valid_ && old[x] == value)
            {
                ++x;
                continue;
            }
            const uint32_t first = x;
            do
            {
                old[x++] = value;
                if (x == x2) break;
                value = pixel(x);
            } while (!cpu_shadow_valid_ || old[x] != value);
            write_cpu_pixels(dst + first, old + first, x - first);
        }

        if (dirty_count && dirty[dirty_count - 1].y2 == y && x1 <= dirty[dirty_count - 1].x2 &&
            x2 >= dirty[dirty_count - 1].x1)
        {
            auto &rect = dirty[dirty_count - 1];
            if (x1 < rect.x1) rect.x1 = x1;
            if (x2 > rect.x2) rect.x2 = x2;
            rect.y2 = y + 1;
        }
        else if (dirty_count < kMaxDirtyRects)
            dirty[dirty_count++] = {x1, y, x2, y + 1};
        else
            dirty_overflow = true;
    }
    cpu_shadow_valid_ = true;
    if (!dirty_count && !dirty_overflow) return G2D_OK;

    __asm__ volatile("sfence" ::: "memory");
    uint32_t commands[kMaxDirtyRects * 5];
    uint32_t count = 0;
    if (dirty_overflow)
    {
        commands[count++] = 1;
        commands[count++] = 0;
        commands[count++] = 0;
        commands[count++] = width_;
        commands[count++] = height_;
    }
    else
    {
        for (uint32_t i = 0; i < dirty_count; ++i)
        {
            const auto &rect = dirty[i];
            commands[count++] = 1;
            commands[count++] = rect.x1;
            commands[count++] = rect.y1;
            commands[count++] = rect.x2 - rect.x1;
            commands[count++] = rect.y2 - rect.y1;
        }
    }
    const G2DStatus status = execute(commands, count);
    if (status != G2D_OK) cpu_shadow_valid_ = false;
    return status;
}

G2DStatus VmwareSvga::copy_primary(const G2DRect &source, uint32_t x, uint32_t y)
{
    if (!healthy_) return G2D_DEVICE_LOST;
    if (!(capabilities_ & 2)) return G2D_UNSUPPORTED;
    if (source.x < 0 || source.y < 0 || !source.width || !source.height || uint64_t(source.x) + source.width > width_ ||
        uint64_t(source.y) + source.height > height_ || uint64_t(x) + source.width > width_ ||
        uint64_t(y) + source.height > height_)
        return G2D_INVALID;
    const uint32_t command[] = {3, uint32_t(source.x), uint32_t(source.y), x, y, source.width, source.height, 1, x,
                                y, source.width,       source.height};
    return execute(command, sizeof(command) / 4);
}

G2DStatus VmwareSvga::read_primary(const G2DRect &rect, G2DSurfaceView &target)
{
    if (!healthy_ || pending_fence_) return G2D_BUSY;
    if (!target.pixels || !(target.access & G2D_ACCESS_WRITE) || !layout(target.desc) || rect.x < 0 || rect.y < 0 ||
        !rect.width || !rect.height || target.desc.width != rect.width || target.desc.height != rect.height ||
        uint64_t(rect.x) + rect.width > width_ || uint64_t(rect.y) + rect.height > height_ ||
        target.bytes < target.desc.stride_bytes * (rect.height - 1) + uint64_t(rect.width) * 4)
        return G2D_INVALID;
    for (uint32_t y = 0; y < rect.height; ++y)
        for (uint32_t x = 0; x < rect.width; ++x)
        {
            const auto    *row   = reinterpret_cast<volatile const uint32_t *>(vram_ + framebuffer_offset_ +
                                                                               uint64_t(rect.y + y) * pitch_);
            const uint32_t value = row[rect.x + x];
            auto *pixel = static_cast<uint8_t *>(target.pixels) + uint64_t(y) * target.desc.stride_bytes + x * 4;
            pixel[0]    = uint8_t(value >> (target.desc.format == G2D_RGBA8888 ? 16 : 0));
            pixel[1]    = uint8_t(value >> 8);
            pixel[2]    = uint8_t(value >> (target.desc.format == G2D_RGBA8888 ? 0 : 16));
            pixel[3]    = uint8_t(value >> 24);
        }
    return G2D_OK;
}

G2DStatus VmwareSvga::stop()
{
    if (!started_) return G2D_OK;
    const G2DStatus stopped = stop_command_queue();
    if (stopped != G2D_OK) return stopped;
    if (pending_fence_)
    {
        const uint64_t start = gpu_now_ns();
        while (poll(pending_ticket_) == G2D_PENDING)
        {
            if (gpu_now_ns() - start >= G2D_DEVICE_TIMEOUT_NS) return G2D_DEVICE_LOST;
            gpu_sleep_ns(100000);
        }
    }
    // A completed 3D fence proves that BAR staging is no longer in use. A later
    // successful destroy fence invalidates host IDs, while CPU wrapper objects remain
    // alive until the core releases them after quiesce.
    healthy_ = true;
    for (SvgaSurface *surface = surfaces_; surface; surface = surface->next)
        if (surface->id)
        {
            const uint32_t command[] = {1041, 4, surface->id};
            if (execute(command, 3) != G2D_OK) return G2D_DEVICE_LOST;
            surface->id = 0;
        }
    if (context_)
    {
        const uint32_t command[] = {1046, 4, kContext};
        if (execute(command, 3) != G2D_OK) return G2D_DEVICE_LOST;
        context_ = false;
    }
    if (wait_idle() != G2D_OK) return G2D_DEVICE_LOST;
    write(20, 0);
    write(1, 0);
    if (read(20) || (read(1) & 1)) return G2D_DEVICE_LOST;
    healthy_ = three_dimensional_ = started_ = false;
    stopped_                                 = true;
    cpu_shadow_valid_                        = false;
    fifo_.reset();
    return G2D_OK;
}
} // namespace gpu

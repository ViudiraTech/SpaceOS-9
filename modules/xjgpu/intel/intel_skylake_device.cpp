#include "intel_skylake_device.h"
#include "intel_cache.h"
#include <graphics/accel2d_damage.h>
#include <graphics/accel2d_display.h>
#include <graphics/accel2d_queue.h>
#include <graphics/perf.h>
#include <graphics/scanout_sample.h>

extern void      write_serial_fmt(const char *, ...);
extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu {
namespace {
// Skylake GT forcewake and GGTT TLB invalidation. The owner retains the forcewake
// reference through BCS shutdown; a timeout never releases live DMA mappings.
constexpr uint32_t kForcewake = 0xa188, kAck = 0x130044, kFlush = 0x101008;
constexpr uint32_t kRenderWake = 0xa278, kRenderAck = 0xd84;
constexpr uint32_t kArenaFirst = (128U * 1024 * 1024) / 4096;
constexpr uint32_t kArenaPages = (256U * 1024 * 1024) / 4096;
constexpr uint32_t kBcsRingBytes = 64U * 1024, kCompactBcsRingBytes = 32U * 1024;
// An overlapping copy emits two 10-DWord BLTs and two 5-DWord barriers.
// Keep room for the fence, alignment, wrap padding and the ring's final gap.
static_assert(30 * G2D_MAX_COMMANDS <= kCompactBcsRingBytes / 8 - 20);
static_assert(2 * (30 * G2D_MAX_COMMANDS + 6) * sizeof(uint32_t) <= kCompactBcsRingBytes - 64);
// Leave the upper graphics addresses reserved for GuC/system MMIO alone.
constexpr uint32_t kGen95GgttTop = 0xfee00000U / 4096;

void report_first_present(const char *mode, G2DStatus status, const IntelLinearSurface &output, uint32_t regions,
                          uint32_t samples)
{
    write_serial_fmt("gpu intel gen9.5: first-present mode=%s transfer=bcs status=%d "
                     "width=%u height=%u regions=%u samples=%u\n",
                     mode, int(status), output.width, output.height, regions, samples);
}

void synchronize(const void *data, uint64_t pitch, uint64_t row_bytes, uint32_t rows, bool optimized)
{
    GraphicsPerfScope performance(GFXPERF_INTEL_SYNC);
    const uint64_t bytes = intel_cache_lines(data, pitch, row_bytes, rows, [optimized](uintptr_t p) {
        if (optimized)
            __asm__ volatile("clflushopt (%0)" : : "r"(p) : "memory");
        else
            __asm__ volatile("clflush (%0)" : : "r"(p) : "memory");
    });
    // CLFLUSHOPT needs an explicit completion fence before DMA publication or
    // CPU readback. Preserve the CPU load/store barrier of the old path too.
    if (optimized) __asm__ volatile("sfence" : : : "memory");
    __asm__ volatile("mfence" : : : "memory");
    performance.finish(true, bytes);
}

bool powered(const GpuPciDevice &pci)
{
    if (!(gpu_pci_read32(&pci, 4) & (1U << 20))) return true;
    uint32_t cursor = gpu_pci_read32(&pci, 0x34) & 0xff;
    uint64_t seen   = 0;
    while (cursor)
    {
        if (cursor < 0x40 || cursor > 0xfc || (cursor & 3) || (seen & (1ULL << (cursor / 4)))) return false;
        seen                      |= 1ULL << (cursor / 4);
        const uint32_t capability  = gpu_pci_read32(&pci, cursor);
        if ((capability & 0xff) == 1) return cursor <= 0xf8 && (gpu_pci_read32(&pci, cursor + 4) & 3) == 0;
        cursor = (capability >> 8) & 0xff;
    }
    return true;
}

bool layout(const G2DSurfaceDesc &desc, uint32_t *pitch)
{
    if (!desc.width || !desc.height || desc.width > 8176 || desc.height > 32767 ||
        desc.stride_bytes < uint64_t(desc.width) * 4 || desc.stride_bytes > 32U * 1024 * 1024 / desc.height ||
        (desc.format != G2D_RGBA8888 && desc.format != G2D_BGRA8888) || desc.alpha_mode != G2D_ALPHA_STRAIGHT)
        return false;
    *pitch = (desc.width * 4 + 63) & ~63U;
    return uint64_t(*pitch) * desc.height <= 32U * 1024 * 1024;
}

bool valid_view(const G2DSurfaceView &view)
{
    G2DSurfaceView checked{};
    return g2d_surface_wrap(&checked, &view.desc, view.pixels, view.bytes, view.access) == G2D_OK;
}

bool firmware_bar_matches(const GpuPciDevice &pci, uint32_t index)
{
    const uint32_t reg = 0x10 + index * 4;
    const uint32_t low = gpu_pci_read32(&pci, reg), type = low & 7;
    if (type != 0 && type != 4) return false;
    const uint64_t high = type == 4 ? gpu_pci_read32(&pci, reg + 4) : 0;
    return (high << 32 | (low & ~15U)) == pci.bars[index].address;
}

bool firmware_fences_clear(const IntelRegisterIo &io, uint64_t address, uint64_t bytes)
{
    // CPU aperture accesses through a tiling fence can see a different pixel
    // order from a linear BLT. The end field identifies the last fenced page.
    constexpr uint32_t kFirstFence = 0x100000, kFenceCount = 32;
    for (uint32_t i = 0; i < kFenceCount; ++i)
    {
        const uint32_t reg = kFirstFence + i * 8;
        const uint32_t low = io.read(io.context, reg);
        if (low == ~0U) return false;
        if (!(low & 1U)) continue;
        const uint32_t high = io.read(io.context, reg + 4);
        if (high == ~0U || io.read(io.context, reg) != low) return false;
        const uint64_t start = low & ~4095U, end = (high & ~4095U) + 4096ULL;
        if (start >= end || (start < address + bytes && address < end)) return false;
    }
    return true;
}

bool firmware_page_present(uint64_t entry)
{
    // Only present, nonzero physical pages are eligible for writes.
    constexpr uint64_t physical_mask = ((1ULL << 39) - 1) & ~4095ULL;
    return (entry & 1) && (entry & physical_mask) && entry != ~uint64_t(0);
}
} // namespace

bool SkylakeGpu::supports(const GpuPciDevice &pci)
{
    // First production target: Skylake-U GT2 HD 520 in the user's i5-6300U.
    // Keep the admission list exact until other Gen9 SKUs have their own tests.
    return pci.vendor == 0x8086 && pci.device == 0x1916 && (pci.class_code >> 16) == 3;
}

bool SkylakeGpu::supports_surface(const G2DSurfaceDesc &desc)
{
    uint32_t pitch{};
    return layout(desc, &pitch);
}

uint32_t SkylakeGpu::read(uint32_t offset) const
{
    return io_.read(io_.context, offset);
}

void SkylakeGpu::write(uint32_t offset, uint32_t value) const
{
    io_.write(io_.context, offset, value);
}

G2DStatus SkylakeGpu::lose(G2DStatus status)
{
    fault_ = true;
    return status == G2D_TIMED_OUT ? status : G2D_DEVICE_LOST;
}

G2DStatus SkylakeGpu::wait_ack(uint32_t offset, uint32_t expected)
{
    const uint64_t began = io_.now(io_.context);
    while ((read(offset) & 1) != expected)
    {
        if (io_.now(io_.context) - began >= G2D_DEVICE_TIMEOUT_NS) return lose(G2D_TIMED_OUT);
        io_.sleep(io_.context, 100000);
    }
    return G2D_OK;
}

bool SkylakeGpu::awake() const
{
    return (read(kAck) & read(kRenderAck) & 1) != 0;
}

G2DStatus SkylakeGpu::invalidate(void *context)
{
    auto &device = *static_cast<SkylakeGpu *>(context);
    if (!device.power_ || !(device.read(kAck) & 1)) return device.lose(G2D_DEVICE_LOST);
    // PTE updates use the UC GGTT BAR alias. Publish them before invalidating
    // the GT translation cache, and complete the posted MMIO write before tails.
    __asm__ volatile("sfence" : : : "memory");
    device.write(kFlush, 1);
    device.read(kFlush);
    __asm__ volatile("mfence" : : : "memory");
    return G2D_OK;
}

G2DStatus SkylakeGpu::initialize_gen95_arena(SkylakeFirmwareRange firmware, uint32_t &ring_bytes)
{
    const uint32_t entries = firmware_table_bytes_ / sizeof(uint64_t);
    const uint32_t limit = entries < kGen95GgttTop ? entries : kGen95GgttTop;
    const uint32_t ring_limit = SkylakeBltRing::address_limit / 4096;
    const bool compact_ring = pci_.device == 0x5916 && pci_.revision == 2;
    const uint32_t min_ring_pages = (compact_ring ? kCompactBcsRingBytes : kBcsRingBytes) / 4096;
    uint32_t firmware_first = 0, firmware_end = 0;
    const auto &bar = pci_.bars[2];
    if (bar.memory && bar.address && firmware.bytes)
    {
        // Keep the entire boot aperture span, even if a firmware PTE is
        // temporarily absent. Clip the physical range to the Intel BAR.
        const uint64_t below_bar = firmware.physical < bar.address ? bar.address - firmware.physical : 0;
        const uint64_t first_byte = below_bar ? 0 : firmware.physical - bar.address;
        const uint64_t ggtt_bytes = uint64_t(limit) * 4096;
        const uint64_t aperture_bytes = bar.bytes < ggtt_bytes ? bar.bytes : ggtt_bytes;
        if (below_bar < firmware.bytes && first_byte < aperture_bytes)
        {
            const uint64_t available = aperture_bytes - first_byte;
            const uint64_t wanted = firmware.bytes - below_bar;
            const uint64_t bytes = wanted < available ? wanted : available;
            firmware_first = uint32_t(first_byte / 4096);
            firmware_end = uint32_t((first_byte + bytes + 4095) / 4096);
        }
    }
    write_serial_fmt("gpu intel gen9.5: GGTT bounds limit_page=%x gop_first_page=%x gop_pages=%u\n",
                     limit, firmware_first, firmware_end - firmware_first);
    if (firmware_end > firmware_first)
    {
        uint32_t present = 0;
        for (uint32_t page = firmware_first; page < firmware_end; ++page)
            if (firmware_page_present(firmware_table_[page])) ++present;
        write_serial_fmt("gpu intel gen9.5: GGTT GOP pages_present=%u last_page=%x first_pte=%016llx last_pte=%016llx\n",
                         present, firmware_end - 1, static_cast<unsigned long long>(firmware_table_[firmware_first]),
                         static_cast<unsigned long long>(firmware_table_[firmware_end - 1]));
    }
    const auto claim = [&](uint32_t first, uint32_t pages) {
        if (first > ring_limit - min_ring_pages || pages <= min_ring_pages) return G2D_NO_MEMORY;
        constexpr uint32_t normal_ring_pages = kBcsRingBytes / 4096;
        // Include the ring guard and the guarded status, source, destination
        // and two scratch pages needed by the two-format BCS self-test.
        constexpr uint32_t normal_test_pages = normal_ring_pages + 1 + 5 * 2;
        if (compact_ring && (pages < normal_test_pages || first > ring_limit - normal_ring_pages))
            ring_bytes = kCompactBcsRingBytes;
        const auto status = arena_.initialize(IntelGeneration::Skylake, firmware_table_, firmware_table_bytes_,
                                              first, pages, invalidate, this, true);
        write_serial_fmt("gpu intel gen9.5: GGTT workspace first_page=%x pages=%u status=%d "
                         "ring_bytes=%u ring_limit_page=%x\n",
                         first, pages, int(status), ring_bytes, ring_limit);
        return status;
    };
    if (firmware_end <= kArenaFirst || firmware_first >= kArenaFirst + kArenaPages)
    {
        const auto status = claim(kArenaFirst, kArenaPages);
        if (status != G2D_BUSY) return status;
    }

    struct Hole
    {
        uint32_t first{}, pages{};
    };
    const auto largest_hole = [&](uint32_t begin, uint32_t end) {
        Hole hole{};
        uint32_t run = 0;
        for (uint32_t page = begin; page < end; ++page)
        {
            // The ring is the arena's first allocation. The rest of the
            // workspace can extend past the ring's address limit.
            if (!run && page > ring_limit - min_ring_pages) break;
            if ((page >= firmware_first && page < firmware_end) || (firmware_table_[page] & 1))
            {
                run = 0;
                continue;
            }
            if (++run <= hole.pages) continue;
            hole = {page + 1 - run, run};
            if (run == kArenaPages) break;
        }
        return hole;
    };

    auto hole = largest_hole(kArenaFirst, limit);
    if (hole.pages < kArenaPages)
    {
        // A firmware-populated upper GGTT can leave holes too small for RCS.
        // Include lower pages and enough of the upper range to count a hole
        // that crosses the preferred start. Keep page zero reserved.
        const uint32_t lower_end = kArenaFirst + kArenaPages - 1;
        const auto lower = largest_hole(1, limit < lower_end ? limit : lower_end);
        const bool use_lower = lower.pages > hole.pages &&
            firmware_fences_clear(io_, uint64_t(lower.first) * 4096, uint64_t(lower.pages) * 4096);
        write_serial_fmt("gpu intel gen9.5: GGTT holes upper_first=%x upper_pages=%u lower_first=%x "
                         "lower_pages=%u use_lower=%u\n",
                         hole.first, hole.pages, lower.first, lower.pages, unsigned(use_lower));
        if (compact_ring && hole.pages <= 64 && lower.pages <= 64)
        {
            // Sample the fragment edges and the GOP tail before assigning any
            // private PTEs. A present alias remains occupied.
            const auto sample = [&](const char *name, uint32_t page) {
                if (page >= limit) return;
                const uint64_t first = firmware_table_[page];
                const uint32_t pages = limit - page < 64 ? limit - page : 64;
                uint32_t present = 0, same = 0;
                for (uint32_t n = 0; n < pages; ++n)
                {
                    const uint64_t entry = firmware_table_[page + n];
                    present += unsigned(entry & 1U);
                    same += entry == first;
                }
                write_serial_fmt("gpu intel gen9.5: GGTT sample=%s page=%x pages=%u present=%u same=%u "
                                 "first=%016llx next=%016llx last=%016llx\n",
                                 name, page, pages, present, same, static_cast<unsigned long long>(first),
                                 static_cast<unsigned long long>(firmware_table_[page + (pages > 1)]),
                                 static_cast<unsigned long long>(firmware_table_[page + pages - 1]));
            };
            if (firmware_end) sample("gop-tail", firmware_end - 1);
            if (lower.pages) sample("lower-edge", lower.first - 1);
            if (hole.pages) sample("upper-edge", hole.first - 1);
            if (bar.bytes / 4096 < limit && bar.bytes >= 4096)
                sample("aperture-edge", uint32_t(bar.bytes / 4096) - 1);
        }
        if (use_lower) hole = lower;
    }
    return hole.pages ? claim(hole.first, hole.pages) : G2D_NO_MEMORY;
}

G2DStatus SkylakeGpu::start(const GpuPciDevice &pci, const IntelRegisterIo *transport, bool gen95,
                           SkylakeFirmwareRange firmware)
{
    if (acquired_) return G2D_BUSY;
    const bool supported = gen95 ? intel_gen95(pci) != IntelGen95::None : supports(pci);
    if (!supported) return G2D_UNSUPPORTED;
    if (!gpu_boot_display_ready()) return G2D_BUSY;
    if (!pci.cookie || !pci.bars[0].memory || pci.bars[0].bytes < 16U * 1024 * 1024 ||
        (pci.bars[0].address & ((16U * 1024 * 1024) - 1)) ||
        gpu_pci_read32(&pci, 0) != (uint32_t(pci.device) << 16 | 0x8086) || !powered(pci))
        return G2D_INVALID;
    if (transport && (!transport->read || !transport->write || !transport->now || !transport->sleep))
        return G2D_INVALID;
    const uint32_t command = gpu_pci_read32(&pci, 4) & 0xffff;
    if (!(command & 2)) return G2D_UNSUPPORTED;
    // SKL GGC mirror: [7:6] encodes 2/4/8 MiB of GGTT PTEs. [15:8]
    // selects stolen framebuffer memory and must not size the GGTT mapping.
    const uint32_t ggms = (gpu_pci_read32(&pci, 0x50) >> 6) & 3;
    if (!ggms) return G2D_UNSUPPORTED;
    const uint32_t table_bytes = (1U << ggms) * 1024 * 1024;
    const auto step = [](const char *name, G2DStatus status) {
        write_serial_fmt("gpu skylake: start step=%s status=%d\n", name, int(status));
        return status;
    };
    write_serial_fmt("gpu skylake: PCI command=%x ggms=%u BAR0=%llx bytes=%llu\n",
                     command, ggms, pci.bars[0].address, pci.bars[0].bytes);
    void          *registers{}, *table{};
    G2DStatus      result = step("register-map", gpu_mmio_map(&pci, 0, 0, 2U * 1024 * 1024, &registers));
    if (result != G2D_OK) return result;
    // SKL BAR0 reserves [2, 8) MiB. Its 64-bit GGTT alias starts at 8 MiB.
    result = step("ggtt-map", gpu_mmio_map(&pci, 0, 8U * 1024 * 1024, table_bytes, &table));
    if (result != G2D_OK) return result;

    pci_         = pci;
    gen95_       = gen95;
    gen95_render_ = {};
    output_verified_ = false;
    pci_command_ = uint16_t(command);
    mmio_        = static_cast<volatile uint32_t *>(registers);
    io_          = transport
                       ? *transport
                       : IntelRegisterIo{
                    this, [](void *p, uint32_t offset) { return static_cast<SkylakeGpu *>(p)->mmio_[offset / 4]; },
                    [](void *p, uint32_t offset, uint32_t value) {
                        static_cast<SkylakeGpu *>(p)->mmio_[offset / 4] = value;
                    },
                    [](void *) { return gpu_now_ns(); }, [](void *, uint64_t ns) { gpu_sleep_ns(ns); }};
    if ((read(kForcewake) | read(kAck) | read(kRenderWake) | read(kRenderAck)) & 1) return G2D_BUSY;
    acquired_ = power_ = true;
    running_ = fault_          = false;
    firmware_output_preserved_ = false;
    firmware_output_restored_  = false;
    firmware_frame_saved_      = false;
    firmware_table_            = static_cast<volatile uint64_t *>(table);
    firmware_table_bytes_      = table_bytes;
    present_sequence_          = 0;
    scanout_damage_[0] = scanout_damage_[1] = {};
    flushopt_                  = intel_cpu_flushopt();
    write_serial_fmt("gpu skylake: cache-line=64 writeback=%s\n", flushopt_ ? "clflushopt" : "clflush");
    pending_                   = {};
    render_enabled_ = pending_render_ = false;
    write(kForcewake, 0x00010001);
    result = wait_ack(kAck, 1);
    if (result != G2D_OK) return result;
    // RCS admission/snapshot reads are in the Render domain (SKL PRM Vol. 13).
    // Keep a separate acknowledged reference; GTI/Blit forcewake is not enough.
    render_power_ = true;
    write(kRenderWake, 0x00010001);
    result = wait_ack(kRenderAck, 1);
    if (result != G2D_OK) return result;
    if (gen95_) log_gen95_boot_display(io_);

    // Execlist mode belongs to the boot/firmware owner. Reject it rather than
    // switching scheduling models or fabricating a Gen9 context image.
    constexpr uint32_t kGfxMode = 0x2229c;
    if (read(kGfxMode) & ((1U << 15) | (1U << 9))) return G2D_BUSY;
    if (read(0x2203c) & 1) return G2D_BUSY;
    uint32_t ring_bytes = kBcsRingBytes;
    result = step("ggtt-arena", gen95_ ? initialize_gen95_arena(firmware, ring_bytes)
                                     : arena_.initialize(IntelGeneration::Skylake, table, firmware_table_bytes_,
                                                         kArenaFirst, kArenaPages, invalidate, this));
    if (result != G2D_OK) return result;
    gpu_pci_write32(&pci_, 4, command | 4);
    if ((gpu_pci_read32(&pci_, 4) & 7) != ((command | 4) & 7)) return lose(G2D_DEVICE_LOST);
    result = step("ring-memory", arena_.allocate(ring_bytes, &commands_));
    if (result == G2D_OK) result = step("status-memory", arena_.allocate(4096, &status_));
    if (result == G2D_OK) result = step("bcs-ring", ring_.start(io_, *commands_, *status_));
    if (result == G2D_OK) running_ = true;
    return result;
}

bool SkylakeGpu::owns(const IntelSurface *surface) const
{
    for (auto *p = surfaces_; p; p = p->next)
        if (p == surface) return true;
    return false;
}

G2DStatus SkylakeGpu::create(const G2DSurfaceDesc &desc, IntelSurface **surface)
{
    if (!surface) return G2D_INVALID;
    *surface = nullptr;
    if (!healthy()) return G2D_DEVICE_LOST;
    uint32_t pitch{};
    if (!layout(desc, &pitch)) return G2D_UNSUPPORTED;
    auto *p = static_cast<IntelSurface *>(malloc(sizeof(IntelSurface)));
    if (!p) return G2D_NO_MEMORY;
    *p               = {};
    G2DStatus result = arena_.allocate(pitch * desc.height, &p->allocation);
    if (result != G2D_OK)
    {
        free(p);
        return result;
    }
    // DMA allocation zeroes through the CPU mapping. Publish those cache
    // lines before any GPU write, even when a full overwrite needs no upload.
    const auto &memory = p->allocation->memory;
    synchronize(memory.data, memory.bytes, memory.bytes, 1, flushopt_);
    p->desc   = desc;
    p->linear = {p->allocation->address, p->allocation->memory.bytes, desc.width, desc.height, pitch, desc.format};
    p->next   = surfaces_;
    surfaces_ = p;
    *surface  = p;
    return G2D_OK;
}

G2DStatus SkylakeGpu::idle()
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!awake()) return lose(G2D_DEVICE_LOST);
    return pending_.sequence ? wait(pending_) : G2D_OK;
}

G2DStatus SkylakeGpu::release(IntelSurface *surface)
{
    if (!surface) return G2D_OK;
    if (!owns(surface)) return G2D_INVALID;
    G2DStatus result = idle();
    if (result != G2D_OK) return result;
    result = arena_.release(surface->allocation);
    if (result != G2D_OK) return result;
    IntelSurface **p = &surfaces_;
    while (*p != surface)
        p = &(*p)->next;
    *p = surface->next;
    free(surface);
    return G2D_OK;
}

G2DStatus SkylakeGpu::upload(IntelSurface *surface, const G2DSurfaceView &source)
{
    return upload_region(surface, source, {0, 0, source.desc.width, source.desc.height});
}

G2DStatus SkylakeGpu::upload_region(IntelSurface *surface, const G2DSurfaceView &source, const G2DRect &rect)
{
    return upload_regions(surface, source, &rect, 1);
}

G2DStatus SkylakeGpu::upload_regions(IntelSurface *surface, const G2DSurfaceView &source, const G2DRect *regions,
                                     uint32_t count)
{
    GraphicsPerfScope performance(GFXPERF_INTEL_UPLOAD);
    if (!owns(surface) || !regions || !count || count > G2D_UPLOAD_MAX_REGIONS ||
        !valid_view(source) || !(source.access & G2D_ACCESS_READ) ||
        source.desc.width != surface->desc.width || source.desc.height != surface->desc.height ||
        source.desc.format != surface->desc.format || source.desc.alpha_mode != surface->desc.alpha_mode)
        return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!g2d_damage_valid(regions[i], source.desc)) return G2D_INVALID;
    const G2DStatus result = idle();
    if (result != G2D_OK) return result;

    uint64_t bytes = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        const uint64_t row_bytes = uint64_t(rect.width) * 4;
        auto *out = static_cast<uint8_t *>(surface->allocation->memory.data) +
                    uint64_t(rect.y) * surface->linear.pitch + uint64_t(rect.x) * 4;
        const auto *in = static_cast<const uint8_t *>(source.pixels) +
                         uint64_t(rect.y) * source.desc.stride_bytes + uint64_t(rect.x) * 4;
        // Invalidate edge lines that may contain GPU pixels outside the region.
        // A full overwrite needs only the final writeback.
        if (rect.width != source.desc.width || rect.height != source.desc.height)
            synchronize(out, surface->linear.pitch, row_bytes, rect.height, flushopt_);
        for (uint32_t y = 0; y < rect.height; ++y)
            memcpy(out + uint64_t(y) * surface->linear.pitch, in + uint64_t(y) * source.desc.stride_bytes, row_bytes);
        synchronize(out, surface->linear.pitch, row_bytes, rect.height, flushopt_);
        bytes += row_bytes * rect.height;
    }
    performance.finish(true, bytes);
    return G2D_OK;
}

G2DStatus SkylakeGpu::download(IntelSurface *surface, const G2DRect &rect, G2DSurfaceView &target)
{
    GraphicsPerfScope performance(GFXPERF_INTEL_DOWNLOAD);
    if (!owns(surface) || !valid_view(target) || !(target.access & G2D_ACCESS_WRITE) ||
        target.desc.width != rect.width || target.desc.height != rect.height ||
        target.desc.format != surface->desc.format || target.desc.alpha_mode != surface->desc.alpha_mode ||
        !g2d_damage_valid(rect, surface->desc))
        return G2D_INVALID;
    G2DStatus result = idle();
    if (result != G2D_OK) return result;
    auto *out = static_cast<uint8_t *>(target.pixels);
    auto *in  = static_cast<const uint8_t *>(surface->allocation->memory.data) +
                uint64_t(rect.y) * surface->linear.pitch + uint64_t(rect.x) * 4;
    synchronize(in, surface->linear.pitch, uint64_t(rect.width) * 4, rect.height, flushopt_);
    for (uint32_t y = 0; y < rect.height; ++y)
        memcpy(out + uint64_t(y) * target.desc.stride_bytes,
               in + uint64_t(y) * surface->linear.pitch,
               uint64_t(rect.width) * 4);
    performance.finish(true, uint64_t(rect.width) * rect.height * 4);
    return G2D_OK;
}

G2DStatus SkylakeGpu::submit(const uint32_t *words, uint32_t count, G2DDriverFence ticket)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!awake()) return lose(G2D_DEVICE_LOST);
    if (pending_.sequence) return G2D_BUSY;
    G2DStatus result = ring_.submit(words, count, ticket);
    if (result == G2D_OK || result == G2D_PENDING)
    {
        pending_        = ticket;
        pending_render_ = false;
        return G2D_PENDING;
    }
    if (result == G2D_TIMED_OUT || result == G2D_DEVICE_LOST) return lose(result);
    return result;
}

G2DStatus SkylakeGpu::enable_render()
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (render_enabled_) return G2D_OK;
    if (pending_.sequence || display_.configured()) return G2D_BUSY;
    if (!awake()) return lose(G2D_DEVICE_LOST);
    // Never cancel enabled firmware work, pending Execlists, PPGTT or a reset
    // owned by somebody else. Direct->Execlists is performed by the independent
    // RCS owner only after the required ready/Render-reset acknowledgement.
    const uint32_t control = read(0x203c), mode = read(0x229c), execlist = read(0x2234);
    const uint32_t reset = read(0x20d0), gdrst = read(0x941c);
    write_serial_fmt("gpu skylake: RCS admission control=%x mode=%x execlist=%x reset=%x gdrst=%x\n", control, mode,
                     execlist, reset, gdrst);
    if ((control & 1) || (mode & (1U << 9)) || (execlist & 0xc01c) || (reset & 3) || (gdrst & 0x3ff))
        return G2D_UNSUPPORTED;
    if (gen95_)
    {
        const uint32_t fuse = read(kGen95Fuse);
        uint32_t disable[3]{};
        if (fuse != ~0U)
            for (uint32_t slice = 0; slice < 3; ++slice)
                if (fuse & (1U << (25 + slice))) disable[slice] = read(kGen95EuDisable + slice * 4);
        gen95_render_ = intel_gen95_render(pci_, fuse, disable);
        write_serial_fmt("gpu intel gen9.5: render topology pci=%04x rev=%02x fuse=%08x threads=%u rpcs=%08x "
                         "eu_disable=%08x/%08x/%08x kaby_tlb_wa=%u early_credit_wa=%u\n",
                         pci_.device, pci_.revision, fuse, gen95_render_.threads, gen95_render_.rpcs,
                         disable[0], disable[1], disable[2], unsigned(gen95_render_.kaby_lake),
                         unsigned(gen95_render_.early_kaby_lake));
        if (!gen95_render_.threads) return G2D_UNSUPPORTED;
    }
    G2DStatus result = render_commands_ ? G2D_OK : arena_.allocate(256 * 1024, &render_commands_);
    if (result == G2D_OK && !render_context_) result = arena_.allocate(20 * 4096, &render_context_);
    if (result == G2D_OK && !render_status_) result = arena_.allocate(4096, &render_status_);
    if (gen95_ && result == G2D_NO_MEMORY)
    {
        // Execlists has not received these addresses. Reclaim the partial
        // allocation and admit the independently tested BCS owner.
        const auto released = disable_render();
        write_serial_fmt("gpu intel gen9.5: RCS workspace allocation status=%d release=%d\n",
                         int(result), int(released));
        return released == G2D_OK ? G2D_UNSUPPORTED : released;
    }
    if (result != G2D_OK) return result; // Partial allocations are retained for a safe retry or stop.
    result = render_.start(io_, *render_commands_, *render_context_, *render_status_, gen95_ ? &gen95_render_ : nullptr);
    if (result != G2D_OK) return lose(result);
    render_enabled_ = true;
    return G2D_OK;
}

G2DStatus SkylakeGpu::disable_render()
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!awake()) return lose(G2D_DEVICE_LOST);
    if (pending_.sequence) return G2D_BUSY;
    if (!render_enabled_ && !gen95_) return G2D_OK;
    if (render_enabled_)
    {
        const G2DStatus stopped = render_.stop();
        if (stopped != G2D_OK) return lose(stopped);
        render_enabled_ = pending_render_ = false;
    }
    // RCS memory is safe to reclaim after the renderer retires or when its
    // context was never published. BCS and firmware mappings remain live.
    IntelGttAllocation **allocations[]{&compute_, &render_status_, &render_context_, &render_commands_};
    for (auto **allocation : allocations)
    {
        if (!*allocation) continue;
        const G2DStatus released = arena_.release(*allocation);
        if (released != G2D_OK) return lose(released);
        *allocation = nullptr;
    }
    return G2D_OK;
}

G2DStatus SkylakeGpu::prepare_compute(uint32_t pages, IntelComputeStorage *storage)
{
    if (!storage || !pages || pages > G2D_MAX_COMMANDS * 2) return G2D_INVALID;
    *storage = {};
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!render_enabled_) return G2D_UNSUPPORTED;
    if (pending_.sequence) return G2D_BUSY;
    if (!awake()) return lose(G2D_DEVICE_LOST);
    if (!compute_ || compute_->pages < pages)
    {
        IntelGttAllocation *replacement{};
        G2DStatus           result = arena_.allocate(pages * 4096, &replacement);
        if (result != G2D_OK) return result;
        result = arena_.release(compute_);
        if (result != G2D_OK) return lose(result);
        compute_ = replacement;
    }
    *storage = {compute_->address, uint64_t(compute_->pages) * 4096, compute_->memory.data};
    return G2D_OK;
}

G2DStatus SkylakeGpu::submit_render(const uint32_t *words, uint32_t count, G2DDriverFence ticket,
                                   uint64_t compute_address, uint32_t compute_pages)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    if (!render_enabled_) return G2D_UNSUPPORTED;
    if (!awake()) return lose(G2D_DEVICE_LOST);
    if (pending_.sequence) return G2D_BUSY;
    if (bool(count) != bool(compute_pages) || (!compute_pages && compute_address)) return G2D_INVALID;
    if (compute_pages)
    {
        if (!compute_ || (compute_address & 4095) || compute_address < compute_->address) return G2D_INVALID;
        const uint64_t offset = compute_address - compute_->address;
        const uint64_t bytes  = uint64_t(compute_pages) * 4096;
        const uint64_t limit  = uint64_t(compute_->pages) * 4096;
        if (offset >= limit || bytes > limit - offset) return G2D_INVALID;
        synchronize(static_cast<const uint8_t *>(compute_->memory.data) + offset, bytes, bytes, 1, flushopt_);
    }
    const G2DStatus result = render_.submit(words, count, ticket);
    if (result == G2D_OK || result == G2D_PENDING)
    {
        pending_        = ticket;
        pending_render_ = true;
        return G2D_PENDING;
    }
    return result == G2D_TIMED_OUT || result == G2D_DEVICE_LOST ? lose(result) : result;
}

G2DStatus SkylakeGpu::poll(G2DDriverFence ticket)
{
    if (!healthy() || !awake()) return lose(G2D_DEVICE_LOST);
    G2DStatus result = pending_render_ ? render_.poll(ticket) : ring_.poll(ticket);
    if (result == G2D_OK && ticket.device_generation == pending_.device_generation &&
        ticket.sequence == pending_.sequence)
        pending_ = {};
    if (result == G2D_TIMED_OUT || result == G2D_DEVICE_LOST) return lose(result);
    return result;
}

G2DStatus SkylakeGpu::wait(G2DDriverFence ticket)
{
    // Small BCS copies commonly complete before a scheduler tick. Give them a
    // bounded observation window before sleeping, without extending any device
    // deadline or turning a stuck clock/device into an unbounded busy wait.
    const uint64_t began = io_.now(io_.context);
    uint32_t probes = 0;
    G2DStatus result;
    while ((result = poll(ticket)) == G2D_PENDING)
    {
        const uint64_t now = io_.now(io_.context);
        if (probes < 32 && now >= began && now - began < 200000)
        {
            ++probes;
            __asm__ volatile("pause" : : : "memory");
        }
        else
            io_.sleep(io_.context, 100000);
    }
    return result;
}

G2DStatus SkylakeGpu::stop()
{
    if (!acquired_) return G2D_OK;
    if (commands_ && !awake()) return lose(G2D_DEVICE_LOST);
    if (pending_.sequence && healthy())
    {
        const G2DStatus result = wait(pending_);
        if (result != G2D_OK) return result;
    }
    // Withdraw the worker's cursor leases and retire display fetches before any
    // arena teardown, independently of RCS/BCS completion or primary flips.
    const G2DStatus cursor_stopped = display_.stop_cursor();
    if (cursor_stopped != G2D_OK) return cursor_stopped;
    bool display_frame_saved = !display_.has_private_front() || firmware_frame_saved_;
    if (display_.configured() && display_.has_private_front() && !firmware_frame_saved_ && healthy() &&
        display_.validate() == G2D_OK &&
        present_sequence_ != ~uint64_t(0))
    {
        uint32_t        words[16]{};
        IntelBltEncoder encoder(IntelGeneration::Skylake, words, 16);
        const auto     &target = display_.target();
        const auto     &source = display_.active_scanout();
        G2DStatus       copy_status = encoder.copy(target, 0, 0, source, {0, 0, target.width, target.height});
        if (copy_status == G2D_OK) copy_status = encoder.finish(false);
        const G2DDriverFence ticket{~uint64_t(93), ++present_sequence_};
        if (copy_status == G2D_OK) copy_status = submit(words, encoder.count(), ticket);
        if (copy_status == G2D_OK || copy_status == G2D_PENDING) copy_status = wait(ticket);
        display_frame_saved = copy_status == G2D_OK;
        if (display_frame_saved) firmware_frame_saved_ = true;
    }
    G2DStatus result           = render_.stop();
    if (result == G2D_OK) result = ring_.stop();
    if (result != G2D_OK)
    {
        firmware_output_preserved_ = false;
        return result;
    }
    running_ = false;
    if (display_.configured() && display_.needs_firmware_restore())
    {
        result = display_.restore_firmware();
        if (result != G2D_OK) return result; // Display DMA still owns the scanout pages.
    }
    bool firmware_restored = !display_.configured() || display_.validate() == G2D_OK;
    if (firmware_copy_configured())
    {
        // A failed forcewake release can retry after GGTT teardown. Retain
        // the last firmware check until the entire stop has completed.
        firmware_restored =
            firmware_table_ ? firmware_aperture_current(firmware_copy_.address, firmware_copy_.bytes) &&
                                  firmware_pages_match(0, firmware_copy_.bytes - 1)
                            : firmware_output_preserved_;
    }
    firmware_output_preserved_ = display_frame_saved && firmware_restored;
    result   = arena_.close_after_stop();
    if (result != G2D_OK) return result;
    display_.close_after_stop();
    firmware_table_       = nullptr;
    firmware_table_bytes_ = 0;
    commands_ = status_ = nullptr;
    render_commands_ = render_context_ = render_status_ = compute_ = nullptr;
    render_enabled_ = pending_render_ = false;
    while (surfaces_)
    {
        auto *p   = surfaces_;
        surfaces_ = p->next;
        free(p);
    }
    if (render_power_)
    {
        write(kRenderWake, 0x00010000);
        result = wait_ack(kRenderAck, 0);
        if (result != G2D_OK) return result;
        render_power_ = false;
    }
    if (power_)
    {
        write(kForcewake, 0x00010000);
        result = wait_ack(kAck, 0);
        if (result != G2D_OK) return result;
        power_ = false;
    }
    gpu_pci_write32(&pci_, 4, pci_command_);
    acquired_ = fault_ = false;
    pending_           = {};
    firmware_output_restored_ = firmware_restored;
    if (firmware_copy_configured()) clear_firmware_copy();
    if (gen95_)
        write_serial_fmt("gpu intel gen9.5: retired firmware_restored=%u frame_preserved=%u\n",
                         unsigned(firmware_output_restored_), unsigned(firmware_output_preserved_));
    return G2D_OK;
}

G2DStatus SkylakeGpu::configure_display(const G2DSurfaceDesc &desc, uint64_t aperture_physical)
{
    if (!healthy()) return G2D_DEVICE_LOST;
    G2DStatus result = idle();
    if (result != G2D_OK) return result;
    result = display_.configure(pci_, io_, firmware_table_, firmware_table_bytes_, arena_,
                                desc, aperture_physical, render_enabled_, gen95_);
    if (result == G2D_DEVICE_LOST || result == G2D_TIMED_OUT) return lose(result);
    if (result == G2D_OK)
        for (auto &damage : scanout_damage_)
        {
            damage = {};
            damage.add({0, 0, desc.width, desc.height});
        }
    return result;
}

bool SkylakeGpu::firmware_aperture_current(uint64_t address, uint64_t bytes) const
{
    const uint32_t command = gpu_pci_read32(&pci_, 4);
    return command != ~0U && (command & 6) == 6 && firmware_bar_matches(pci_, 2) &&
           firmware_fences_clear(io_, address, bytes);
}

bool SkylakeGpu::firmware_copy_linear() const
{
    // Keep firmware self-refresh/compression policy and gate the reads on
    // the same display power conditions used for private scanout admission.
    const uint32_t power = read(0x45400);
    if (power == ~0U || !(power & (1U << 28)) || (read(0x45504) & 3U)) return false;
    if ((read(0x43208) & (1U << 31)) || (read(0x6f800) & (3U << 30)) || (read(0x6f840) & (7U << 29)))
        return false;
    const auto psr2_clear = [&](uint32_t offset, uint32_t mask) {
        const uint32_t value = read(offset);
        if (!(value & mask)) return true;
        write_serial_fmt("gpu intel gen9.5: GOP copy rejected reason=psr2 reg=%x value=%08x mask=%08x\n",
                         offset, value, mask);
        return false;
    };
    if (!psr2_clear(0x6f900, 1U << 31) || !psr2_clear(0x6f940, 15U << 28)) return false;
    if (power & (1U << 30))
        for (uint32_t srd = 0x60800; srd <= 0x62800; srd += 0x1000)
            if ((read(srd) & (3U << 30)) || (read(srd + 0x40) & (7U << 29))) return false;
    return true;
}

void SkylakeGpu::capture_firmware_binding(SkylakeFirmwareBinding &binding, const G2DSurfaceDesc &desc,
                                          uint64_t aperture_physical, const IntelRegisterIo *transport) const
{
    const auto &bar = pci_.bars[2];
    if (!gen95_ || binding.captured() || !firmware_table_ || !supports_surface(desc) ||
        !bar.memory || !bar.address || aperture_physical < bar.address ||
        !firmware_bar_matches(pci_, 0))
        return;
    const uint64_t address = aperture_physical - bar.address, bytes = desc.stride_bytes * desc.height;
    const uint64_t ggtt_bytes = uint64_t(firmware_table_bytes_ / 8) * 4096;
    if (address >= bar.bytes || bytes > bar.bytes - address || address >= ggtt_bytes ||
        bytes > ggtt_bytes - address || arena_.overlaps(address, bytes) ||
        !firmware_aperture_current(address, bytes) || !firmware_copy_linear())
        return;

    const uint32_t first = uint32_t(address / 4096);
    const uint32_t pages = uint32_t(((address & 4095) + bytes + 4095) / 4096);
    for (uint32_t i = 0; i < pages; ++i)
    {
        const uint64_t entry = firmware_table_[first + i];
        if (!firmware_page_present(entry)) return;
        binding.entries_[i] = entry;
    }
    binding.desc_ = desc;
    binding.address_ = address;
    binding.bytes_ = bytes;
    // Keep the original read alias, independently of the owner's mutable io_
    // and mmio_ fields while a warm preparation runs on another worker.
    if (transport) binding.registers_ = *transport;
    else
    {
        binding.registers_.context = const_cast<uint32_t *>(mmio_);
        binding.registers_.read = [](void *mapping, uint32_t offset) {
            return static_cast<volatile uint32_t *>(mapping)[offset / 4];
        };
    }
    binding.table_ = firmware_table_;
}

bool SkylakeFirmwareBinding::current(const GpuPciDevice &pci, const G2DRect *damage) const
{
    if (!captured()) return true;
    const uint32_t command = gpu_pci_read32(&pci, 4);
    // The CPU needs memory decode only. Stop restores the firmware's PCI
    // command word, which may have bus mastering disabled.
    if (command == ~0U || !(command & 2) ||
        gpu_pci_read32(&pci, 0) != (uint32_t(pci.device) << 16 | pci.vendor) || !powered(pci) ||
        !firmware_bar_matches(pci, 0) || !firmware_bar_matches(pci, 2) ||
        !firmware_fences_clear(registers_, address_, bytes_))
        return false;

    uint64_t first_byte = 0, last_byte = bytes_ - 1;
    if (damage)
    {
        if (!g2d_damage_valid(*damage, desc_)) return false;
        first_byte = uint64_t(damage->y) * desc_.stride_bytes + uint64_t(damage->x) * 4;
        last_byte = first_byte + uint64_t(damage->height - 1) * desc_.stride_bytes + damage->width * 4 - 1;
    }
    const uint32_t first = uint32_t(address_ / 4096), bias = uint32_t(address_ & 4095);
    const uint32_t last = uint32_t((bias + last_byte) / 4096);
    for (uint32_t i = uint32_t((bias + first_byte) / 4096); i <= last; ++i)
        if (table_[first + i] != entries_[i]) return false;
    return true;
}

G2DStatus SkylakeGpu::configure_firmware_copy(const G2DSurfaceDesc &desc, uint64_t aperture_physical)
{
    if (!gen95_ || !render_enabled_ || display_.configured()) return G2D_UNSUPPORTED;
    if (firmware_copy_configured()) return G2D_BUSY;
    const auto idle_status = idle();
    if (idle_status != G2D_OK) return idle_status;
    const auto &bar = pci_.bars[2];
    if (!supports_surface(desc) || desc.stride_bytes > 32767 || (desc.stride_bytes & 3) || !bar.memory ||
        !bar.address || aperture_physical < bar.address)
        return G2D_UNSUPPORTED;
    const uint64_t address = aperture_physical - bar.address;
    const uint64_t bytes = desc.stride_bytes * desc.height;
    const uint64_t ggtt_bytes = uint64_t(firmware_table_bytes_ / 8) * 4096;
    // Linear BCS uses the first pixel's address with cache-line alignment.
    // The matching firmware PTEs can start earlier, at the enclosing page.
    if ((address & 63) || address >= bar.bytes || bytes > bar.bytes - address || address >= ggtt_bytes ||
        bytes > ggtt_bytes - address || arena_.overlaps(address, bytes) ||
        !firmware_aperture_current(address, bytes) || !firmware_copy_linear())
        return G2D_UNSUPPORTED;

    const uint32_t first = uint32_t(address / 4096);
    const uint32_t pages = uint32_t(((address & 4095) + bytes + 4095) / 4096);
    auto *entries = static_cast<uint64_t *>(malloc(uint64_t(pages) * sizeof(uint64_t)));
    if (!entries) return G2D_NO_MEMORY;
    // Snapshot the firmware PTEs without allocating or remapping GGTT pages.
    for (uint32_t i = 0; i < pages; ++i)
    {
        const uint64_t entry = firmware_table_[first + i];
        if (!firmware_page_present(entry))
        {
            write_serial_fmt("gpu intel gen9.5: GOP copy rejected reason=ggtt-entry page=%x entry=%016llx\n",
                             first + i, static_cast<unsigned long long>(entry));
            free(entries);
            return G2D_UNSUPPORTED;
        }
        entries[i] = entry;
    }
    firmware_copy_ = {address, bytes, desc.width, desc.height, uint32_t(desc.stride_bytes), desc.format};
    firmware_copy_entries_ = entries;
    write_serial_fmt("gpu intel gen9.5: GOP copy mapping first_page=%x pages=%u byte_offset=%u\n",
                     first, pages, uint32_t(address & 4095));
    return G2D_OK;
}

void SkylakeGpu::clear_firmware_copy()
{
    free(firmware_copy_entries_);
    firmware_copy_entries_ = nullptr;
    firmware_copy_ = {};
    output_verified_ = false;
}

bool SkylakeGpu::firmware_pages_match(uint64_t first_byte, uint64_t last_byte) const
{
    const uint64_t page_offset = firmware_copy_.address & 4095;
    const uint32_t first_entry = uint32_t(firmware_copy_.address / 4096);
    const uint32_t last_page = uint32_t((page_offset + last_byte) / 4096);
    for (uint32_t i = uint32_t((page_offset + first_byte) / 4096); i <= last_page; ++i)
    {
        const uint64_t entry = firmware_table_[first_entry + i];
        if (entry == firmware_copy_entries_[i]) continue;
        write_serial_fmt("gpu intel gen9.5: GOP copy rejected reason=ggtt-changed page=%x entry=%016llx "
                         "expected=%016llx\n",
                         first_entry + i, static_cast<unsigned long long>(entry),
                         static_cast<unsigned long long>(firmware_copy_entries_[i]));
        return false;
    }
    return true;
}

uint32_t SkylakeGpu::verify_scanout_copy(const IntelSurface &surface, const void *output, uint32_t pitch,
                                        bool output_cached, const G2DRect *regions, uint32_t count) const
{
    const auto *source = static_cast<const uint8_t *>(surface.allocation->memory.data);
    const auto *target = static_cast<const uint8_t *>(output);
    return scanout_samples(regions, count, [&](const G2DRect &row) {
        const auto *from = source + uint64_t(row.y) * surface.linear.pitch + uint64_t(row.x) * 4;
        const auto *to   = target + uint64_t(row.y) * pitch + uint64_t(row.x) * 4;
        // The source and private back buffer are cacheable system pages. The
        // firmware aperture already uses the boot mapping's MMIO attributes.
        synchronize(from, surface.linear.pitch, row.width * 4, 1, flushopt_);
        if (output_cached) synchronize(to, pitch, row.width * 4, 1, flushopt_);
        return scanout_rgb_matches(reinterpret_cast<const volatile uint32_t *>(from),
                                    reinterpret_cast<const volatile uint32_t *>(to), row.width);
    });
}

G2DStatus SkylakeGpu::present_firmware_copy(IntelSurface *surface, const void *framebuffer,
                                            const G2DRect *regions, uint32_t count)
{
    if (!firmware_copy_configured()) return G2D_UNSUPPORTED;
    if (!owns(surface) || !framebuffer || (reinterpret_cast<uintptr_t>(framebuffer) & 3) ||
        !regions || !count || count > G2D_DISPLAY_MAX_REGIONS)
        return G2D_INVALID;
    G2DStatus result = idle();
    if (result != G2D_OK) return result;
    uint32_t words[10 * G2D_DISPLAY_MAX_REGIONS + 2]{};
    IntelBltEncoder encoder(IntelGeneration::Skylake, words, sizeof(words) / sizeof(words[0]));
    uint64_t copied_bytes = 0;
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &rect = regions[i];
        result = encoder.copy(firmware_copy_, rect.x, rect.y, surface->linear, rect);
        if (result != G2D_OK) return result;
        copied_bytes += g2d_damage_pixels(rect) * 4;
    }
    const auto binding_current = [&] {
        if (!firmware_aperture_current(firmware_copy_.address, firmware_copy_.bytes) || !firmware_copy_linear())
            return false;
        for (uint32_t i = 0; i < count; ++i)
        {
            const auto &rect = regions[i];
            const uint64_t first = uint64_t(rect.y) * firmware_copy_.pitch + uint64_t(rect.x) * 4;
            const uint64_t last = first + uint64_t(rect.height - 1) * firmware_copy_.pitch + rect.width * 4 - 1;
            if (!firmware_pages_match(first, last)) return false;
        }
        return true;
    };
    if (!binding_current() || present_sequence_ == ~uint64_t(0)) return lose(G2D_DEVICE_LOST);
    result = encoder.finish(false);
    if (result != G2D_OK) return result;
    GraphicsPerfScope copy(GFXPERF_INTEL_COPY);
    const G2DDriverFence ticket{~uint64_t(93), ++present_sequence_};
    result = submit(words, encoder.count(), ticket);
    if (result == G2D_PENDING) result = wait(ticket);
    if (result == G2D_OK && !binding_current()) result = lose(G2D_DEVICE_LOST);
    if (result == G2D_OK && !output_verified_)
    {
        const uint32_t samples = verify_scanout_copy(*surface, framebuffer, firmware_copy_.pitch, false, regions, count);
        output_verified_ = samples != 0;
        if (!output_verified_) result = lose(G2D_DEVICE_LOST);
        report_first_present("gop", result, firmware_copy_, count, samples);
    }
    copy.finish(result == G2D_OK, result == G2D_OK ? copied_bytes : 0);
    return result;
}

G2DStatus SkylakeGpu::present(IntelSurface *surface, const G2DRect *regions, uint32_t count)
{
    GraphicsPerfScope performance(GFXPERF_INTEL_PRESENT);
    if (!owns(surface)) return G2D_INVALID;
    if (!display_.configured()) return G2D_UNSUPPORTED;
    G2DStatus result = idle();
    if (result != G2D_OK) return result;
    result = display_.validate();
    if (result != G2D_OK) return result == G2D_DEVICE_LOST ? lose(result) : result;
    const auto &target = display_.target();
    if (surface->desc.width != target.width || surface->desc.height != target.height ||
        surface->desc.format != target.format)
        return G2D_UNSUPPORTED;
    if (present_sequence_ == ~uint64_t(0)) return lose(G2D_DEVICE_LOST);
    const auto changed = g2d_display_damage(surface->desc, regions, count);
    // The back slot can be older than the last displayed version. Remember
    // every changed region until that slot's copy and confirmed flip retire.
    for (auto &stale : scanout_damage_) stale.add(changed);
    const uint32_t  back = display_.back_scanout_index();
    const auto     &damage = scanout_damage_[back];
    GraphicsPerfScope copy_performance(GFXPERF_INTEL_COPY);
    const bool initialize_scanout = display_.needs_initial_copy(back);
    // Each BLT copy uses at most 10 dwords, including the initial padding copy.
    uint32_t words[10 * (G2DScanoutDamage::capacity + 1) + 2]{};
    IntelBltEncoder encoder(IntelGeneration::Skylake, words, sizeof(words) / sizeof(words[0]));
    if (initialize_scanout)
    {
        if (gen95_)
        {
            // As with a newly created render target, retire the CPU zeroing
            // before BLT writes into the allocation for the first time.
            const auto &memory = display_.scanout_memory(back);
            synchronize(memory.data, memory.bytes, memory.bytes, 1, flushopt_);
        }
        IntelLinearSurface padded_target = target, padded_scanout = display_.scanout(back);
        padded_target.width = padded_scanout.width = target.pitch / 4;
        result = encoder.copy(padded_scanout, 0, 0, padded_target,
                              {0, 0, padded_target.width, target.height});
    }
    uint64_t copied_bytes = initialize_scanout ? uint64_t(target.pitch) * target.height : 0;
    for (uint32_t i = 0; result == G2D_OK && i < damage.count; ++i)
    {
        const auto &area = damage.regions[i];
        result = encoder.copy(display_.scanout(back), area.x, area.y, surface->linear, area);
        copied_bytes += g2d_damage_pixels(area) * 4;
    }
    if (result == G2D_OK) result = encoder.finish(false);
    const G2DDriverFence ticket{~uint64_t(93), ++present_sequence_};
    if (result == G2D_OK) result = submit(words, encoder.count(), ticket);
    if (result == G2D_OK || result == G2D_PENDING) result = wait(ticket);
    copy_performance.finish(result == G2D_OK, result == G2D_OK ? copied_bytes : 0);
    if (result != G2D_OK) return result;
    const bool verify_output = gen95_ && !output_verified_;
    uint32_t samples = 0;
    if (verify_output)
    {
        samples = verify_scanout_copy(*surface, display_.scanout_memory(back).data, target.pitch, true,
                                      damage.regions, damage.count);
        if (!samples)
        {
            // A copy fence only proves command retirement. Keep the original
            // front latched until the private back buffer has matching pixels.
            report_first_present("scanout", G2D_DEVICE_LOST, target, damage.count, 0);
            return lose(G2D_DEVICE_LOST);
        }
    }
    if (initialize_scanout) display_.mark_scanout_initialized(back);
    result = display_.validate();
    GraphicsPerfScope flip_performance(GFXPERF_INTEL_FLIP);
    if (result == G2D_OK) result = display_.flip_to_scanout(back);
    if (result == G2D_OK)
    {
        if (verify_output)
        {
            output_verified_ = true;
            report_first_present("scanout", G2D_OK, target, damage.count, samples);
        }
        scanout_damage_[back] = {};
    }
    flip_performance.finish(result == G2D_OK);
    performance.finish(result == G2D_OK);
    return result == G2D_DEVICE_LOST || result == G2D_TIMED_OUT ? lose(result) : result;
}
} // namespace gpu

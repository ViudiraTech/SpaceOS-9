#include "vega10_memory.h"

#include <mm/alloc/alloc.h>

#include "vega10_psp.h"
#include "vega10_regs.h"

namespace gpu::amd {
namespace {
using namespace vega10;
constexpr uint64_t kMiB              = uint64_t(1) << 20;
constexpr uint64_t kLegacyVramBytes  = 16 * kMiB;
constexpr uint64_t kHighVramBytes    = 32 * kMiB;
constexpr uint32_t kVramLocationMask = 0x00ffffff;
constexpr uint32_t kAddressMask      = 0xffffff00U;
constexpr uint32_t kNonlinear        = (0x1fU << 20) | (1U << 16); // Swizzle and address translation.
constexpr uint32_t kModeMask         = kNonlinear | 0x707U;        // Format, shader input and depth.
constexpr uint32_t kPendingUpdate    = (1U << 16) | 5U;            // Update lock, surface and mode pending.
constexpr uint32_t kVbiosShadowBytes = 128U * 1024;

uint32_t le16(const uint8_t *p)
{
    return uint32_t(p[0]) | (uint32_t(p[1]) << 8);
}

uint32_t le32(const uint8_t *p)
{
    return le16(p) | (le16(p + 2) << 16);
}

bool fits(VegaVramRange range, uint64_t size)
{
    return range.offset <= size && range.bytes <= size - range.offset;
}

bool overlaps(VegaVramRange a, VegaVramRange b)
{
    return a.bytes && b.bytes && a.offset < b.offset + b.bytes && b.offset < a.offset + a.bytes;
}

bool rom_table(const uint8_t *rom, uint32_t size, uint32_t offset, uint32_t minimum)
{
    if (offset < 0x1a || !fits({offset, minimum}, size)) return false;
    const uint32_t bytes = le16(rom + offset);
    return bytes >= minimum && fits({offset, bytes}, size);
}

bool vm0_keeps_linear_vram(const VegaIo &io, uint32_t control, uint32_t first, uint32_t last, uint64_t base,
                           uint64_t bytes)
{
    const uint32_t flags = io.get(control);
    if (flags == __UINT32_MAX__) return false;
    if (!(flags & 1U)) return true;
    const uint32_t begin_high = io.get(first + 1);
    const uint32_t last_high  = io.get(last + 1);
    if (begin_high > 15 || last_high > 15) return false;
    const uint64_t begin_page = (uint64_t(begin_high) << 32) | io.get(first);
    const uint64_t end_page   = (uint64_t(last_high) << 32) | io.get(last);
    if (begin_page > end_page) return true;
    return !overlaps({base, bytes}, {begin_page << 12, (end_page - begin_page + 1) << 12});
}

bool plane_range(const VegaIo &io, uint32_t low_reg, uint32_t high_reg, uint32_t low_mask, uint64_t base,
                 uint64_t vram_bytes, uint64_t bytes, VegaVramRange &range)
{
    const uint32_t high = io.get(high_reg);
    const uint32_t low  = io.get(low_reg);
    if (low == __UINT32_MAX__ || high > 0xff) return false;
    const uint64_t address = (uint64_t(high) << 32) | (low & low_mask);
    if (address < base || !fits({address - base, bytes}, vram_bytes)) return false;
    range = {address - base, bytes};
    return true;
}

struct PlaneRanges
{
    VegaVramRange primary, secondary, current, cursor;
    uint32_t update;
};

uint32_t plane_origin(const VegaIo &io, uint32_t plane)
{
    return (io.get(plane + kPlaneOffsetX) | io.get(plane + kPlaneOffsetY) | io.get(plane + kPlaneXStart) |
            io.get(plane + kPlaneYStart)) &
           0x3fffU;
}

bool read_planes(const VegaIo &io, uint64_t base, uint64_t bytes, PlaneRanges (&ranges)[6])
{
    for (unsigned i = 0; i < 6; ++i)
    {
        const uint32_t plane  = kGopPlane + i * kGopPlaneStride;
        const uint32_t enable = io.get(plane);
        const uint32_t cursor = io.get(plane + kPlaneCursorControl);
        if (enable == __UINT32_MAX__ || cursor == __UINT32_MAX__) return false;
        if (cursor & 1)
        {
            // A DCE cursor has at most 128 x 128 packed 32-bit pixels.
            if (!plane_range(io, plane + kPlaneCursorAddress, plane + kPlaneCursorAddressHigh, __UINT32_MAX__, base,
                             bytes, 64U * 1024, ranges[i].cursor))
                return false;
        }
        if (!(enable & 1)) continue;
        const uint32_t update  = io.get(plane + kPlaneUpdate);
        const uint32_t control = io.get(plane + kPlaneControl);
        const uint32_t pitch   = io.get(plane + kPlanePitch) & 0x7fff;
        const uint32_t width   = io.get(plane + kPlaneXEnd) & 0x7fff;
        const uint32_t height  = io.get(plane + kPlaneYEnd) & 0x7fff;
        if ((control & 3U) == 3U || (control & kNonlinear) || plane_origin(io, plane) ||
            (io.get(plane + kPlaneRotation) & 7U) || !width || width > pitch || pitch > 16384 || !height ||
            height > 8192)
            return false;
        const uint64_t length = uint64_t(pitch) * height * (1U << (control & 3U));
        if (!plane_range(io, plane + kPlanePrimary, plane + kPlanePrimaryHigh, kAddressMask, base, bytes, length,
                         ranges[i].primary))
            return false;
        if ((io.get(plane + kPlaneSecondary) & kAddressMask) || io.get(plane + kPlaneSecondaryHigh))
        {
            if (!plane_range(io, plane + kPlaneSecondary, plane + kPlaneSecondaryHigh, kAddressMask, base, bytes,
                             length, ranges[i].secondary))
                return false;
        }
        if (!base || (io.get(plane + kPlaneInUse) & kAddressMask) || io.get(plane + kPlaneInUseHigh))
        {
            if (!plane_range(io, plane + kPlaneInUse, plane + kPlaneInUseHigh, kAddressMask, base, bytes, length,
                             ranges[i].current))
                return false;
        }
        // A pending update seen on either side makes this address snapshot
        // unsuitable for binding the GOP, even if it latches during the read.
        ranges[i].update = update | io.get(plane + kPlaneUpdate);
    }
    return true;
}

struct LinearVram
{
    uint64_t base, physical, bytes;
    uint32_t access;
};

VegaStatus inspect_vram(const VegaIo &io, LinearVram &mapping)
{
    const uint32_t size     = io.get(kMemsize);
    const uint32_t location = io.get(kMcVramStart), last = io.get(kMcVramLast);
    const uint32_t gfx_location = io.get(kGfxVramBase), phys_location = io.get(kGfxVramPhysical);
    const uint32_t hdp_low = io.get(kHdpBase), hdp_high = io.get(kHdpBaseHigh);
    if (size < 128 || size > 16384 || location > kVramLocationMask || last > kVramLocationMask ||
        gfx_location != location || phys_location > kVramLocationMask || last < location || hdp_high > 0xff ||
        hdp_low != uint32_t(uint64_t(location) << 16) || hdp_high != (location >> 16))
        return {"vram-aperture", G2D_UNSUPPORTED, size};
    const uint32_t access   = io.get(kFramebufferAccess);
    const uint64_t base     = uint64_t(location) << 24;
    const uint64_t physical = uint64_t(phys_location) << 24;
    const uint64_t bytes    = uint64_t(size) * kMiB;
    if (access == __UINT32_MAX__ || (access & 3) != 3 || (uint64_t(last - location + 1) << 24) < bytes ||
        !fits({base, bytes}, uint64_t(1) << 48) || !fits({physical, bytes}, uint64_t(1) << 48))
        return {"vram-mapping", G2D_UNSUPPORTED, access};
    if (!vm0_keeps_linear_vram(io, kMmVm0Control, kMmVm0First, kMmVm0Last, base, bytes) ||
        !vm0_keeps_linear_vram(io, kGfxVm0Control, kGfxVm0First, kGfxVm0Last, base, bytes))
        return {"vram-vmid-zero", G2D_UNSUPPORTED};
    mapping = {base, physical, bytes, access};
    return {"vram-mapping", G2D_OK};
}

bool touches_scanout(const PlaneRanges &plane, VegaVramRange range)
{
    return overlaps(plane.primary, range) || overlaps(plane.secondary, range) || overlaps(plane.current, range);
}

VegaStatus read_output_planes(const VegaIo &io, const LinearVram &mapping, VegaVramRange console,
                              VegaVramRange reserved, PlaneRanges (&planes)[6])
{
    if (!read_planes(io, mapping.base, mapping.bytes, planes)) return {"dce-planes", G2D_UNSUPPORTED};
    for (unsigned i = 0; i < 6; ++i)
    {
        const auto &plane = planes[i];
        if (touches_scanout(plane, reserved) || overlaps(plane.cursor, reserved))
            return {"dce-workspace-overlap", G2D_DEVICE_LOST, i};
        if (overlaps(plane.cursor, console)) return {"dce-cursor-overlap", G2D_DEVICE_LOST, i};
    }
    for (unsigned i = 0; i < 6; ++i)
    {
        if (!touches_scanout(planes[i], console)) continue;
        const uint32_t update = planes[i].update;
        if (update == __UINT32_MAX__) return {"dce-update", G2D_DEVICE_LOST, i};
        if (update & kPendingUpdate) return {"dce-update", G2D_BUSY, i};
    }
    return {"dce-planes", G2D_OK};
}

bool same_range(VegaVramRange a, VegaVramRange b)
{
    return a.offset == b.offset && a.bytes == b.bytes;
}

struct WorkspaceConstraints
{
    LinearVram  mapping;
    PlaneRanges planes[6];
    uint64_t    limit;
};

VegaStatus read_workspace_constraints(const VegaIo &io, uint64_t aperture_bytes, VegaVramRange gop,
                                      const VegaVbios &bios, WorkspaceConstraints &constraints)
{
    auto       &mapping = constraints.mapping;
    const auto read = inspect_vram(io, mapping);
    if (read.status != G2D_OK) return read;
    const uint64_t visible = aperture_bytes < mapping.bytes ? aperture_bytes : mapping.bytes;
    if ((gop.bytes && !fits(gop, visible)) || (bios.firmware.bytes && !fits(bios.firmware, mapping.bytes)) ||
        (bios.driver.bytes && !fits(bios.driver, mapping.bytes)))
        return {"vram-mapping", G2D_UNSUPPORTED, mapping.access};
    if (!read_planes(io, mapping.base, mapping.bytes, constraints.planes))
        return {"vram-active-scanout", G2D_UNSUPPORTED};
    const uint64_t top = mapping.bytes - kHighVramBytes;
    constraints.limit = visible < top ? visible : top;
    return {"vram-mapping", G2D_OK};
}

bool workspace_range_free(VegaVramRange range, VegaVramRange gop, const VegaVbios &bios,
                          const WorkspaceConstraints &constraints)
{
    if (overlaps(range, gop) || overlaps(range, bios.firmware) || overlaps(range, bios.driver)) return false;
    for (const auto &plane : constraints.planes)
        if (touches_scanout(plane, range) || overlaps(plane.cursor, range)) return false;
    return true;
}

bool workspace_matches(const VegaWorkspace &workspace, const LinearVram &mapping)
{
    return workspace.bytes >= kVegaWorkspaceBytes && workspace.bytes <= kVegaDesktopBytes &&
           !((workspace.offset | workspace.bytes) & (kVegaTmrBytes - 1)) &&
           fits({workspace.offset, workspace.bytes}, mapping.bytes) && workspace.vram_bytes == mapping.bytes &&
           workspace.gpu_address == mapping.base + workspace.offset &&
           workspace.physical_address == mapping.physical + workspace.offset;
}

uint64_t minimum_desktop_workspace(const G2DSurfaceDesc &desc)
{
    const uint64_t pixels = uint64_t(desc.width) * desc.height;
    // Budget packed, page-aligned storage for the scene, decorated output
    // and a fullscreen source. Keep the normal cache ceiling at large modes.
    constexpr uint64_t max_resident = kVegaDesktopBytes - kVegaWorkspaceBytes;
    if (pixels > max_resident / (3 * 4)) return kVegaDesktopBytes;
    const uint64_t frame = (pixels * 4 + kVegaVramPageBytes - 1) & ~(kVegaVramPageBytes - 1);
    const uint64_t bytes = (3 * frame + kVegaTmrBytes - 1) & ~uint64_t(kVegaTmrBytes - 1);
    return kVegaWorkspaceBytes + (bytes < max_resident ? bytes : max_resident);
}

template <typename ReadWord>
VegaStatus read_vbios_image(const ReadWord &read, uint32_t available, uint16_t device, VegaVbios &bios,
                            const char *header_stage, const char *layout_stage)
{
    const uint32_t header = read(0);
    const uint32_t bytes = ((header >> 16) & 255U) * 512;
    if ((header & 0xffffU) != 0xaa55 || !bytes || bytes > available)
        return {header_stage, G2D_UNSUPPORTED, header};
    auto *rom = static_cast<uint32_t *>(malloc(bytes));
    if (!rom) return {header_stage, G2D_NO_MEMORY};
    rom[0] = header;
    for (uint32_t i = 1; i < bytes / sizeof(uint32_t); ++i)
        rom[i] = read(i);
    const bool valid = parse_vega_vbios(reinterpret_cast<const uint8_t *>(rom), bytes, device, bios);
    free(rom);
    return {layout_stage, valid ? G2D_OK : G2D_UNSUPPORTED, bytes};
}
} // namespace

bool parse_vega_vbios(const uint8_t *rom, uint32_t bytes, uint16_t device, VegaVbios &result)
{
    result = {};
    if (!rom || bytes < 512 || bytes > 255U * 512 || le16(rom) != 0xaa55 || uint32_t(rom[2]) * 512U != bytes)
        return false;
    const uint32_t pcir = le16(rom + 0x18);
    if (pcir < 0x1a || !fits({pcir, 0x18}, bytes) || le32(rom + pcir) != 0x52494350 || le16(rom + pcir + 4) != 0x1002 ||
        le16(rom + pcir + 6) != device)
        return false;
    const uint32_t atom = le16(rom + 0x48);
    if (!rom_table(rom, bytes, atom, 34) || le32(rom + atom + 4) != 0x4d4f5441 || rom[atom + 2] != 2) return false;
    const uint32_t master = le16(rom + atom + 32);
    if (!rom_table(rom, bytes, master, 28) || rom[master + 2] != 2 || rom[master + 3] != 1) return false;
    const uint32_t table = le16(rom + master + 4 + 11 * 2);
    if (!table) return true;
    if (!rom_table(rom, bytes, table, 12) || rom[table + 2] != 2) return false;

    const uint32_t firmware_offset = le32(rom + table + 4);
    const uint32_t firmware_size   = le16(rom + table + 8);
    if (firmware_offset & 0xc0000000U) return false; // SR-IOV VRAM reservations use a different layout.
    VegaVbios parsed{
        {uint64_t(firmware_offset) << 10, uint64_t(firmware_size) << 10},
        {}
    };
    if (rom[table + 3] == 1)
        parsed.driver = {parsed.firmware.offset + parsed.firmware.bytes, uint64_t(le16(rom + table + 10)) << 10};
    else if (rom[table + 3] == 2 && rom_table(rom, bytes, table, 20))
    {
        const uint32_t driver_offset = le32(rom + table + 12);
        if (driver_offset & 0xc0000000U) return false;
        parsed.driver = {uint64_t(driver_offset) << 10, uint64_t(le32(rom + table + 16)) << 10};
    }
    else
        return false;
    result = parsed;
    return true;
}

VegaStatus read_vega_vbios(const VegaIo &io, const GpuPciDevice &pci, VegaVramRange gop, VegaVbios &bios)
{
    bios = {};
    const uint32_t index = io.get(kRomIndex);
    VegaStatus rom{"vbios-rom", G2D_DEVICE_LOST};
    if (index != __UINT32_MAX__)
    {
        io.set(kRomIndex, 0);
        rom = read_vbios_image([&](uint32_t) { return io.get(kRomData); }, kVbiosShadowBytes, pci.device, bios,
                               "vbios-rom", "vbios-layout");
        io.set(kRomIndex, index);
    }
    if (rom.status == G2D_OK || rom.status == G2D_NO_MEMORY) return rom;

    // Firmware may have shadowed the board ROM at offset zero of the boot
    // framebuffer BAR. Exclude live pixels before trusting a VRAM snapshot
    // as firmware. The image header must fit in the remaining BAR slice.
    WorkspaceConstraints constraints{};
    const auto checked = read_workspace_constraints(io, pci.bars[0].bytes, gop, {}, constraints);
    if (checked.status != G2D_OK) return rom;
    uint32_t available = kVbiosShadowBytes;
    const auto exclude = [&](VegaVramRange range) {
        if (range.bytes && range.offset < available) available = uint32_t(range.offset);
    };
    exclude(gop);
    for (const auto &plane : constraints.planes)
    {
        exclude(plane.primary);
        exclude(plane.secondary);
        exclude(plane.current);
        exclude(plane.cursor);
    }
    if (available < 512) return {"vbios-vram-scanout", G2D_UNSUPPORTED, available};
    void *mapped = nullptr;
    const auto status = gpu_mmio_map(&pci, 0, 0, available, &mapped);
    if (status != G2D_OK) return {"vbios-vram-map", status};
    const auto *shadow = static_cast<const volatile uint32_t *>(mapped);
    return read_vbios_image([&](uint32_t word) { return shadow[word]; }, available, pci.device, bios,
                            "vbios-vram-shadow", "vbios-vram-shadow");
}

VegaStatus plan_vega_workspace(const VegaIo &io, uint64_t aperture_bytes, VegaVramRange gop, const VegaVbios &bios,
                               VegaWorkspace &workspace, const G2DSurfaceDesc *desktop)
{
    workspace = {};
    if (desktop && (!desktop->width || !desktop->height)) return {"vram-workspace", G2D_INVALID};
    WorkspaceConstraints constraints{};
    const auto          read = read_workspace_constraints(io, aperture_bytes, gop, bios, constraints);
    if (read.status != G2D_OK) return read;

    const uint64_t maximum = desktop ? kVegaDesktopBytes : kVegaWorkspaceBytes;
    const uint64_t minimum = desktop ? minimum_desktop_workspace(*desktop) : kVegaWorkspaceBytes;
    // Start high as before. Keep the largest available run up to the normal
    // cache size, excluding each aligned block touched by protected storage.
    constexpr uint64_t alignment = kVegaTmrBytes;
    VegaVramRange run{}, best{};
    for (uint64_t top = constraints.limit & ~(alignment - 1); top > kLegacyVramBytes; top -= alignment)
    {
        const VegaVramRange block{top - alignment, alignment};
        if (!workspace_range_free(block, gop, bios, constraints))
        {
            run = {};
            continue;
        }
        run = {block.offset, run.bytes + alignment};
        if (run.bytes > best.bytes) best = run;
        if (best.bytes == maximum) break;
    }
    if (best.bytes < minimum) return {"vram-workspace", G2D_NO_MEMORY, uint32_t(best.bytes / kMiB)};
    const auto &mapping = constraints.mapping;
    workspace = {best.offset, mapping.base + best.offset, mapping.physical + best.offset, mapping.bytes, best.bytes};
    return {"vram-workspace", G2D_OK, uint32_t(best.offset / kMiB)};
}

VegaStatus recheck_vega_workspace(const VegaIo &io, uint64_t aperture_bytes, VegaVramRange gop, const VegaVbios &bios,
                                 const VegaWorkspace &workspace)
{
    WorkspaceConstraints constraints{};
    const auto          read = read_workspace_constraints(io, aperture_bytes, gop, bios, constraints);
    if (read.status != G2D_OK) return read;
    const VegaVramRange range{workspace.offset, workspace.bytes};
    // The CPU mapping and the retained PSP allocation already refer to this
    // exact range. A new, larger free run nearby is irrelevant on restart.
    if (!workspace_matches(workspace, constraints.mapping) || range.offset < kLegacyVramBytes ||
        !fits(range, constraints.limit) || !workspace_range_free(range, gop, bios, constraints))
        return {"vram-recheck", G2D_UNSUPPORTED};
    return {"vram-recheck", G2D_OK};
}

VegaStatus find_vega_firmware_copy(const VegaIo &io, const VegaWorkspace &workspace, VegaVramRange console,
                                   const G2DSurfaceDesc &desc, VegaOutputBuffer &output)
{
    output = {};
    if (!console.bytes) return {"gop-separate-framebuffer", G2D_UNSUPPORTED};
    if (!desc.width || !desc.height || desc.width > 8192 || desc.height > 8192 ||
        (desc.format != G2D_BGRA8888 && desc.format != G2D_RGBA8888) || desc.stride_bytes < uint64_t(desc.width) * 4 ||
        (desc.stride_bytes & 3U) || desc.stride_bytes > __UINT32_MAX__ ||
        console.bytes != desc.stride_bytes * desc.height || (console.offset & 3U))
        return {"gop-copy-layout", G2D_UNSUPPORTED};

    LinearVram mapping{};
    const auto read = inspect_vram(io, mapping);
    if (read.status != G2D_OK) return read;
    const VegaVramRange reserved{workspace.offset, workspace.bytes};
    if (!fits(console, mapping.bytes) || !workspace_matches(workspace, mapping) || overlaps(console, reserved))
        return {"gop-copy-aperture", G2D_UNSUPPORTED};
    PlaneRanges planes[6]{};
    const auto display = read_output_planes(io, mapping, console, reserved, planes);
    if (display.status != G2D_OK) return display;

    // The BAR and VMID zero mappings now agree on the VRAM offset. GOP
    // already owns the complete linear span; no display register is written.
    output = {mapping.base + console.offset, console.bytes};
    return {"gop-copy-ready", G2D_OK};
}

VegaStatus find_vega_scanout(const VegaIo &io, const VegaWorkspace &workspace, VegaVramRange console,
                             const G2DSurfaceDesc &desc, VegaScanout &output)
{
    output = {};
    if (!console.bytes) return {"dce-separate-gop", G2D_UNSUPPORTED};
    if (!desc.width || !desc.height || desc.width > 8192 || desc.height > 8192 ||
        (desc.format != G2D_BGRA8888 && desc.format != G2D_RGBA8888) || desc.stride_bytes < uint64_t(desc.width) * 4 ||
        (desc.stride_bytes & 3U) || desc.stride_bytes > 0x7fffU * 4 || console.bytes != desc.stride_bytes * desc.height)
        return {"dce-gop-layout", G2D_UNSUPPORTED};

    LinearVram mapping{};
    const auto read = inspect_vram(io, mapping);
    if (read.status != G2D_OK) return read;
    const VegaVramRange reserved{workspace.offset, workspace.bytes};
    if (!fits(console, mapping.bytes) || (console.offset & 255U) || !workspace_matches(workspace, mapping) ||
        overlaps(console, reserved))
        return {"dce-aperture", G2D_UNSUPPORTED};

    PlaneRanges planes[6]{};
    const auto display = read_output_planes(io, mapping, console, reserved, planes);
    if (display.status != G2D_OK) return display;
    uint32_t heads = 0;
    for (unsigned i = 0; i < 6; ++i)
    {
        const auto &plane = planes[i];
        if (!touches_scanout(plane, console)) continue;
        const uint32_t reg    = kGopPlane + i * kGopPlaneStride;
        VegaVramRange  current{};
        const uint32_t control = io.get(reg + kPlaneControl);
        const uint32_t swap    = io.get(reg + kPlaneSwap);
        const uint32_t crtc    = io.get(reg + kPlaneCrtcControl);
        // The latched in-use address is distinct from the programmed address.
        // Both must match GOP, including when offset and VRAM base are zero.
        if (!plane_range(io, reg + kPlaneInUse, reg + kPlaneInUseHigh, kAddressMask, mapping.base, mapping.bytes,
                         console.bytes, current) ||
            !same_range(current, console) || !same_range(plane.primary, console) ||
            (plane.secondary.bytes && !same_range(plane.secondary, console)))
            return {"dce-address", G2D_UNSUPPORTED, i};
        const uint32_t expected_swap = desc.format == G2D_BGRA8888 ? 0 : 0x220;
        // Depth 2/format 0 is packed 8:8:8:8. A translated, swizzled or
        // rotated view does not describe the linear scanout addressed by GOP.
        if (crtc == __UINT32_MAX__ || (crtc & 0x10001U) != 0x10001U || (io.get(reg + kPlaneStereo) & 0x01000000U) ||
            (io.get(reg + kPlaneRotation) & 7U) || (control & kModeMask) != 2 || (swap & 0xff3U) != expected_swap ||
            plane_origin(io, reg) || (io.get(reg + kPlanePitch) & 0x7fffU) != desc.stride_bytes / 4 ||
            (io.get(reg + kPlaneXEnd) & 0x7fffU) != desc.width || (io.get(reg + kPlaneYEnd) & 0x7fffU) != desc.height)
            return {"dce-mode", G2D_UNSUPPORTED, i};
        const uint32_t update = io.get(reg + kPlaneUpdate);
        if (update == __UINT32_MAX__) return {"dce-update", G2D_DEVICE_LOST, i};
        if (update & kPendingUpdate) return {"dce-update", G2D_BUSY, i};
        heads |= 1U << i;
    }
    if (!heads) return {"dce-no-gop-plane", G2D_UNSUPPORTED};
    output = {mapping.base + console.offset, console.bytes, heads};
    return {"dce-gop-bound", G2D_OK, heads};
}
} // namespace gpu::amd

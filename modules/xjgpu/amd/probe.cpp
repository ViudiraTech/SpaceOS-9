#include <fs/vfs/vfs.h>
#include <graphics/diagnostic_log.h>
#include <graphics/gpu_platform.h>
#include <proto.hpp>
#include <task/kernel_worker.h>

#include "probe.h"
#include "vega10_backend.h"
#include "vega10_copy_test.h"
#include "vega10_memory.h"
#include "vega10_regs.h"

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern "C" int   mbedtls_sha256(const unsigned char *input, size_t length, unsigned char output[32], int is224);

namespace gpu::amd {
namespace {
GpuPciDevice   candidate{};
VegaVramRange  console{};
VegaMode       probe_mode{};
G2DSurfaceView boot_display{};
VegaBackend    desktop{};
uint32_t       desktop_result{};
VegaIo         desktop_io{};
VegaVbios      desktop_bios{};
VegaWorkspace  desktop_workspace{};
int32_t        restart_status{G2D_PENDING};

constexpr uint32_t kDoorbellMapBytes = 4096;
constexpr uint32_t kDesktopFailed = 1, kDesktopReady = 2;
constexpr uint16_t kRxVega = 0x687f;

bool vega10_workstation(uint16_t device)
{
    // Display-capable Vega10 boards from the AMD PCI ID table.
    return device == 0x6861 || device == 0x6863 || device == 0x6868; // WX 9100, Frontier Edition, WX 8200.
}

void report(const VegaStatus &result, const char *file = "-")
{
    const GpuPciDevice &pci = candidate;
    constexpr char format[] = "gpu amd: pci=%04x:%02x:%02x.%x id=%04x:%04x stage=%s status=%d detail=0x%x file=%s\n";
    write_serial_fmt(format, pci.segment, pci.bus, pci.slot, pci.function, pci.vendor, pci.device, result.stage,
                     int(result.status), result.detail, file);
    graphics_diagnostics_printf(format, pci.segment, pci.bus, pci.slot, pci.function, pci.vendor, pci.device,
                                result.stage, int(result.status), result.detail, file);
}

struct Firmware
{
    uint8_t           *data{};
    VegaFirmwareLayout layout{};
    ~Firmware()
    {
        free(data);
    }

    bool read(VegaFirmware kind)
    {
        const VegaFirmwareFile &spec = *vega_firmware_file(kind);
        vfs_node_t              node = vfs_open(spec.path);
        if (!node)
        {
            report({"firmware-open", G2D_UNSUPPORTED}, spec.path);
            return false;
        }
        const bool regular = node->type == file_none && node->size == spec.bytes;
        if (regular) data = static_cast<uint8_t *>(malloc(spec.bytes));
        const bool read_ok = data && vfs_read(node, data, 0, spec.bytes) == spec.bytes;
        vfs_close(node);
        if (!read_ok || !parse_vega_firmware(kind, data, spec.bytes, layout))
        {
            report({"firmware-read", regular && !data ? G2D_NO_MEMORY : G2D_INVALID}, spec.path);
            return false;
        }

        unsigned char sha[32];
        if (mbedtls_sha256(data, spec.bytes, sha, 0) != 0)
        {
            report({"firmware-digest", G2D_INVALID}, spec.path);
            return false;
        }
        constexpr char hex[] = "0123456789abcdef";
        for (unsigned i = 0; i < sizeof(sha); ++i)
        {
            if (hex[sha[i] >> 4] == spec.sha256[2 * i] && hex[sha[i] & 15] == spec.sha256[2 * i + 1]) continue;
            report({"firmware-digest", G2D_INVALID}, spec.path);
            return false;
        }
        report({"firmware-verified", G2D_OK, layout.version}, spec.path);
        return true;
    }
};

uint32_t read_register(void *context, uint32_t index)
{
    return static_cast<volatile uint32_t *>(context)[index];
}

void write_register(void *context, uint32_t index, uint32_t value)
{
    static_cast<volatile uint32_t *>(context)[index] = value;
}

void ring_mec(void *context, uint64_t pointer)
{
    *static_cast<volatile uint64_t *>(context) = pointer;
}

bool valid_bar(const GpuPciBar &bar, uint64_t minimum)
{
    return bar.memory && bar.address && bar.bytes >= minimum && bar.bytes <= __UINT64_MAX__ - bar.address;
}

bool pci_unchanged()
{
    const uint32_t id      = gpu_pci_read32(&candidate, 0);
    const uint32_t command = gpu_pci_read32(&candidate, 4);
    const uint32_t low     = gpu_pci_read32(&candidate, 0x10);
    const uint32_t high    = gpu_pci_read32(&candidate, 0x14);
    const uint32_t mmio    = gpu_pci_read32(&candidate, 0x24);
    if (id != (uint32_t(candidate.device) << 16 | candidate.vendor) || command == __UINT32_MAX__ || !(command & 2) ||
        (low & 7U) != 4U || (uint64_t(high) << 32 | (low & ~15U)) != candidate.bars[0].address || (mmio & 7U) ||
        (mmio & ~15U) != candidate.bars[5].address)
        return false;
    if (probe_mode == VegaMode::Copy) return true;

    const uint32_t doorbell_low  = gpu_pci_read32(&candidate, 0x18);
    const uint32_t doorbell_high = gpu_pci_read32(&candidate, 0x1c);
    return (doorbell_low & 7U) == 4U &&
           (uint64_t(doorbell_high) << 32 | (doorbell_low & ~15U)) == candidate.bars[2].address;
}

void report_batches(uint32_t batches, uint32_t words, bool reserved)
{
    constexpr char format[] = "gpu amd: completed_batches=%u verified_words=%u vram_reserved=%u\n";
    write_serial_fmt(format, batches, words, unsigned(reserved));
    graphics_diagnostics_printf(format, batches, words, unsigned(reserved));
}

bool run_probe()
{
    constexpr uint32_t map_bytes = (vega10::kMaximumRegister * 4 + 4096) & ~4095U;
    const bool         compute   = probe_mode != VegaMode::Copy;
    const bool         render    = probe_mode == VegaMode::Desktop;
    Firmware           psp, first, second;
    if (!psp.read(VegaFirmware::Psp) || !first.read(compute ? VegaFirmware::Mec : VegaFirmware::Sdma0) ||
        !second.read(compute ? VegaFirmware::Rlc : VegaFirmware::Sdma1))
        return false;
    if (!pci_unchanged())
    {
        report({"pci-identity", G2D_UNSUPPORTED});
        return false;
    }
    void     *registers = nullptr;
    G2DStatus result    = gpu_mmio_map(&candidate, 5, 0, map_bytes, &registers);
    if (result != G2D_OK)
    {
        report({"mmio-map", result});
        return false;
    }
    void *doorbell = nullptr;
    if (compute)
    {
        result = gpu_mmio_map(&candidate, 2, 0, kDoorbellMapBytes, &doorbell);
        if (result != G2D_OK)
        {
            report({"mec-doorbell-map", result});
            return false;
        }
    }
    const VegaIo     io{registers, read_register, write_register, gpu_now_ns, gpu_sleep_ns};
    VegaVbios        bios{};
    const VegaStatus rom = read_vega_vbios(io, candidate, console, bios);
    report(rom);
    if (rom.status != G2D_OK) return false;
    if (!pci_unchanged())
    {
        report({"vbios-pci-binding", G2D_DEVICE_LOST});
        return false;
    }

    VegaWorkspace    layout{};
    const VegaStatus memory = plan_vega_workspace(io, candidate.bars[0].bytes, console, bios, layout,
                                                  render ? &boot_display.desc : nullptr);
    report(memory);
    if (memory.status != G2D_OK) return false;
    void *pixels = nullptr;
    result       = gpu_mmio_map(&candidate, 0, layout.offset, layout.bytes, &pixels);
    if (result != G2D_OK)
    {
        report({"vram-map", result});
        return false;
    }
    const VegaStatus checked = recheck_vega_workspace(io, candidate.bars[0].bytes, console, bios, layout);
    if (!pci_unchanged() || checked.status != G2D_OK)
    {
        report({"vram-recheck", G2D_DEVICE_LOST});
        return false;
    }
    const VegaVram workspace{static_cast<volatile uint32_t *>(pixels), layout.gpu_address, layout.bytes};
    if (compute)
    {
        if (render) report({"vram-resident-mib", G2D_OK, uint32_t((layout.bytes - kVegaWorkspaceBytes) >> 20)});
        const VegaMecDoorbell notify{static_cast<uint8_t *>(doorbell) + kVegaMecDoorbellOffset, ring_mec};
        const auto test = render ? desktop.initialize(io, notify, workspace, layout.physical_address, psp.layout,
                                                      first.layout, second.layout.image)
                                 : test_vega_compute(io, notify, workspace, layout.physical_address, psp.layout,
                                                     first.layout, second.layout.image);
        report(test.result);
        if (test.mec_park.stage) report(test.mec_park);
        if (test.psp_park.stage) report(test.psp_park);
        report_batches(test.completed_batches, test.verified_words, test.reserved);
        if (!render || test.result.status != G2D_OK) return false;
        const G2DStatus display = desktop.configure_display(boot_display);
        report({"display-configure", display});
        if (display != G2D_OK)
        {
            report(desktop.stop());
            return false;
        }
        const auto output = desktop.configure_output(layout, console);
        report(output);
        if (output.status != G2D_OK && output.status != G2D_UNSUPPORTED && output.status != G2D_BUSY)
        {
            report(desktop.stop());
            return false;
        }
        // The display worker owns registration after it prepares the desktop mirror.
        desktop_io        = io;
        desktop_bios      = bios;
        desktop_workspace = layout;
        return true;
    }
    const VegaFirmwareLayout images[] = {first.layout, second.layout};
    const VegaCopyTest       test     = test_vega_copy(io, workspace, layout.physical_address, psp.layout, images);
    report(test.result);
    if (test.sdma_park.stage) report(test.sdma_park);
    if (test.psp_park.stage) report(test.psp_park);
    report_batches(test.completed_batches, test.verified_words, test.reserved);
    return false;
}

void worker(void *)
{
    const bool ready = run_probe();
    if (probe_mode == VegaMode::Desktop)
        __atomic_store_n(&desktop_result, ready ? kDesktopReady : kDesktopFailed, __ATOMIC_RELEASE);
}

void restart_worker(void *)
{
    VegaComputeTest test{{"restart-pci-binding", G2D_UNSUPPORTED}};
    if (pci_unchanged())
    {
        const auto checked =
            recheck_vega_workspace(desktop_io, candidate.bars[0].bytes, console, desktop_bios, desktop_workspace);
        if (checked.status == G2D_OK)
            test = desktop.restart();
        else
            test.result = {"restart-vram-binding", checked.status};
    }
    report(test.result);
    if (test.mec_park.stage) report(test.mec_park);
    if (test.reserved) report_batches(test.completed_batches, test.verified_words, true);
    __atomic_store_n(&restart_status, int32_t(test.result.status), __ATOMIC_RELEASE);
}
} // namespace

bool start_vega_probe(const FrameBufferConfig &framebuffer, uint64_t physical, VegaMode mode)
{
    GpuPciDevice pci{}, rx{}, workstation{};
    bool multiple_workstations = false;
    for (uint32_t index = 0; gpu_pci_device(index, &pci) == G2D_OK; ++index)
    {
        if (pci.vendor != kVendor || (pci.class_code >> 16) != 3) continue;
        if (pci.device == kRxVega)
        {
            if (rx.cookie)
            {
                write_serial_string("gpu amd: probe skipped reason=multiple-vega10-devices\n");
                return false;
            }
            rx = pci;
        }
        else if (vega10_workstation(pci.device))
        {
            if (workstation.cookie) multiple_workstations = true;
            else workstation = pci;
        }
    }
    // Keep the existing RX Vega choice when an additional supported board
    // is present. Workstation-only systems still need an unambiguous target.
    if (!rx.cookie && multiple_workstations)
    {
        write_serial_string("gpu amd: probe skipped reason=multiple-vega10-devices\n");
        return false;
    }
    const auto &selected = rx.cookie ? rx : workstation;
    if (!selected.cookie)
    {
        write_serial_string("gpu amd: probe skipped reason=no-vega10-device\n");
        return false;
    }
    candidate              = selected;
    probe_mode             = mode;
    if (!valid_bar(candidate.bars[0], kVegaWorkspaceBytes) ||
        !valid_bar(candidate.bars[5], (vega10::kMaximumRegister + 1) * 4) ||
        (mode != VegaMode::Copy && !valid_bar(candidate.bars[2], kDoorbellMapBytes)))
    {
        report({"pci-bars", G2D_UNSUPPORTED});
        return false;
    }
    const auto    &bar   = candidate.bars[0];
    const uint64_t words = uint64_t(framebuffer.pixels_per_scan_line) * framebuffer.vertical_resolution;
    if (!physical || !words || words > (__UINT64_MAX__ - physical) / 4)
    {
        report({"gop-layout", G2D_INVALID});
        return false;
    }
    const uint64_t bytes = words * 4;
    console = {};
    if (physical < bar.address + bar.bytes && bar.address < physical + bytes)
    {
        if (physical < bar.address || bytes > bar.bytes - (physical - bar.address))
        {
            report({"gop-aperture", G2D_UNSUPPORTED});
            return false;
        }
        console = {physical - bar.address, bytes};
    }
    if (mode == VegaMode::Desktop)
    {
        const G2DSurfaceDesc desc{framebuffer.horizontal_resolution, framebuffer.vertical_resolution,
                                  uint64_t(framebuffer.pixels_per_scan_line) * 4,
                                  framebuffer.pixel_format == kRGBR ? G2D_RGBA8888 : G2D_BGRA8888, G2D_ALPHA_STRAIGHT};
        if (g2d_surface_wrap(&boot_display, &desc, framebuffer.frame_buffer, bytes, G2D_ACCESS_WRITE) != G2D_OK)
        {
            report({"gop-surface", G2D_UNSUPPORTED});
            return false;
        }
    }
    report({"probe-scheduled", G2D_PENDING});
    if (int64_t(create_kernel_worker((void *)worker, nullptr, "amd-gfx9")) < 0)
    {
        report({"probe-thread", G2D_NO_MEMORY});
        return false;
    }
    return true;
}

G2DStatus take_vega_renderer(GpuPciDevice &pci, VegaBackend *&renderer)
{
    const auto result = __atomic_load_n(&desktop_result, __ATOMIC_ACQUIRE);
    if (result == kDesktopFailed) return G2D_UNSUPPORTED;
    if (result != kDesktopReady) return G2D_PENDING;
    pci      = candidate;
    renderer = &desktop;
    return G2D_OK;
}

bool start_vega_restart()
{
    if (__atomic_load_n(&desktop_result, __ATOMIC_ACQUIRE) != kDesktopReady || !desktop.can_restart()) return false;
    __atomic_store_n(&restart_status, G2D_PENDING, __ATOMIC_RELAXED);
    if (int64_t(create_kernel_worker((void *)restart_worker, nullptr, "amd-gfx9-restart")) >= 0) return true;
    report({"restart-thread", G2D_NO_MEMORY});
    return false;
}

G2DStatus vega_restart_status()
{
    return G2DStatus(__atomic_load_n(&restart_status, __ATOMIC_ACQUIRE));
}
} // namespace gpu::amd

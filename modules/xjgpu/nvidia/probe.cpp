#include <fs/vfs/vfs.h>
#include <graphics/diagnostic_log.h>
#include <proto.hpp>
#include <task/kernel_worker.h>

#include "boot.h"
#include "copy_backend.h"
#include "copy_engine.h"
#include "copy_probe.h"
#include "probe.h"

namespace gpu::nvidia {
namespace {
GpuPciDevice candidate;
GspSession session;
BootRegisters active_registers;
bool gsp_active;
NvidiaCopyBackend renderer;
Scanout output;
GopBarBinding hybrid_gop;
uint64_t console_reservation;
bool install_renderer;
bool startup_finished;
ReadyRenderer prepared;
int32_t restart_status{G2D_UNSUPPORTED};
bool boot_falcon_gsp;
GspArchitecture falcon_architecture;
constexpr uint32_t kCopyBarBytes = (kSubmitDoorbell & ~(kPageBytes - 1)) + kPageBytes;
constexpr uint32_t kMaxGspBarBytes = 64U << 20;

uint32_t boot_bar_bytes(uint32_t required)
{
    // Boot commands address BAR0 directly. Include the full register aperture
    // where possible, while bounding the permanent mapping.
    const uint64_t bytes = candidate.bars[0].bytes;
    return bytes >= required && bytes <= kMaxGspBarBytes ? uint32_t(bytes) : required;
}

template <typename... Args>
void report_both(const char *format, Args... args)
{
    write_serial_fmt(format, args...);
    graphics_diagnostics_printf(format, args...);
}

void report(const GpuPciDevice &pci, const BootResult &result)
{
    const char *file = result.file ? result.file : "-";
    const char *const format = "gpu nvidia: pci=%04x:%02x:%02x.%x id=%04x:%04x stage=%s status=%d "
                               "detail=0x%x file=%s dma=%s\n";
    const char *dma = result.published ? "retained" : "host";
    report_both(format, pci.segment, pci.bus, pci.slot, pci.function, pci.vendor, pci.device,
                result.stage, int(result.status), result.detail, file, dma);
}

void report_pci_state(const GpuPciDevice &pci, const char *phase)
{
    const auto state = read_pci_state(pci);
    report_both("gpu nvidia: pci-state phase=%s pci=%04x:%02x:%02x.%x id=%04x:%04x rev=%02x "
                "config_id=0x%x command_status=0x%x pmcsr_offset=0x%x pmcsr=0x%x\n",
                phase, pci.segment, pci.bus, pci.slot, pci.function, pci.vendor, pci.device, pci.revision,
                state.identity, state.command, state.pmcsr_offset, state.pmcsr);
}

void report_pci_candidate(const GpuPciDevice &pci)
{
    const auto &bars = pci.bars;
    report_both("gpu nvidia: pci-bars pci=%04x:%02x:%02x.%x id=%04x:%04x "
                "bar0=0x%llx/0x%llx bar1=0x%llx/0x%llx bar3=0x%llx/0x%llx\n",
                pci.segment, pci.bus, pci.slot, pci.function, pci.vendor, pci.device,
                bars[0].address, bars[0].bytes, bars[1].address, bars[1].bytes, bars[3].address, bars[3].bytes);
    report_pci_state(pci, "before");
}

void report_gop_owner(const GopBarBinding &gop, uint32_t overlaps)
{
    const auto &pci = gop.owner;
    if (!pci.cookie)
    {
        const char *reason = overlaps > 1 ? "ambiguous" : overlaps ? "partial" : "unmapped";
        report_both("gpu nvidia: gop-owner result=%s overlapping_bars=%u\n", reason, overlaps);
        return;
    }
    const auto &bar = pci.bars[gop.bar];
    report_both("gpu nvidia: gop-owner result=unique pci=%04x:%02x:%02x.%x id=%04x:%04x "
                "bar=%u address=0x%llx bytes=0x%llx\n",
                pci.segment, pci.bus, pci.slot, pci.function, pci.vendor, pci.device, gop.bar, bar.address, bar.bytes);
}

size_t read_file(void *context, uint64_t offset, void *dst, size_t bytes)
{
    return vfs_read(static_cast<vfs_node_t>(context), dst, offset, bytes);
}

struct FirmwareNode
{
    vfs_node_t node;

    explicit FirmwareNode(const char *path) : node(path ? vfs_open(path) : nullptr) {}
    ~FirmwareNode()
    {
        if (node) vfs_close(node);
    }

    FirmwareFile file() const
    {
        return node && node->type == file_none ? FirmwareFile{node, node->size, read_file} : FirmwareFile{};
    }
};

uint32_t read_bar(void *context, uint32_t offset)
{
    return static_cast<volatile uint32_t *>(context)[offset / 4];
}

void write_bar(void *context, uint32_t offset, uint32_t value)
{
    static_cast<volatile uint32_t *>(context)[offset / 4] = value;
}

void report_copy(const CopyProbeResult &copy)
{
    report(candidate, copy.result);
    const char *const format = "gpu nvidia: copy engine=%u runlist=%u completed_batches=%u verified_words=%u\n";
    write_serial_fmt(format, copy.engine, copy.runlist, copy.submissions, copy.verified_words);
    graphics_diagnostics_printf(format, copy.engine, copy.runlist, copy.submissions, copy.verified_words);
}

void start_copy(const BootRegisters &registers, bool copy_mappable)
{
    if (!copy_mappable)
    {
        report(candidate, {"copy-doorbell-bar", G2D_UNSUPPORTED});
        return;
    }
    BootResult graphics{};
    active_registers = registers;
    gsp_active = session.can_submit();
    session.hybrid_gop = hybrid_gop;
    const CopyProbeResult copy = install_renderer
                               ? renderer.initialize(registers, session, &graphics, output)
                               : test_copy(registers, session);
    report_copy(copy);
    if (graphics.stage) report(candidate, graphics);
    if (!install_renderer) return;
    if (copy.result.status != G2D_OK)
    {
        // Channel initialization may fail after publishing an RM client.
        report(candidate, renderer.stop());
        return;
    }

    BootResult display{"scanout-composite", G2D_UNSUPPORTED};
    if (output.framebuffer.pixels)
    {
        display = renderer.configure_display(output);
        report(candidate, display);
        if (display.status == G2D_TIMED_OUT || display.status == G2D_DEVICE_LOST)
        {
            report(candidate, renderer.stop());
            return;
        }
    }

    prepared = {candidate, &renderer, display.status == G2D_OK};
}

void falcon_worker()
{
    const bool ampere = falcon_architecture == GspArchitecture::Ampere;
    const bool turing = falcon_architecture == GspArchitecture::Turing;
    const FirmwareNode gsp(turing ? "/system/firmware/nvidia/tu102-gsp-570.190.bin" :
                                    "/system/firmware/nvidia/ga102-gsp-570.190.bin");
    const FirmwareNode bootloader(turing ? "/system/firmware/nvidia/tu102-bootloader-570.190.bin" :
                                  ampere ? "/system/firmware/nvidia/ga102-bootloader-570.190.bin" :
                                           "/system/firmware/nvidia/ad102-bootloader-570.190.bin");
    const FirmwareNode booter(turing ? "/system/firmware/nvidia/tu102-booter-load-570.190.bin" :
                              ampere ? "/system/firmware/nvidia/ga102-booter-load-570.190.bin" :
                                       "/system/firmware/nvidia/ad102-booter-load-570.190.bin");
    const FirmwareNode alternate_booter(turing ? "/system/firmware/nvidia/tu116-booter-load-570.190.bin" : nullptr);
    const FirmwareNode generic_loader(turing ? "/system/firmware/nvidia/tu102-sec2-loader-570.190.bin" : nullptr);
    const FalconBootFiles files{gsp.file(), bootloader.file(), booter.file(), alternate_booter.file(),
                                generic_loader.file()};
    const char *const boot_file = turing ? kTuringBootloaderFile : ampere ? kAmpereBootloaderFile : kAdaBootloaderFile;
    const char *missing = !files.gsp.read ? (turing ? kTuringGspFile : kGspFile) :
                          !files.bootloader.read ? boot_file :
                          !turing && !files.booter.read ? (ampere ? kAmpereBooterFile : kAdaBooterFile) :
                          turing && !files.generic_loader.read ? kTuringLoaderFile : nullptr;
    if (missing)
    {
        report(candidate, {"falcon-firmware-open", G2D_UNSUPPORTED, 0, missing});
        return;
    }
    void *bar = nullptr;
    const bool copy_mappable = boot_falcon_gsp && candidate.bars[0].bytes >= kCopyBarBytes;
    const uint32_t bytes = boot_falcon_gsp ? boot_bar_bytes(copy_mappable ? kCopyBarBytes : kFalconBootBarBytes)
                                          : kFalconProbeBarBytes;
    const G2DStatus mapped = gpu_mmio_map(&candidate, 0, 0, bytes, &bar);
    if (mapped != G2D_OK)
    {
        report(candidate, {"falcon-bar0-map", mapped});
        return;
    }
    const BootRegisters registers{bar, read_bar, write_bar, bytes};
    FalconBootInputs inputs{};
    const BootResult result = boot_falcon(candidate, registers, files, falcon_architecture, inputs,
                                          boot_falcon_gsp ? &session : nullptr, console_reservation);
    report(candidate, result);
    report_pci_state(candidate, "after");
    if (!inputs.firmware.gsp.image.bytes) return;
    const char *const family = turing ? "Turing" : ampere ? "Ampere" : "Ada";
    const char *const format = "gpu nvidia: %s 570.190 gsp=%llu bootloader=%llu sec2=%llu fwsec=%llu "
                               "fwsec-version=%u sec2-version=%u\n";
    const auto &gsp_layout = inputs.firmware.gsp;
    write_serial_fmt(format, family, gsp_layout.image.bytes, gsp_layout.bootloader.bytes,
                     inputs.firmware.booter.image.bytes, inputs.vbios.fwsec.image.bytes,
                     inputs.fwsec_version, inputs.sec2_version);
    graphics_diagnostics_printf(format, family, gsp_layout.image.bytes, gsp_layout.bootloader.bytes,
                                inputs.firmware.booter.image.bytes, inputs.vbios.fwsec.image.bytes,
                                inputs.fwsec_version, inputs.sec2_version);
    if (result.status == G2D_OK && boot_falcon_gsp)
    {
        if (session.pci_woke_d3hot)
            report(candidate, {"falcon-pci-d3hot", G2D_OK, session.pci_restored_bars, nullptr, true});
        const char *const ready = "gpu nvidia: %s GSP active chip=%s%u vram=%llu engine-caps=%x/%x/%x boot-seq=%u\n";
        const char *const chip_prefix = turing ? "TU" : ampere ? "GA" : "AD";
        write_serial_fmt(ready, family, chip_prefix, session.chip_model, result.vram_bytes, result.engine_caps[0],
                         result.engine_caps[1], result.engine_caps[2], session.boot_sequences);
        graphics_diagnostics_printf(ready, family, chip_prefix, session.chip_model, result.vram_bytes,
                                    result.engine_caps[0], result.engine_caps[1], result.engine_caps[2],
                                    session.boot_sequences);
        start_copy(registers, copy_mappable);
    }
}

void worker()
{
    const FirmwareNode gsp("/system/firmware/nvidia/ga102-gsp-570.190.bin");
    const FirmwareNode bootloader("/system/firmware/nvidia/gb202-bootloader-570.190.bin");
    const FirmwareNode fmc("/system/firmware/nvidia/gb202-fmc-570.190.bin");
    const FirmwareFiles files{gsp.file(), bootloader.file(), fmc.file()};
    const char *missing = !files.gsp.read ? kGspFile : !files.bootloader.read ? kBootloaderFile :
                          !files.fmc.read ? kFmcFile : nullptr;
    if (missing)
    {
        report(candidate, {"firmware-open", G2D_UNSUPPORTED, 0, missing});
        return;
    }
    void *bar = nullptr;
    const bool copy_mappable = candidate.bars[0].bytes >= kCopyBarBytes;
    const uint32_t bytes = boot_bar_bytes(copy_mappable ? kCopyBarBytes : kBootBarBytes);
    const G2DStatus mapped = gpu_mmio_map(&candidate, 0, 0, bytes, &bar);
    if (mapped != G2D_OK)
    {
        report(candidate, {"bar0-map", mapped});
        return;
    }
    const BootRegisters registers{bar, read_bar, write_bar, bytes};
    const BootResult result = boot_blackwell(candidate, registers, files, session, console_reservation);
    report(candidate, result);
    report_pci_state(candidate, "after");
    if (result.status != G2D_OK) return;
    if (session.pci_woke_d3hot)
        report(candidate, {"pci-d3hot", G2D_OK, session.pci_restored_bars, nullptr, true});
    if (console_reservation)
    {
        const auto &pages = output.console.pages;
        if (pages.physical < session.console_base ||
            pages.physical - session.console_base >= session.console_bytes ||
            pages.bytes > session.console_bytes - (pages.physical - session.console_base))
        {
            report(candidate, {"scanout-reservation", G2D_UNSUPPORTED, result.detail, nullptr, true});
            return;
        }
    }
    const char *const firmware_format = "gpu nvidia: GSP 570.190 chip=GB%u vram=%llu engine-caps=%x/%x/%x "
                                        "display=gop boot-seq=%u\n";
    write_serial_fmt(firmware_format, session.chip_model, result.vram_bytes, result.engine_caps[0], result.engine_caps[1],
                     result.engine_caps[2], session.boot_sequences);
    graphics_diagnostics_printf(firmware_format, session.chip_model, result.vram_bytes, result.engine_caps[0],
                                result.engine_caps[1], result.engine_caps[2], session.boot_sequences);
    start_copy(registers, copy_mappable);
}

G2DSurfaceView framebuffer_view(const FrameBufferConfig &framebuffer, uint64_t bytes)
{
    const G2DSurfaceDesc desc{framebuffer.horizontal_resolution, framebuffer.vertical_resolution,
                              uint64_t(framebuffer.pixels_per_scan_line) * 4,
                              framebuffer.pixel_format == kRGBR ? G2D_RGBA8888 : G2D_BGRA8888, G2D_ALPHA_STRAIGHT};
    return {desc, framebuffer.frame_buffer, bytes, G2D_ACCESS_READ_WRITE};
}

bool can_probe_falcon_gsp(const GpuPciDevice &device, const FrameBufferConfig &framebuffer, uint64_t physical)
{
    const uint64_t pixels = uint64_t(framebuffer.pixels_per_scan_line) * framebuffer.vertical_resolution;
    if (!framebuffer.frame_buffer || !pixels || pixels > __UINT64_MAX__ / 4) return false;
    ConsoleScanout console{};
    uint64_t reserved = 0;
    return plan_console(device, physical, pixels * 4, false, console, reserved).status == G2D_OK;
}

bool schedule_probe(const GpuPciDevice &pci, void (*entry)(void *))
{
    candidate = pci;
    report(candidate, {"probe-scheduled", G2D_PENDING});
    const int64_t tid = int64_t(create_kernel_worker((void *)entry, nullptr, "nvidia-gsp"));
    if (tid < 0) report(candidate, {"probe-thread", G2D_NO_MEMORY});
    return tid >= 0;
}

void startup_worker(void *)
{
    if (supports_blackwell_pci(candidate.vendor, candidate.device))
        worker();
    else
        falcon_worker();
    __atomic_store_n(&startup_finished, true, __ATOMIC_RELEASE);
}

bool supported_architecture(const GpuPciDevice &pci, GspArchitecture &architecture)
{
    if (supports_blackwell_pci(pci.vendor, pci.device)) architecture = GspArchitecture::Blackwell;
    else if (supports_ada_pci(pci.vendor, pci.device)) architecture = GspArchitecture::Ada;
    else if (supports_ampere_pci(pci.vendor, pci.device)) architecture = GspArchitecture::Ampere;
    else if (supports_turing_pci(pci.vendor, pci.device)) architecture = GspArchitecture::Turing;
    else return false;
    return true;
}

struct DesktopCandidate
{
    GpuPciDevice pci{};
    GspArchitecture architecture{};
    ConsoleScanout console{};
    uint64_t reserved{};
};

bool start_desktop(const FrameBufferConfig &fb, uint64_t physical)
{
    const uint64_t pixels = uint64_t(fb.pixels_per_scan_line) * fb.vertical_resolution;
    if (!fb.frame_buffer || (reinterpret_cast<uintptr_t>(fb.frame_buffer) & 3) || !physical ||
        !fb.horizontal_resolution || !pixels || fb.pixels_per_scan_line < fb.horizontal_resolution ||
        fb.horizontal_resolution > 8192 || fb.vertical_resolution > 8192 ||
        pixels > kMaxScanoutBytes / 4 || pixels > (__UINT64_MAX__ - physical) / 4 ||
        uint64_t(fb.horizontal_resolution) * fb.vertical_resolution > 8U * 1024 * 1024 ||
        (fb.pixel_format != kRGBR && fb.pixel_format != kBGRR))
    {
        write_serial_string("gpu nvidia: desktop selection skipped reason=gop-layout\n");
        return false;
    }

    const uint64_t bytes = pixels * 4, end = physical + bytes;
    DesktopCandidate direct{}, hybrid{};
    GopBarBinding gop{};
    bool supported = false, hybrid_tied = false;
    uint32_t gop_devices = 0, gop_bars = 0;
    for (uint32_t index = 0;; ++index)
    {
        DesktopCandidate next{};
        if (gpu_pci_device(index, &next.pci) != G2D_OK) break;
        // An overlap from another display function also makes a native
        // console claim unsafe, even if that function cannot run this driver.
        const auto &bars = next.pci.bars;
        const uint32_t previous_overlaps = gop_bars;
        for (uint32_t i = 0; i < sizeof(bars) / sizeof(bars[0]); ++i)
        {
            const auto &bar = bars[i];
            if (!bar_overlaps(bar, physical, end)) continue;
            ++gop_bars;
            if (physical >= bar.address && end <= bar.address + bar.bytes)
                gop = {next.pci, i};
        }
        gop_devices += gop_bars != previous_overlaps;
        if (next.pci.vendor == kVendor) report_pci_candidate(next.pci);
        if (!supported_architecture(next.pci, next.architecture)) continue;
        supported = true;
        if (!has_bar(bars[0], kCopyBarBytes) || !has_bar(bars[1], 1) || !has_bar(bars[3], 1))
        {
            report(next.pci, {"desktop-pci-bars", G2D_UNSUPPORTED});
            continue;
        }
        const auto mapping = plan_console(next.pci, physical, bytes, true, next.console, next.reserved);
        if (mapping.status != G2D_OK)
        {
            report(next.pci, mapping);
            continue;
        }
        if (next.console.pages.bytes)
            direct = next;
        else if (!hybrid.pci.cookie || next.architecture < hybrid.architecture)
        {
            hybrid = next;
            hybrid_tied = false;
        }
        else if (next.architecture == hybrid.architecture)
            hybrid_tied = true;
    }
    if (gop_bars != 1) gop = {};
    report_gop_owner(gop, gop_bars);
    if (!supported)
    {
        write_serial_string("gpu nvidia: probe skipped reason=no-supported-pci-device family=gb20x/ad10x/ga10x/tu10x-tu11x\n");
        return false;
    }

    const bool owns_console = direct.pci.cookie && gop_devices == 1;
    if (direct.pci.cookie && !owns_console)
        report(direct.pci, {"desktop-ambiguous-gop", G2D_UNSUPPORTED, gop_devices});
    if (!owns_console && hybrid_tied)
    {
        report(hybrid.pci, {"desktop-multiple-targets", G2D_UNSUPPORTED});
        return false;
    }
    const auto &selected = owns_console ? direct : hybrid;
    if (!selected.pci.cookie) return false;
    output = {framebuffer_view(fb, bytes), selected.console};
    hybrid_gop = owns_console ? GopBarBinding{} : gop;
    console_reservation = selected.reserved;
    install_renderer = boot_falcon_gsp = true;
    falcon_architecture = selected.architecture;
    report(selected.pci, {owns_console ? "desktop-console-target" : "desktop-hybrid-target", G2D_OK,
                          gop_devices});
    // Module init owns this probe. Do not let a slow GSP operation outlive
    // failed init and run after the module's mappings have been released.
    candidate = selected.pci;
    startup_worker(nullptr);
    return true;
}

void restart_worker(void *)
{
    // Self-tests operate on private allocations. The desktop can continue to
    // publish through GOP while the new channels are being configured.
    const auto result = renderer.restart();
    if (result.status != G2D_OK && !renderer.retired()) report(candidate, renderer.stop());
    report(candidate, result);
    __atomic_store_n(&restart_status, int32_t(result.status), __ATOMIC_RELEASE);
}
} // namespace

bool start_nvidia(const FrameBufferConfig &framebuffer, uint64_t physical, bool render)
{
    report_both("gpu nvidia: gop-mode physical=0x%llx width=%u height=%u pitch_pixels=%u format=%u\n",
                physical, framebuffer.horizontal_resolution, framebuffer.vertical_resolution,
                framebuffer.pixels_per_scan_line, unsigned(framebuffer.pixel_format));
    if (render) return start_desktop(framebuffer, physical);
    install_renderer = false;
    hybrid_gop = {};
    console_reservation = 0;
    const uint64_t pixels = uint64_t(framebuffer.pixels_per_scan_line) * framebuffer.vertical_resolution;
    const bool supported_format = framebuffer.pixel_format == kRGBR || framebuffer.pixel_format == kBGRR;
    GpuPciDevice pci{};
    GpuPciDevice selected{};
    GpuPciDevice falcon{};
    GspArchitecture falcon_family{};
    bool multiple_falcon = false;
    for (uint32_t index = 0; gpu_pci_device(index, &pci) == G2D_OK; ++index)
    {
        if (pci.vendor == kVendor) report_pci_candidate(pci);
        GspArchitecture family{};
        if (!supported_architecture(pci, family)) continue;
        if (family != GspArchitecture::Blackwell)
        {
            if (!falcon.cookie || family < falcon_family)
            {
                falcon = pci;
                falcon_family = family;
                multiple_falcon = false;
            }
            else if (family == falcon_family)
                multiple_falcon = true;
            continue;
        }
        if (selected.cookie)
        {
            report(pci, {"multiple-targets", G2D_UNSUPPORTED});
            return false;
        }
        selected = pci;
    }
    if (!selected.cookie)
    {
        if (falcon.cookie)
        {
            if (multiple_falcon || !has_bar(falcon.bars[0], kFalconProbeBarBytes))
            {
                report(falcon, {multiple_falcon ? "falcon-multiple-targets" : "falcon-pci-bars", G2D_UNSUPPORTED});
                return false;
            }
            falcon_architecture = falcon_family;
            boot_falcon_gsp = has_bar(falcon.bars[0], kFalconBootBarBytes) && has_bar(falcon.bars[1], 1) &&
                              has_bar(falcon.bars[3], 1) &&
                              can_probe_falcon_gsp(falcon, framebuffer, physical);
            return schedule_probe(falcon, startup_worker);
        }
        write_serial_string("gpu nvidia: probe skipped reason=no-supported-pci-device family=gb20x/ad10x/ga10x/tu10x-tu11x\n");
        return false;
    }
    if (!has_bar(selected.bars[0], kBootBarBytes) || !has_bar(selected.bars[1], 1) ||
        !has_bar(selected.bars[3], 1))
    {
        report(selected, {"pci-bars", G2D_UNSUPPORTED});
        return false;
    }
    if (!framebuffer.frame_buffer || !physical || !framebuffer.horizontal_resolution ||
        framebuffer.pixels_per_scan_line < framebuffer.horizontal_resolution || !pixels ||
        pixels > kMaxScanoutBytes / 4 || !supported_format ||
        uint64_t(framebuffer.horizontal_resolution) * framebuffer.vertical_resolution > 8U * 1024 * 1024)
    {
        report(selected, {"gop-layout", G2D_UNSUPPORTED});
        return false;
    }
    const uint64_t framebuffer_bytes = pixels * 4;
    ConsoleScanout console{};
    uint64_t reserve = 0;
    const auto mapping = plan_console(selected, physical, framebuffer_bytes, false, console, reserve);
    if (mapping.status != G2D_OK)
    {
        report(selected, mapping);
        return false;
    }

    // The existing display path can start while this task reads the signed
    // firmware and waits for FSP. graphics_gpu_initialize invokes us once.
    return schedule_probe(selected, startup_worker);
}

G2DStatus take_renderer(ReadyRenderer &ready)
{
    if (!__atomic_load_n(&startup_finished, __ATOMIC_ACQUIRE)) return G2D_PENDING;
    ready = prepared;
    return ready.renderer ? G2D_OK : G2D_UNSUPPORTED;
}

bool get_active_gsp(GpuPciDevice &pci, GspSession *&out_session, BootRegisters &io)
{
    if (!__atomic_load_n(&startup_finished, __ATOMIC_ACQUIRE) || !gsp_active || !session.can_submit())
        return false;
    pci         = candidate;
    out_session = &session;
    io          = active_registers;
    return true;
}

bool start_display_restart()
{
    if (!renderer.can_restart()) return false;
    __atomic_store_n(&restart_status, G2D_PENDING, __ATOMIC_RELAXED);
    return schedule_probe(candidate, restart_worker);
}

G2DStatus display_restart_status()
{
    return G2DStatus(__atomic_load_n(&restart_status, __ATOMIC_ACQUIRE));
}
} // namespace gpu::nvidia

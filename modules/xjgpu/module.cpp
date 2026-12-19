#include <errno.h>
#include <graphics/diagnostic_log.h>
#include <graphics/gpu_host.h>
#include <graphics/gpu_platform.h>

extern void write_serial_fmt(const char *format, ...);

namespace {
const GpuHostServices *host;

const GpuHostServices *services()
{
    return __atomic_load_n(&host, __ATOMIC_ACQUIRE);
}
} // namespace

extern "C" int dlmain()
{
    // PCI enumeration is read-only. The display owner decides when it is safe
    // to take over an adapter from the firmware.
    GpuPciDevice device{};
    unsigned     count = 0;
    while (gpu_pci_device(count, &device) == G2D_OK)
    {
        write_serial_fmt("gpu module: PCI %04x:%02x:%02x.%u vendor=%04x device=%04x\n",
                         unsigned(device.segment), unsigned(device.bus), unsigned(device.slot),
                         unsigned(device.function), unsigned(device.vendor), unsigned(device.device));
        ++count;
    }
    write_serial_fmt("gpu module: %u PCI display device(s)\n", count);
    return 0;
}

extern "C" int xj380_gpu_bind_host(const GpuHostServices *value)
{
    if (!value || value->version != GpuHostServices::abi_version || value->bytes != sizeof(GpuHostServices) ||
        !value->surface_wrap || !value->surface_describe || !value->execute || !value->fill_rect ||
        !value->register_driver || !value->register_display || !value->register_image_capture ||
        !value->register_render || !value->perf_begin || !value->perf_end ||
        !value->cadence_requested || !value->cadence_latched || !value->cadence_record || !value->diagnostics ||
        !value->sha256)
        return -EINVAL;

    const GpuHostServices *expected = nullptr;
    if (__atomic_compare_exchange_n(&host, &expected, value, false, __ATOMIC_RELEASE, __ATOMIC_RELAXED) ||
        expected == value)
        return 0;
    return -EBUSY;
}

G2DStatus g2d_surface_wrap(G2DSurfaceView *view, const G2DSurfaceDesc *desc, void *pixels, uint64_t bytes,
                           uint32_t access)
{
    const auto *current = services();
    return current ? current->surface_wrap(view, desc, pixels, bytes, access) : G2D_UNSUPPORTED;
}

G2DStatus g2d_surface_describe(const G2DSurface *surface, G2DSurfaceDesc *desc)
{
    const auto *current = services();
    return current ? current->surface_describe(surface, desc) : G2D_UNSUPPORTED;
}

G2DStatus g2d_execute(const G2DOperation *operation)
{
    const auto *current = services();
    return current ? current->execute(operation) : G2D_UNSUPPORTED;
}

G2DStatus g2d_fill_rect(G2DSurfaceView *dst, const G2DRect *rect, G2DColor color)
{
    const auto *current = services();
    return current ? current->fill_rect(dst, rect, color) : G2D_UNSUPPORTED;
}

G2DStatus g2d_register_driver3(const G2DDriverDesc *desc, const G2DDriverOps3 *ops, void *context)
{
    const auto *current = services();
    return current ? current->register_driver(desc, ops, context) : G2D_UNSUPPORTED;
}

G2DStatus g2d_register_display(void *context, const G2DDisplayOps *ops)
{
    const auto *current = services();
    return current ? current->register_display(context, ops) : G2D_UNSUPPORTED;
}

G2DStatus g2d_register_image_capture(void *context, const G2DImageOps *ops)
{
    const auto *current = services();
    return current ? current->register_image_capture(context, ops) : G2D_UNSUPPORTED;
}

G2DStatus gfx_render_register(void *device, GfxRenderCallback callback, const GpuPciDevice *pci,
                             uint32_t abi_version, uint32_t request_size)
{
    const auto *current = services();
    return current ? current->register_render(device, callback, pci, abi_version, request_size) : G2D_UNSUPPORTED;
}

GraphicsPerfStamp graphics_perf_begin(GraphicsPerfStage stage)
{
    const auto *current = services();
    return current ? current->perf_begin(stage) : GraphicsPerfStamp{};
}

void graphics_perf_end(GraphicsPerfStage stage, GraphicsPerfStamp stamp, uint64_t bytes, bool success)
{
    if (const auto *current = services()) current->perf_end(stage, stamp, bytes, success);
}

uint8_t graphics_cadence_policy_requested()
{
    const auto *current = services();
    return current ? current->cadence_requested() : 0;
}

void graphics_cadence_policy_latched(uint8_t policy, uint64_t fence)
{
    if (const auto *current = services()) current->cadence_latched(policy, fence);
}

void graphics_cadence_callback_record(uint64_t begin, uint64_t end, bool submit, uint8_t policy)
{
    if (const auto *current = services()) current->cadence_record(begin, end, submit, policy);
}

void graphics_diagnostics_printf(const char *format, ...)
{
    const auto *current = services();
    if (!current) return;
    va_list args;
    va_start(args, format);
    current->diagnostics(format, args);
    va_end(args);
}

extern "C" int mbedtls_sha256(const unsigned char *data, __SIZE_TYPE__ bytes, unsigned char *digest, int sha224)
{
    const auto *current = services();
    return current ? current->sha256(data, bytes, digest, sha224) : -ENOSYS;
}

#pragma once

#include <graphics/accel2d_display.h>
#include <graphics/accel2d_driver3.h>
#include <graphics/accel2d_image.h>
#include <graphics/cadence_policy.h>
#include <graphics/perf.h>
#include <graphics/render_device.h>
#include <stdarg.h>

// The desktop owns the 2D service and tracing. Raw device operations are
// available without a desktop host. A bound host lives until shutdown.
struct GpuHostServices
{
    static constexpr uint32_t abi_version = 1;
    uint32_t                  version, bytes;
    decltype(&g2d_surface_wrap)      surface_wrap;
    decltype(&g2d_surface_describe)  surface_describe;
    decltype(&g2d_execute)           execute;
    decltype(&g2d_fill_rect)         fill_rect;
    decltype(&g2d_register_driver3)  register_driver;
    decltype(&g2d_register_display)  register_display;
    decltype(&g2d_register_image_capture) register_image_capture;
    decltype(&gfx_render_register) register_render;
    decltype(&graphics_perf_begin)   perf_begin;
    decltype(&graphics_perf_end)     perf_end;
    decltype(&graphics_cadence_policy_requested) cadence_requested;
    decltype(&graphics_cadence_policy_latched)   cadence_latched;
    decltype(&graphics_cadence_callback_record)  cadence_record;
    void (*diagnostics)(const char *format, va_list args);
    int (*sha256)(const unsigned char *data, __SIZE_TYPE__ bytes, unsigned char *digest, int sha224);
};

extern "C" int xj380_gpu_bind_host(const GpuHostServices *services);

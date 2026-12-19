// SPDX-License-Identifier: Apache-2.0
#pragma once

#include <graphics/accel2d.h>
#include <stdint.h>

#define GFX_RENDER_ABI_VERSION 3U

// Original kernel/module bridge, independent of the Linux ioctl representation.
// The core owns per-open contexts, handles, copied commands and backing frames.
// All device callbacks run on the existing G2D worker; the backend owns the PCI
// function, resource-ID namespace, transport, reset and display throughout.
enum GfxRenderOperation : uint32_t
{
    GFX_RENDER_OPEN = 1,
    GFX_RENDER_CLOSE,
    GFX_RENDER_CAPS,
    GFX_RENDER_CREATE,
    GFX_RENDER_DESTROY,
    GFX_RENDER_TRANSFER,
    GFX_RENDER_SUBMIT,
    GFX_RENDER_ATTACH,
    GFX_RENDER_DETACH,
    GFX_RENDER_UNREF,
    GFX_RENDER_BARRIER
};

struct GfxRenderResource
{
    uint32_t target, format, bind, width, height, depth, array_size, last_level, samples, flags;
    uint32_t bytes, stride;
};

struct GfxRenderBox
{
    uint32_t x, y, z, width, height, depth;
};

struct GfxRenderRequest
{
    uint32_t          abi_version, struct_size;
    uint32_t          operation, context, resource, capset;
    uint32_t          capset_version, capset_mask;
    uint64_t          generation;
    GfxRenderResource desc;
    const uint64_t   *pages;
    uint32_t          page_count;
    GfxRenderBox      box;
    uint32_t          level, offset, stride, layer_stride, to_host;
    void             *data;
    uint32_t          bytes;
};

typedef G2DStatus (*GfxRenderCallback)(void *, GfxRenderRequest *);
struct GpuPciDevice;

// One boot-lived backend. Registration publishes a render-only devfs endpoint;
// it never acquires a PCI device or changes the compositor's backend selection.
extern "C" G2DStatus gfx_render_register(void *device, GfxRenderCallback callback, const GpuPciDevice *pci,
                                         uint32_t abi_version, uint32_t request_size);

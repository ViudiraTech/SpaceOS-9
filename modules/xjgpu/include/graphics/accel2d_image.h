// SPDX-License-Identifier: Apache-2.0
#pragma once

#include <graphics/accel2d_queue.h>

#define G2D_IMAGE_ABI_VERSION 1U
#define G2D_IMAGE_Y_INVERTED  1U

// Trusted kernel/module input, never a user handle or DMA address. The caller
// must own the source resource until capture returns. The identity and device
// generation must be verified by the backend before accessing that resource.
typedef struct G2DImageSource
{
    uint32_t       abi_version, struct_size;
    void          *device;
    uint64_t       generation;
    uint32_t       resource, flags;
    G2DSurfaceDesc desc;
} G2DImageSource;

typedef struct G2DImageOps
{
    uint32_t abi_version, struct_size;
    // Synchronous private GPU copy, on the permanent FIFO worker. Success
    // returns an ordinary driver-owned object, with no borrowed source refs.
    // Failure leaves *object null and must retire/quarantine partial DMA work.
    G2DStatus (*capture)(void *context, const G2DImageSource *source, void **object);
} G2DImageOps;

#ifdef __cplusplus
extern "C" {
#endif

// Optional extension of an already registered native-batch driver. Older 2D
// drivers retain their ABI and do not advertise capture accidentally.
G2DStatus g2d_register_image_capture(void *context, const G2DImageOps *ops);
// Blocking task-context operations; never call from the G2D worker. Capture
// publishes an immutable GPU snapshot only after its device copy completes.
// CPU pixel storage is allocated only on explicit readback or CPU fallback.
G2DStatus g2d_capture_image(const G2DImageSource *source, G2DSurface **surface);
G2DStatus g2d_readback_image(G2DSurface *surface);
// G2D_IMAGE_LOST confirms that the executor can no longer find the pixels.
// A failed transfer from an existing device object keeps its original status.
G2DStatus g2d_readback_image_checked(G2DSurface *surface);
// Copy a rectangle into a packed CPU surface without materializing or
// modifying the original. The caller releases the returned surface.
G2DStatus g2d_readback_image_region(G2DSurface *surface, const G2DRect *rect, G2DSurface **result);

#ifdef __cplusplus
}
#endif

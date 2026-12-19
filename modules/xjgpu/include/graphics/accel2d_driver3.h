#pragma once

#include <graphics/accel2d_driver.h>

#define G2D_DRIVER_ABI_VERSION_3  3U
#define G2D_DEVICE_CACHE_BYTES    (128ULL * 1024 * 1024)
#define G2D_DEVICE_CACHE_SURFACES 256U
#define G2D_UPLOAD_MAX_REGIONS   8U

// ABI 3 keeps ABI 2's private storage and exact pixel contracts. The nested single-operation
// table is ABI 2. A native batch must execute in order, including all read-after-write barriers.
typedef struct G2DDriverOps3
{
    uint32_t     abi_version, struct_size;
    G2DDriverOps single;
    // OK/PENDING accepts the entire immutable array through its fence. Any other return rejects
    // ALL operations without writes or retained references. No CPU pixel pointers are passed.
    G2DStatus (*submit_batch)(void *context, const G2DDriverOperation *operations, uint32_t count,
                              G2DDriverFence ticket);
    // Optional size-versioned extension. Upload only the half-open rectangle from a complete CPU
    // Surface view; the driver must consume the borrow synchronously. Older ABI 3 tables omit it.
    G2DStatus (*upload_region)(void *context, void *surface, const G2DSurfaceView *source,
                               const G2DRect *region);
    // Optional tail callback. Upload 1..G2D_UPLOAD_MAX_REGIONS half-open rectangles from the
    // complete CPU view. Consume all borrows and finish every transfer before returning OK.
    // Failure invalidates the resident version. Report a timeout or device loss when DMA
    // may still be active so the caller quiesces before reusing or reclaiming storage.
    G2DStatus (*upload_regions)(void *context, void *surface, const G2DSurfaceView *source,
                                const G2DRect *regions, uint32_t count);
} G2DDriverOps3;

typedef struct G2DDeviceStats
{
    uint64_t cache_hits, cache_misses, cache_evictions;
    uint64_t uploads, upload_bytes, downloads, download_bytes;
    uint64_t native_batches, native_commands;
    uint64_t resident_bytes;
    uint32_t resident_surfaces;
} G2DDeviceStats;

#ifdef __cplusplus
extern "C" {
#endif

// desc uses ABI 3; single uses ABI 2. Successful registration enables bounded cross-batch caching.
G2DStatus g2d_register_driver3(const G2DDriverDesc *desc, const G2DDriverOps3 *ops, void *context);
// Explicit cache reclamation, in ordinary task context. BUSY while a device operation owns resources.
G2DStatus g2d_trim_device_cache(void);
G2DStatus g2d_device_stats(G2DDeviceStats *stats);

#ifdef __cplusplus
}
#endif

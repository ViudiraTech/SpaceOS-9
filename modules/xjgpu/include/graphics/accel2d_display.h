#pragma once

#include <graphics/accel2d_driver3.h>

#define G2D_DISPLAY_ABI_VERSION 1U
#define G2D_DISPLAY_MAX_REGIONS G2D_MAX_DAMAGE_REGIONS
// Published by the core after it accepts present_regions. The renderer
// descriptor continues to use the drawing capability bits only.
#define G2D_CAP_PRESENT_REGIONS (1ULL << 32)

// Optional display extension for the currently registered ABI 3 renderer. A display owns
// its scanout storage: it must copy the source and wait for that copy before returning OK.
// It must never keep the source object, even while the copied image remains on screen.
// BUSY is retryable only if no outstanding work can access the source and the
// display remains usable. By default the core supplies full damage on retry
// because private scanout storage can have changed. Lost or ambiguous state must report
// DEVICE_LOST or TIMED_OUT so the core quiesces before releasing resources.
typedef struct G2DDisplayOps
{
    uint32_t abi_version, struct_size;
    G2DStatus (*present)(void *context, void *source, const G2DSurfaceDesc *desc);
    // Optional size-versioned extension. damage is a half-open union since the last
    // successfully presented content version, or the full Surface after a source switch
    // or when history is unavailable.
    G2DStatus (*present_damage)(void *context, void *source, const G2DSurfaceDesc *desc,
                                const G2DRect *damage);
} G2DDisplayOps;

// Pass &display with display.struct_size = sizeof(G2DDisplayRegionOps).
// A region-aware owner receives 1..G2D_DISPLAY_MAX_REGIONS half-open rectangles
// in one call and retires every copy before returning OK. The list is borrowed
// for the call. Legacy kernels still use the embedded display table.
typedef struct G2DDisplayRegionOps
{
    G2DDisplayOps display;
    G2DStatus (*present_regions)(void *context, void *source, const G2DSurfaceDesc *desc,
                                 const G2DRect *regions, uint32_t count);
} G2DDisplayRegionOps;

// Optional tail for a region-aware display whose BUSY paths leave all
// scanout pixels untouched and queue no writes. The owner must revalidate
// that the same output is bound before accepting a retry.
#define G2D_DISPLAY_BUSY_PRESERVES_SCANOUT (1U << 0)
typedef struct G2DDisplayRegionOps2
{
    G2DDisplayRegionOps region;
    uint32_t flags;
} G2DDisplayRegionOps2;

// Optional tail of the ABI 3 driver table. Pass &driver with
// driver.struct_size = sizeof(G2DDriverDisplayOps3). The core copies both
// tables and publishes them under a single executor acquisition.
// Older kernels ignore this tail and still accept g2d_register_display().
typedef struct G2DDriverDisplayOps3
{
    G2DDriverOps3 driver;
    const G2DDisplayOps *display;
} G2DDriverDisplayOps3;

#ifdef __cplusplus
extern "C" {
#endif

G2DStatus g2d_register_display(void *context, const G2DDisplayOps *ops);
// Ordered presentation for concurrent producers. The queue retains the Surface and dependency
// fences; callers may release their references immediately after acceptance. The display uses
// the version produced by prior FIFO work. It is bound to the current renderer generation.
// Cancellation is effective only before the callback starts. A BUSY completion
// retires this job without confirming display; the caller can submit again.
// A device fault waits for successful quiesce before releasing reservations.
// Its completion fence has zero rendering commands; display copies are not rendering counters.
G2DStatus g2d_submit_present(G2DSurface *surface, G2DFence *const *dependencies, uint32_t dependency_count,
                             G2DFence **completion);
// Synchronous, serialized with rendering, registration and cache eviction. BUSY means
// queued work, another executor or a CPU lease prevents admission, or the
// device returned a retryable refusal under the callback contract above.
// A successful present has consumed this version, but does not promise vertical blank.
// A failed device operation quiesces before reclamation; failed quiesce pins the cache.
G2DStatus g2d_present_surface(G2DSurface *surface);
// Atomic snapshot of drawing capabilities and any accepted display extension.
// Zero if absent, disabled or quarantined. Not a device lease.
uint64_t  g2d_driver_capabilities(void);

#ifdef __cplusplus
}
#endif

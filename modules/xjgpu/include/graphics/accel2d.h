#pragma once

#include <stdint.h>

// Kernel/module C API, not a user ABI. Formats name bytes in increasing address order.
#define G2D_API_VERSION 2U
#define G2D_MAX_DAMAGE_REGIONS 8U

typedef enum G2DStatus
{
    G2D_OK                = 0,
    G2D_PENDING           = 1,
    G2D_INVALID           = -1,
    G2D_UNSUPPORTED       = -2,
    G2D_NO_MEMORY         = -3,
    G2D_BUSY              = -4,
    G2D_DEVICE_LOST       = -5,
    G2D_TIMED_OUT         = -6,
    G2D_CANCELLED         = -7,
    G2D_DEPENDENCY_FAILED = -8,
    G2D_BAD_CONTEXT       = -9,
    G2D_IMAGE_LOST        = -10 // Neither a CPU copy nor a retained device object contains the pixels.
} G2DStatus;

typedef enum G2DFormat
{
    G2D_RGBA8888 = 1,
    G2D_BGRA8888 = 2
} G2DFormat;

typedef enum G2DAlphaMode
{
    G2D_ALPHA_STRAIGHT = 1,
    G2D_ALPHA_OPAQUE   = 2
} G2DAlphaMode;

typedef enum G2DAccess
{
    G2D_ACCESS_READ       = 1,
    G2D_ACCESS_WRITE      = 2,
    G2D_ACCESS_READ_WRITE = 3
} G2DAccess;

typedef struct G2DColor
{
    uint8_t r, g, b, a;
} G2DColor;

// All rectangles are half-open. Signed origins are clipped without signed overflow.
typedef struct G2DRect
{
    int32_t  x, y;
    uint32_t width, height;
} G2DRect;

typedef struct G2DSurfaceDesc
{
    uint32_t width, height;
    uint64_t stride_bytes;
    uint32_t format, alpha_mode;
} G2DSurfaceDesc;

// A synchronous borrow, not a retained resource or a DMA address. Never queue a view.
typedef struct G2DSurfaceView
{
    G2DSurfaceDesc desc;
    void          *pixels;
    uint64_t       bytes;
    uint32_t       access;
} G2DSurfaceView;

typedef struct G2DSurface G2DSurface;

// A map is a move-only lease by convention: do not copy it or end it twice.
typedef struct G2DSurfaceMap
{
    G2DSurfaceView view;
    G2DSurface    *surface;
    uint64_t       content_version;
} G2DSurfaceMap;

typedef enum G2DOperationType
{
    G2D_OP_FILL      = 1,
    G2D_OP_BLIT      = 2,
    G2D_OP_COMPOSITE = 3
} G2DOperationType;

typedef enum G2DCopyMode
{
    G2D_COPY_RGBA           = 0,
    G2D_COPY_ALPHA_TEST     = 1, // Copy only when source alpha > alpha_threshold.
    G2D_COPY_RGB_ZERO_ALPHA = 2, // Preserve the compositor's BGR framebuffer reserved-byte behavior.
    G2D_COPY_RGB_OPAQUE     = 3  // Replace ignored source alpha with 255 on the sheet canvas.
} G2DCopyMode;

typedef enum G2DBlendMode
{
    G2D_BLEND_SOURCE_OVER     = 0,
    G2D_BLEND_LEGACY_SHEET    = 1, // Alpha endpoints special-cased; partial RGB uses >> 8, keeps dst alpha.
    G2D_BLEND_LEGACY_COVERAGE = 2, // LCD_AlphaBlend(src, dst, src.a), including the second alpha factor.
    G2D_BLEND_LEGACY_PEEK     = 3, // Always uses >> 8, including alpha endpoints; keeps dst alpha.
    // Private sheet canvas only. Its ordinary alpha values are 0 and 255.
    // Non-fixed translucent layers mark them as 1 and 254 during composition.
    G2D_BLEND_LEGACY_SHEET_MASK = 4,
    // Blend Peek only on the two marked values and restore ordinary alpha.
    G2D_BLEND_LEGACY_PEEK_RESOLVE = 5
} G2DBlendMode;

typedef struct G2DOperation
{
    uint32_t              type, mode;
    G2DSurfaceView       *dst;
    const G2DSurfaceView *src;
    G2DRect               rect; // Destination rectangle for fill; source rectangle for blit/composite.
    int32_t               dst_x, dst_y;
    G2DColor              color;
    uint32_t              alpha_threshold;
} G2DOperation;

#ifdef __cplusplus
extern "C" {
#endif

G2DStatus g2d_surface_wrap(G2DSurfaceView *view, const G2DSurfaceDesc *desc, void *pixels, uint64_t bytes,
                           uint32_t access);
G2DStatus g2d_view_init_packed(G2DSurfaceView *view, void *pixels, uint32_t width, uint32_t height, uint32_t format,
                               uint32_t access);
G2DStatus g2d_surface_create(const G2DSurfaceDesc *desc, G2DSurface **surface);
void      g2d_surface_retain(G2DSurface *surface);
void      g2d_surface_release(G2DSurface *surface);
G2DStatus g2d_cpu_begin(G2DSurface *surface, uint32_t access, G2DSurfaceMap *map);
// A write map publishes the entire surface when dirty == NULL; an empty rect publishes no change.
G2DStatus g2d_cpu_end(G2DSurfaceMap *map, const G2DRect *dirty);
// Publish up to G2D_MAX_DAMAGE_REGIONS in one content version. An empty list publishes no change.
// An invalid list leaves a write lease open for retry. Read leases ignore the damage list.
G2DStatus g2d_cpu_end_regions(G2DSurfaceMap *map, const G2DRect *regions, uint32_t count);
uint64_t  g2d_surface_content_version(const G2DSurface *surface);
G2DStatus g2d_surface_describe(const G2DSurface *surface, G2DSurfaceDesc *desc);

// Borrowed views remain synchronous and always CPU. Never queued, even with a registered driver.
G2DStatus g2d_query_cpu(const G2DOperation *operation);
G2DStatus g2d_execute(const G2DOperation *operation);
G2DStatus g2d_fill_rect(G2DSurfaceView *dst, const G2DRect *rect, G2DColor color);
G2DStatus g2d_blit(G2DSurfaceView *dst, int32_t dst_x, int32_t dst_y, const G2DSurfaceView *src, const G2DRect *rect,
                   uint32_t mode, uint32_t alpha_threshold);
G2DStatus g2d_composite(G2DSurfaceView *dst, int32_t dst_x, int32_t dst_y, const G2DSurfaceView *src,
                        const G2DRect *rect, uint32_t mode);
// Exact integer LCD_AlphaBlend reference, also used by the font compatibility entry point.
G2DColor  g2d_blend_coverage(G2DColor foreground, G2DColor background, uint8_t coverage);

#ifdef __cplusplus
}
#endif

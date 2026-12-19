#pragma once

#include <graphics/accel2d_queue.h>

// ABI 1 was a reserved, always-rejected contract. ABI 2 uses private device storage and CPU shadows.
#define G2D_DRIVER_ABI_VERSION 2U
#define G2D_CAP_FILL           (1ULL << 0)
#define G2D_CAP_BLIT           (1ULL << 1)
#define G2D_CAP_COMPOSITE      (1ULL << 2)
#define G2D_CAP_PEEK_MASK      (1ULL << 3)

typedef struct G2DDriverFence
{
    uint64_t device_generation;
    uint64_t sequence;
} G2DDriverFence;

typedef struct G2DDriverOperation
{
    uint32_t struct_size;
    uint32_t type, mode;
    void    *dst;
    void    *src;
    G2DRect  rect;
    int32_t  dst_x, dst_y;
    G2DColor color;
    uint32_t alpha_threshold;
} G2DDriverOperation;

typedef struct G2DDriverDesc
{
    uint32_t    abi_version, struct_size;
    const char *name;
    uint64_t    capabilities;
} G2DDriverDesc;

typedef struct G2DDriverOps
{
    uint32_t abi_version, struct_size;
    // Pure exact-semantic query, including format, mode, pitch, clipping and same-surface overlap.
    G2DStatus (*query_op)(void *context, const G2DCommand *command);
    // Private device allocation; it must not alias any managed CPU pixels. Failure sets *object to NULL.
    G2DStatus (*create_surface)(void *context, const G2DSurfaceDesc *desc, void **object);
    void (*release_surface)(void *context, void *object);
    // Synchronous transfers. Never retain a host view, descriptor, or CPU pixel pointer after return.
    G2DStatus (*upload)(void *context, void *object, const G2DSurfaceView *host);
    // Copy the device rectangle to a tight staging surface at (0, 0). Failure may modify staging only.
    G2DStatus (*download)(void *context, void *object, const G2DRect *rect, G2DSurfaceView *staging);
    // One operation per device submission in phase two. OK/PENDING accepts the supplied unique ticket.
    // Every other result rejects without writes or retained references. Pointers stay valid until completion.
    G2DStatus (*submit)(void *context, const G2DDriverOperation *operation, G2DDriverFence ticket);
    G2DStatus (*poll_fence)(void *context, G2DDriverFence ticket);
    // OK proves ALL accepted work is stopped, including failed/timed-out work. Required before reclamation.
    G2DStatus (*quiesce)(void *context);
} G2DDriverOps;

#ifdef __cplusplus
extern "C" {
#endif

// One backend. Function tables and name are copied. Module/context lifetime lasts through successful unregister.
G2DStatus g2d_register_driver(const G2DDriverDesc *desc, const G2DDriverOps *ops, void *context);
// On entry to the execution gate, disables new dispatch. BUSY requires keeping callbacks/context alive and retrying.
G2DStatus g2d_unregister_driver(void *context);

#ifdef __cplusplus
}
#endif

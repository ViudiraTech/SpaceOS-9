#pragma once

#include <graphics/accel2d.h>

#define G2D_MAX_QUEUED_BATCHES 64U
#define G2D_MAX_COMMANDS       128U
#define G2D_MAX_DEPENDENCIES   16U
#define G2D_DEVICE_TIMEOUT_NS  1000000000ULL

// Only managed resources may outlive a submit call. Commands are copied before publication.
typedef struct G2DCommand
{
    uint32_t    struct_size;
    uint32_t    type, mode;
    G2DSurface *dst;
    G2DSurface *src;
    G2DRect     rect;
    int32_t     dst_x, dst_y;
    G2DColor    color;
    uint32_t    alpha_threshold;
} G2DCommand;

typedef struct G2DFence G2DFence;

typedef enum G2DFenceState
{
    G2D_FENCE_QUEUED         = 0,
    G2D_FENCE_RUNNING        = 1,
    G2D_FENCE_DEVICE_PENDING = 2,
    G2D_FENCE_QUIESCING      = 3,
    G2D_FENCE_COMPLETE       = 4
} G2DFenceState;

typedef struct G2DFenceInfo
{
    uint64_t sequence;
    int32_t  status, device_status;
    uint32_t state, command_count, completed_commands;
    uint32_t cpu_commands, device_commands, cancel_requested;
} G2DFenceInfo;

typedef struct G2DQueueStats
{
    uint64_t submitted, completed, cancelled, dependency_failures;
    uint64_t cpu_commands, device_commands, fallbacks, device_faults, device_timeouts, quiesce_failures;
    uint32_t queued_batches;
} G2DQueueStats;

#ifdef __cplusplus
extern "C" {
#endif

// Kernel task context, interrupts and scheduling enabled. Starts one boot-lived worker lazily.
G2DStatus g2d_runtime_start(void);
// Success means accepted; the returned fence owns a reference. Rejection has no pixel side effects.
// Dependencies must be previously returned, retained fences; failed dependencies skip the entire batch.
G2DStatus g2d_submit(const G2DCommand *commands, uint32_t count, G2DFence *const *dependencies,
                     uint32_t dependency_count, G2DFence **completion);
// Frame boundary: cancellation is effective only before execution starts. A native driver may
// execute the entire ordered frame with one fence. CPU shadows publish only after all device
// readbacks succeed; a device fault replays the uncommitted frame from the unchanged CPU checkpoint.
// CPU fallback still holds every surface reservation through completion. Borrowed views are invalid.
G2DStatus g2d_submit_frame(const G2DCommand *commands, uint32_t count, G2DFence *const *dependencies,
                           uint32_t dependency_count, G2DFence **completion);
void      g2d_fence_retain(G2DFence *fence);
void      g2d_fence_release(G2DFence *fence);
G2DStatus g2d_fence_poll(const G2DFence *fence);
G2DStatus g2d_fence_info(const G2DFence *fence, G2DFenceInfo *info);
// Timeout is relative; expiry does not cancel work. Zero is a nonblocking poll.
G2DStatus g2d_fence_wait(G2DFence *fence, uint64_t timeout_ns);
// Command-boundary cancellation: completed commands remain published. Does not release the caller's ref.
// Frames return BUSY once execution has started and must complete or recover as a whole.
G2DStatus g2d_fence_cancel(G2DFence *fence);
G2DStatus g2d_cpu_wait_begin(G2DSurface *surface, uint32_t access, G2DSurfaceMap *map, uint64_t timeout_ns);
// Bounded service step, also used by deterministic host tests. Production callbacks run only on
// the boot-lived worker: other tasks return BUSY. No callbacks execute under metadata locks.
G2DStatus g2d_service(void);
G2DStatus g2d_queue_stats(G2DQueueStats *stats);

#ifdef __cplusplus
}
#endif

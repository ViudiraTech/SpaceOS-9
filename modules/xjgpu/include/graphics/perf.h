#pragma once

#include <graphics/perf_abi.h>

struct GraphicsPerfStamp
{
    uint64_t session, started_ns;
};

struct PaintBatchCompletion;

struct GraphicsPerfPaintSnapshot
{
    uint64_t session, owner_pid;
    uint64_t native_batches, seeded_batches, partial_batches, cpu_publications;
    uint64_t fills, blits, composites, device_commands;
    uint64_t composed_presents;
};

// These calls allocate nothing and perform no I/O. Call only outside sheet,
// dock, queue and driver metadata spin locks. Disabled sampling reads no clock.
GraphicsPerfStamp graphics_perf_begin(GraphicsPerfStage stage);
void graphics_perf_end(GraphicsPerfStage stage, GraphicsPerfStamp stamp, uint64_t bytes = 0, bool success = true);
// Discard a probe that discovered no work for this stage. Consumes the stamp;
// a probe from a stopped/replaced session cannot change the next session.
void graphics_perf_cancel(GraphicsPerfStage stage, GraphicsPerfStamp stamp);
void graphics_perf_commands(GraphicsPerfStamp stamp, uint64_t device, uint64_t cpu);
// Count a completed presentation of a device-composed scene in this session.
void graphics_perf_composed_present(GraphicsPerfStamp stamp);
bool graphics_perf_start(uint64_t capabilities, uint64_t owner_pid = 0);
bool graphics_perf_stop(uint64_t capabilities, GraphicsPerfPaintSnapshot *paint = nullptr);
// Associate the submission with the owning process and current session before
// sending work. Count it after publishing the completed image to the window.
uint64_t graphics_perf_paint_session(uint64_t owner_pid);
void graphics_perf_paint_published(uint64_t session, const PaintBatchCompletion *native);
bool graphics_perf_enabled();
void graphics_perf_snapshot(GraphicsPerfSnapshot *snapshot);
void graphics_perf_output(uint32_t width, uint32_t height, uint32_t vendor, uint32_t device, uint64_t capabilities);
void graphics_perf_set_renderer(uint32_t vendor, uint32_t device);
void graphics_perf_initialize(uint32_t width, uint32_t height);
void graphics_perf_service();
void graphics_perf_expire(uint64_t now);

// An early return is a failed attempt unless finish() records its outcome.
// Asynchronous lifetimes use a retained Stamp instead of retaining this scope.
class GraphicsPerfScope {
  public:
    explicit GraphicsPerfScope(GraphicsPerfStage stage) : stage_(stage), stamp_(graphics_perf_begin(stage)) {}
    ~GraphicsPerfScope()
    {
        finish(false);
    }
    void finish(bool success = true, uint64_t bytes = 0)
    {
        graphics_perf_end(stage_, stamp_, bytes, success);
        stamp_ = {};
    }
    void cancel()
    {
        graphics_perf_cancel(stage_, stamp_);
        stamp_ = {};
    }
    GraphicsPerfScope(const GraphicsPerfScope &)            = delete;
    GraphicsPerfScope &operator=(const GraphicsPerfScope &) = delete;

  private:
    GraphicsPerfStage stage_;
    GraphicsPerfStamp stamp_;
};

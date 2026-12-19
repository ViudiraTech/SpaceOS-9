#pragma once

#include <stdint.h>

#define GRAPHICS_PERF_ABI_VERSION 1U
#define GRAPHICS_PERF_BUCKETS     12U
#define GRAPHICS_PERF_OVERFLOW_NS (~uint64_t(0))

// /dev/gfxperf: a read returns one complete, pointer-free snapshot. Writes are
// exactly "start\n" or "stop\n". This device changes diagnostics only.
enum GraphicsPerfStage
{
    GFXPERF_APP_CALL,
    GFXPERF_SNAPSHOT,
    GFXPERF_COMPOSE,
    GFXPERF_SOURCE,
    GFXPERF_SUBMIT,
    GFXPERF_RENDER_FENCE,
    GFXPERF_CHECKPOINT,
    GFXPERF_PUBLISH,
    GFXPERF_FBDEV,
    GFXPERF_MIRROR,
    GFXPERF_PRESENT_FENCE,
    GFXPERF_INTEL_UPLOAD,
    GFXPERF_INTEL_DOWNLOAD,
    GFXPERF_INTEL_SYNC,
    GFXPERF_INTEL_PRESENT,
    GFXPERF_INTEL_COPY,
    GFXPERF_INTEL_FLIP,
    GFXPERF_STAGE_COUNT
};

struct GraphicsPerfSample
{
    uint64_t started, count, failures, total_ns, max_ns, bytes;
    // Upper bounds: 0.25, 0.5, 1, 2, 4, 8, 16, 32, 64, 128, 256 ms,
    // then an unbounded overflow bucket. These are elapsed wall times.
    uint64_t histogram[GRAPHICS_PERF_BUCKETS];
};

struct GraphicsPerfSnapshot
{
    uint32_t           abi_version, struct_size;
    uint64_t           session, started_ns, stopped_ns;
    uint64_t           device_commands, cpu_commands;
    uint64_t           capabilities;
    uint32_t           width, height, vendor, device;
    uint32_t           active, reserved;
    GraphicsPerfSample stages[GFXPERF_STAGE_COUNT];
};

static inline const char *graphics_perf_stage_name(uint32_t stage)
{
    switch (stage)
    {
    case GFXPERF_APP_CALL: return "app-call";
    case GFXPERF_SNAPSHOT: return "snapshot";
    case GFXPERF_COMPOSE: return "compose-wall";
    case GFXPERF_SOURCE: return "source-copy";
    case GFXPERF_SUBMIT: return "queue-submit";
    case GFXPERF_RENDER_FENCE: return "render-fence";
    case GFXPERF_CHECKPOINT: return "cpu-checkpoint";
    case GFXPERF_PUBLISH: return "cpu-publish";
    case GFXPERF_FBDEV: return "fbdev-copy";
    case GFXPERF_MIRROR: return "display-mirror";
    case GFXPERF_PRESENT_FENCE: return "present-fence";
    case GFXPERF_INTEL_UPLOAD: return "intel-upload";
    case GFXPERF_INTEL_DOWNLOAD: return "intel-download";
    case GFXPERF_INTEL_SYNC: return "intel-cache-sync";
    case GFXPERF_INTEL_PRESENT: return "intel-present";
    case GFXPERF_INTEL_COPY: return "intel-scanout-copy";
    case GFXPERF_INTEL_FLIP: return "intel-flip";
    default: return "unknown";
    }
}

// A P95 estimate is the upper edge of a bucket, not an exact quantile. Zero
// denotes no samples; GRAPHICS_PERF_OVERFLOW_NS denotes the >256 ms bucket.
static inline uint64_t graphics_perf_p95_ns(const GraphicsPerfSample *sample)
{
    if (!sample->count) return 0;
    const uint64_t target     = sample->count - sample->count / 20;
    uint64_t       cumulative = 0;
    for (uint32_t i = 0; i < GRAPHICS_PERF_BUCKETS; ++i)
    {
        cumulative += sample->histogram[i];
        if (cumulative >= target) return i + 1 == GRAPHICS_PERF_BUCKETS ? GRAPHICS_PERF_OVERFLOW_NS : 250000ULL << i;
    }
    return GRAPHICS_PERF_OVERFLOW_NS;
}

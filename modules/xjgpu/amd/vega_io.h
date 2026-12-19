#pragma once

#include <graphics/accel2d.h>

namespace gpu::amd {
struct VegaIo
{
    void *context;
    uint32_t (*read)(void *, uint32_t);
    void (*write)(void *, uint32_t, uint32_t);
    uint64_t (*now_ns)();
    void (*sleep_ns)(uint64_t);

    uint32_t get(uint32_t reg) const
    {
        return read(context, reg);
    }
    void set(uint32_t reg, uint32_t value) const
    {
        write(context, reg, value);
    }
    G2DStatus wait(uint32_t reg, uint32_t mask, uint32_t value, uint64_t ns) const;
    void      flush_writes() const;
    void      invalidate_reads() const;
};

struct VegaVram
{
    volatile uint32_t *words;
    uint64_t           address, bytes;

    bool     valid(uint32_t alignment) const;
    VegaVram slice(uint64_t offset, uint64_t length) const;
    bool     contains(uint64_t start, uint64_t length) const;
    void     clear() const;
    void     copy_from(const uint8_t *source, uint32_t length) const;
};

struct VegaStatus
{
    const char *stage;
    G2DStatus   status;
    uint32_t    detail = 0;
};
} // namespace gpu::amd

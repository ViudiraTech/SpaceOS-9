#include "compute_pixels.h"

using gpu::nvidia::PixelDispatch;
using gpu::nvidia::draw_device_pixel;

extern "C" __attribute__((global)) void xj380_pixels(const PixelDispatch *dispatch)
{
    uint32_t bx, by, tx, ty;
    asm("mov.u32 %0, %%ctaid.x;\n\tmov.u32 %1, %%ctaid.y;\n\t"
        "mov.u32 %2, %%tid.x;\n\tmov.u32 %3, %%tid.y;"
        : "=r"(bx), "=r"(by), "=r"(tx), "=r"(ty));
    const uint32_t x = bx * gpu::nvidia::kPixelThreadsX + tx;
    const uint32_t y = by * gpu::nvidia::kPixelThreadsY + ty;
    draw_device_pixel(*dispatch, x, y);
}

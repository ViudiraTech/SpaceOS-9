#include "../nvidia/compute_pixels.h"

// This header's arithmetic is shared with the verified NVIDIA pixel program.
// The coordinate registers and entry ABI below are AMD GFX9.
using gpu::nvidia::draw_device_pixel;
using gpu::nvidia::PixelDispatch;

extern "C" __attribute__((amdgpu_kernel)) void xj380_vega_pixels(const PixelDispatch *dispatch)
{
    const uint32_t x = __builtin_amdgcn_workgroup_id_x() * gpu::nvidia::kPixelThreadsX +
                       __builtin_amdgcn_workitem_id_x();
    const uint32_t y = __builtin_amdgcn_workgroup_id_y() * gpu::nvidia::kPixelThreadsY +
                       __builtin_amdgcn_workitem_id_y();
    draw_device_pixel(*dispatch, x, y);
}

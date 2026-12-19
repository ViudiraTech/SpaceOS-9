/* SPDX-License-Identifier: Apache-2.0 */
#pragma once

#include <stdint.h>

enum PixelFormat {
    kRGBR = 0,
    kBGRR = 1,
};

struct FrameBufferConfig {
    uint8_t         *frame_buffer;
    uint32_t         pixels_per_scan_line;
    uint32_t         horizontal_resolution;
    uint32_t         vertical_resolution;
    enum PixelFormat pixel_format;
};

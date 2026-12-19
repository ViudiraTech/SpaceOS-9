#pragma once

#include <stdint.h>

namespace gpu::amd {
enum class VegaFirmware : uint8_t
{
    Psp,
    Sdma0,
    Sdma1,
    Mec,
    Rlc,
    Count
};

struct VegaFirmwareFile
{
    const char *path;
    uint32_t    bytes;
    const char *sha256;
};

struct VegaPayload
{
    const uint8_t *data;
    uint32_t       bytes;
};

struct VegaFirmwareLayout
{
    VegaPayload image, secure_os;
    uint32_t    version, feature_version;
    VegaPayload jump_table{};
};

const VegaFirmwareFile *vega_firmware_file(VegaFirmware kind);
bool parse_vega_firmware(VegaFirmware kind, const uint8_t *data, uint32_t bytes, VegaFirmwareLayout &layout);
} // namespace gpu::amd

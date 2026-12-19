#include "vega10_firmware.h"

namespace gpu::amd {
namespace {
// Vega10 images from linux-firmware 20241110. The on-disk common header and
// PSP, SDMA, GFX and RLC headers are specified in AMD's amdgpu_ucode.h.
constexpr VegaFirmwareFile files[] = {
    {"/system/firmware/amdgpu/vega10_sos.bin",   166800,
     "083a03f42eb5098d5a7b9037bbd0c9f177fd555035cdc073089f59c7eb4f8ca5"},
    {"/system/firmware/amdgpu/vega10_sdma.bin",  17408,
     "c5e748cfbba6a655295d500880f11df435c8d4cb8db8f077a98579beadd4a13b"},
    {"/system/firmware/amdgpu/vega10_sdma1.bin", 17408,
     "1f7977027eff7c71ccb198341f7b94b1efa592dc6e8afd0f67ba4744dc7e118f"},
    {"/system/firmware/amdgpu/vega10_mec.bin",   268064,
     "cd619d3e133fe5d08f95d3b2a7d5ef3b1b9bb30d00fe3a5141b081c559ade128"},
    {"/system/firmware/amdgpu/vega10_rlc.bin",   17152,
     "6b58ded2b3bdea5601dcb88e9b102a62ef2b29b5535d5bf6e0a56e30083fca48"},
};
static_assert(sizeof(files) / sizeof(files[0]) == unsigned(VegaFirmware::Count));

uint32_t le16(const uint8_t *data)
{
    return uint32_t(data[0]) | uint32_t(data[1]) << 8;
}

uint32_t le32(const uint8_t *data)
{
    return le16(data) | le16(data + 2) << 16;
}
} // namespace

const VegaFirmwareFile *vega_firmware_file(VegaFirmware kind)
{
    const unsigned index = unsigned(kind);
    return index < unsigned(VegaFirmware::Count) ? &files[index] : nullptr;
}

bool parse_vega_firmware(VegaFirmware kind, const uint8_t *data, uint32_t bytes, VegaFirmwareLayout &layout)
{
    layout                       = {};
    const VegaFirmwareFile *file = vega_firmware_file(kind);
    if (!file || !data || bytes != file->bytes || le32(data) != bytes) return false;
    const bool     psp             = kind == VegaFirmware::Psp;
    const bool     rlc             = kind == VegaFirmware::Rlc;
    const bool     mec             = kind == VegaFirmware::Mec;
    const uint32_t expected_header = rlc ? 104 : (psp || mec ? 44 : 48);
    const uint32_t ip_major        = psp ? 3 : (mec || rlc ? 9 : 4);
    const uint32_t header          = le32(data + 4);
    const uint32_t version         = le32(data + 16);
    const uint32_t length          = le32(data + 20);
    const uint32_t offset          = le32(data + 24);
    if (header != expected_header || le16(data + 8) != (rlc ? 2U : 1U) || le16(data + 10) != 0 ||
        le16(data + 12) != ip_major || le16(data + 14) != (psp ? 1U : 0U) || !version || offset < header ||
        offset > bytes || (offset & 3U) || (length & 3U) || !length || length != bytes - offset)
        return false;

    VegaFirmwareLayout parsed{
        {data + offset, length},
        {},
        version, 0
    };
    if (psp)
    {
        const uint32_t sos       = le32(data + 36);
        const uint32_t sos_bytes = le32(data + 40);
        if (sos == 0 || sos >= length || !sos_bytes || sos_bytes != length - sos || (sos & 3U) || sos > (1U << 20) ||
            sos_bytes > (1U << 20))
            return false;
        parsed.image.bytes = sos;
        parsed.secure_os   = {data + offset + sos, sos_bytes};
    }
    else if (!rlc)
    {
        const uint32_t jump_table = le32(data + (mec ? 36 : 40));
        const uint32_t jump_words = le32(data + (mec ? 40 : 44));
        if (jump_table == 0 || jump_table >= length / 4 || !jump_words || jump_words > length / 4 - jump_table)
            return false;
        parsed.feature_version = le32(data + 32);
        if (mec)
        {
            // PSP receives the MEC program and queue jump table separately.
            if (jump_words != length / 4 - jump_table) return false;
            parsed.image.bytes = jump_table * 4;
            parsed.jump_table  = {parsed.image.data + parsed.image.bytes, jump_words * 4};
        }
        // SDMA sends the entire signed payload, including material after the jump table.
    }
    layout = parsed;
    return true;
}
} // namespace gpu::amd

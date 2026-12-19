#pragma once

#include <stdint.h>

namespace gpu::nvidia {
enum class GspArchitecture : uint8_t
{
    Blackwell,
    Ada,
    Ampere,
    Turing
};

struct FirmwareFile
{
    void *context;
    uint64_t bytes;
    __SIZE_TYPE__ (*read)(void *context, uint64_t offset, void *dst, __SIZE_TYPE__ bytes);
};

struct FirmwareRange
{
    uint64_t offset, bytes;
};

struct FirmwareFiles
{
    FirmwareFile gsp, bootloader, fmc;
};

struct GspFirmwareLayout
{
    FirmwareRange image, image_signature, bootloader;
    uint32_t boot_code, boot_data, boot_manifest, boot_app_version;
};

struct FirmwareLayout : GspFirmwareLayout
{
    FirmwareRange fmc;
    uint8_t fmc_hash[48], fmc_signature[96], fmc_key[97];
};

struct FalconFirmwareLayout
{
    FirmwareRange image, signatures;
    uint32_t code_offset, code_bytes, code_address, code_entry;
    uint32_t data_offset, data_bytes, data_address;
    uint32_t signature_offset;
    uint16_t engine_mask;
    uint8_t ucode_id;
    FirmwareRange nonsecure_code{};
};

struct FalconBootFiles
{
    FirmwareFile gsp, bootloader, booter;
    FirmwareFile alternate_booter{}, generic_loader{};
};

struct FalconBootLayout
{
    GspFirmwareLayout gsp;
    FalconFirmwareLayout booter;
};

struct FalconVbiosLayout
{
    FalconFirmwareLayout fwsec;
    uint32_t command_offset, command_selector_offset;
    uint16_t signature_versions;
    uint32_t legacy_code_bytes{};
};

inline constexpr char kGspFile[] = "ga102-gsp-570.190.bin";
inline constexpr char kBootloaderFile[] = "gb202-bootloader-570.190.bin";
inline constexpr char kFmcFile[] = "gb202-fmc-570.190.bin";
inline constexpr uint64_t kGspFileBytes = 64108272, kBootloaderFileBytes = 200812, kFmcFileBytes = 199820;
inline constexpr uint64_t kGspImageBytes = 0x3d1c000, kGspSignatureBytes = 0x1000;
inline constexpr uint64_t kBootloaderBytes = 0x31000, kFmcImageBytes = 0x30a48;

inline constexpr char kAdaBootloaderFile[] = "ad102-bootloader-570.190.bin";
inline constexpr char kAdaBooterFile[] = "ad102-booter-load-570.190.bin";
inline constexpr uint64_t kAdaBootloaderFileBytes = 36972, kAdaBooterFileBytes = 57720;
inline constexpr uint32_t kAdaBootloaderBytes = 0x9000, kAdaBooterBytes = 0xde00;
inline constexpr char kAmpereBootloaderFile[] = "ga102-bootloader-570.190.bin";
inline constexpr char kAmpereBooterFile[] = "ga102-booter-load-570.190.bin";
inline constexpr uint64_t kAmpereBootloaderFileBytes = 24684, kAmpereBooterFileBytes = 61304;
inline constexpr uint32_t kAmpereBootloaderBytes = 0x6000, kAmpereBooterBytes = 0xec00;
inline constexpr char kTuringGspFile[] = "tu102-gsp-570.190.bin";
inline constexpr char kTuringBootloaderFile[] = "tu102-bootloader-570.190.bin";
inline constexpr char kTu10xBooterFile[] = "tu102-booter-load-570.190.bin";
inline constexpr char kTu11xBooterFile[] = "tu116-booter-load-570.190.bin";
inline constexpr char kTuringLoaderFile[] = "tu102-sec2-loader-570.190.bin";
inline constexpr uint64_t kTuringGspFileBytes = 28910680, kTuringGspImageBytes = 0x1b8eea0;
inline constexpr uint64_t kTuringBootloaderFileBytes = 4196, kTuringBootloaderBytes = 0x1000;
inline constexpr uint64_t kTu10xBooterFileBytes = 59272, kTu11xBooterFileBytes = 59016;
inline constexpr uint32_t kTu10xBooterBytes = 0xe700, kTu11xBooterBytes = 0xe600;
inline constexpr uint32_t kTuringLoaderBytes = 0x200, kTuringLoaderFileBytes = 0x300;
inline constexpr uint32_t kTuringSignatureBytes = 16;
inline constexpr uint32_t kFalconSignatureBytes = 384;
inline constexpr uint32_t kFalconRomBytes = 1U << 20;

bool read_firmware(const FirmwareFile &file, FirmwareRange range, void *dst);
// Returns the name of the rejected container for diagnostics, or null on success.
const char *parse_firmware(const FirmwareFiles &files, FirmwareLayout &result);
const char *parse_falcon_firmware(const FalconBootFiles &files, GspArchitecture architecture, FalconBootLayout &result,
                                 bool tu11x = false);
bool parse_falcon_vbios(const FirmwareFile &rom, FalconVbiosLayout &result, bool legacy = false);
} // namespace gpu::nvidia

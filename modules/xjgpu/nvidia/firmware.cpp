#include "firmware.h"

extern "C" int memcmp(const void *, const void *, __SIZE_TYPE__);
extern "C" int strcmp(const char *, const char *);

namespace gpu::nvidia {
namespace {
using size_t = __SIZE_TYPE__;

struct Section
{
    uint32_t name, type;
    FirmwareRange contents;
};

struct NamedSection
{
    const char *name;
    uint64_t bytes;
    FirmwareRange range;
};

uint64_t read_le(const uint8_t *data, size_t bytes)
{
    uint64_t value = 0;
    for (size_t i = 0; i < bytes; ++i)
        value |= uint64_t(data[i]) << (8 * i);
    return value;
}

bool within(FirmwareRange range, uint64_t size)
{
    return range.offset <= size && range.bytes <= size - range.offset;
}

bool overlaps(FirmwareRange a, FirmwareRange b)
{
    return a.offset < b.offset + b.bytes && b.offset < a.offset + a.bytes;
}

bool elf_section(const FirmwareFile &file, uint64_t table, uint32_t stride, unsigned index, Section &section)
{
    uint8_t entry[64];
    if (!read_firmware(file, {table + index * stride, stride}, entry)) return false;
    const bool elf64 = stride == sizeof(entry);
    const size_t word = elf64 ? 8 : 4;
    const size_t location = elf64 ? 24 : 16;
    section = {uint32_t(read_le(entry, 4)), uint32_t(read_le(entry + 4, 4)),
               {read_le(entry + location, word), read_le(entry + location + word, word)}};
    return true;
}

bool elf_sections(const FirmwareFile &file, bool elf64, uint16_t machine, NamedSection *wanted, size_t count)
{
    const uint32_t stride = elf64 ? 64 : 40;
    const size_t header_bytes = elf64 ? 64 : 52;
    uint8_t header[64];
    if (!read_firmware(file, {0, header_bytes}, header) || memcmp(header, "\x7f" "ELF", 4) ||
        header[4] != (elf64 ? 2 : 1) || header[5] != 1 || header[6] != 1 ||
        read_le(header + 18, 2) != machine || read_le(header + 20, 4) != 1 ||
        read_le(header + header_bytes - 12, 2) != header_bytes ||
        read_le(header + header_bytes - 6, 2) != stride)
        return false;

    const unsigned sections = unsigned(read_le(header + header_bytes - 4, 2));
    const unsigned str_index = unsigned(read_le(header + header_bytes - 2, 2));
    const FirmwareRange table{read_le(header + (elf64 ? 40 : 32), elf64 ? 8 : 4), uint64_t(sections) * stride};
    if (!str_index || str_index >= sections || sections > 64 || table.offset < header_bytes ||
        !within(table, file.bytes))
        return false;

    Section names{};
    char strings[1024];
    if (!elf_section(file, table.offset, stride, str_index, names) || names.type != 3 ||
        !names.contents.bytes || names.contents.bytes > sizeof(strings) ||
        names.contents.offset < header_bytes || !within(names.contents, file.bytes) ||
        overlaps(names.contents, table) || !read_firmware(file, names.contents, strings) ||
        strings[0] != 0 || strings[names.contents.bytes - 1] != 0)
        return false;

    for (unsigned i = 1; i < sections; ++i)
    {
        Section section{};
        if (!elf_section(file, table.offset, stride, i, section) || section.name >= names.contents.bytes)
            return false;
        for (size_t n = 0; n < count; ++n)
        {
            NamedSection &part = wanted[n];
            if (strcmp(strings + section.name, part.name)) continue;
            if (part.range.bytes || section.type != 1 || section.contents.bytes != part.bytes ||
                section.contents.offset < header_bytes || !within(section.contents, file.bytes) ||
                overlaps(section.contents, table) || overlaps(section.contents, names.contents))
                return false;
            part.range = section.contents;
        }
    }
    for (size_t i = 0; i < count; ++i)
    {
        if (!wanted[i].range.bytes) return false;
        for (size_t j = 0; j < i; ++j)
            if (overlaps(wanted[i].range, wanted[j].range)) return false;
    }
    return true;
}

bool parse_bootloader(const FirmwareFile &file, uint64_t image_bytes, GspFirmwareLayout &layout, bool legacy = false)
{
    uint8_t header[24], description[84];
    if (!read_firmware(file, {0, sizeof(header)}, header) || read_le(header, 4) != 0x10de ||
        read_le(header + 4, 4) != 1)
        return false;
    const FirmwareRange desc{read_le(header + 12, 4), legacy ? sizeof(description) - 8 : sizeof(description)};
    const FirmwareRange image{read_le(header + 16, 4), read_le(header + 20, 4)};
    if (desc.offset < sizeof(header) || desc.offset > image.offset || desc.bytes > image.offset - desc.offset ||
        image.bytes != image_bytes || !within(image, file.bytes) ||
        !read_firmware(file, desc, description) || read_le(description, 4) != (legacy ? 4U : 5U))
        return false;

    // RM_RISCV_UCODE_DESC v5 gives offsets relative to the bootloader payload.
    const FirmwareRange manifest{read_le(description + 32, 4), read_le(description + 36, 4)};
    const FirmwareRange data{read_le(description + 40, 4), read_le(description + 44, 4)};
    const FirmwareRange code{read_le(description + 48, 4), read_le(description + 52, 4)};
    if (legacy)
    {
        // V4 on Turing boots the Falcon payload in the first section.
        const FirmwareRange boot{read_le(description + 4, 4), read_le(description + 8, 4)};
        const FirmwareRange params{read_le(description + 12, 4), read_le(description + 16, 4)};
        if (!boot.bytes || !params.bytes || !within(boot, image.bytes) || !within(params, image.bytes) ||
            overlaps(boot, params) || manifest.offset || manifest.bytes || data.offset || data.bytes ||
            code.offset || code.bytes)
            return false;
    }
    else if (!manifest.bytes || !data.bytes || !code.bytes || !within(manifest, image.bytes) ||
             !within(data, image.bytes) || !within(code, image.bytes) ||
             overlaps(code, data) || overlaps(manifest, code) || overlaps(manifest, data))
        return false;
    layout.bootloader = image;
    layout.boot_code = uint32_t(code.offset);
    layout.boot_data = uint32_t(data.offset);
    layout.boot_manifest = uint32_t(manifest.offset);
    layout.boot_app_version = uint32_t(read_le(description + 28, 4));
    return true;
}

bool parse_falcon_booter(const FirmwareFile &file, uint32_t image_bytes, FalconFirmwareLayout &layout,
                        bool legacy = false)
{
    uint8_t header[60], metadata[24], dma[36];
    if (!read_firmware(file, {0, sizeof(header)}, header) ||
        read_le(header, 4) != 0x10de || read_le(header + 4, 4) != 1 ||
        read_le(header + 8, 4) != ((file.bytes + 255) & ~255ULL) ||
        read_le(header + 12, 4) != 24)
        return false;

    const FirmwareRange image{read_le(header + 16, 4), read_le(header + 20, 4)};
    const FirmwareRange signatures{read_le(header + 24, 4), read_le(header + 28, 4)};
    const uint64_t patch = signatures.offset + signatures.bytes;
    const uint64_t dma_offset = patch + sizeof(metadata);
    const uint32_t signature_bytes = legacy ? kTuringSignatureBytes : kFalconSignatureBytes;
    const uint32_t signature_count = legacy ? 1 : 2;
    if (image.bytes != image_bytes || !within(image, file.bytes) || image.offset + image.bytes != file.bytes ||
        signatures.offset != sizeof(header) || signatures.bytes != signature_count * signature_bytes ||
        read_le(header + 32, 4) != patch || read_le(header + 36, 4) != patch + 4 ||
        read_le(header + 40, 4) != patch + 8 || read_le(header + 44, 4) != 12 ||
        read_le(header + 48, 4) != patch + 20 || read_le(header + 52, 4) != dma_offset ||
        read_le(header + 56, 4) != sizeof(dma) || dma_offset + sizeof(dma) != image.offset ||
        !read_firmware(file, {patch, sizeof(metadata)}, metadata) ||
        !read_firmware(file, {dma_offset, sizeof(dma)}, dma))
        return false;

    const uint32_t signature_offset = read_le(metadata, 4);
    const uint32_t engine = read_le(metadata + 12, 4);
    const uint32_t ucode = read_le(metadata + 16, 4);
    const FirmwareRange code{read_le(dma + 20, 4), read_le(dma + 24, 4)};
    const FirmwareRange data{read_le(dma + 8, 4), read_le(dma + 12, 4)};
    if (read_le(metadata + 4, 4) != 0 || read_le(metadata + 8, 4) != (legacy ? 0U : 1U) ||
        engine != 1 || ucode != (legacy ? 13U : 3U) ||
        read_le(metadata + 20, 4) != signature_count || read_le(dma + 16, 4) != 1 ||
        !code.bytes || !data.bytes || ((code.offset | code.bytes | data.offset | data.bytes) & 255) ||
        !within(code, image.bytes) || !within(data, image.bytes) || overlaps(code, data) ||
        signature_offset < data.offset ||
        !within({signature_offset - data.offset, signature_bytes}, data.bytes))
        return false;

    // In the SEC2 descriptor the virtual entry is the app-code offset.
    layout = {image, signatures, uint32_t(code.offset), uint32_t(code.bytes), 0, uint32_t(code.offset),
              uint32_t(data.offset), uint32_t(data.bytes), 0, signature_offset, uint16_t(engine), uint8_t(ucode)};
    if (legacy)
    {
        const FirmwareRange nonsecure{read_le(dma, 4), read_le(dma + 4, 4)};
        if (nonsecure.offset || !nonsecure.bytes || code.offset != nonsecure.bytes ||
            !within(nonsecure, image.bytes) || overlaps(nonsecure, data))
            return false;
        layout.nonsecure_code = nonsecure;
        layout.code_entry = 0;
    }
    return true;
}

bool pci_rom_signature(uint16_t sig)
{
    return sig == 0xaa55 || sig == 0x4e56 || sig == 0xbb77;
}

bool pci_rom_start(const FirmwareFile &rom, uint64_t &start)
{
    uint8_t fixed[12];
    if (!read_firmware(rom, {0, sizeof(fixed)}, fixed)) return false;
    if (pci_rom_signature(read_le(fixed, 2))) return true;
    if (read_le(fixed, 4) != 0x4947564e) return false; // NVIDIA InfoROM prefix

    uint8_t value[12];
    switch (fixed[5])
    {
    case 1:
    case 2:
    {
        const uint64_t extended = read_le(fixed + 6, 2) & 0x7fff;
        if (!read_firmware(rom, {extended + 4, 4}, value)) return false;
        start = read_le(value, 4);
        break;
    }
    case 3:
    {
        const uint64_t total = read_le(fixed + 8, 4) & 0xfffff;
        if (!read_firmware(rom, {total, 4}, value)) return false;
        const uint64_t directory = read_le(value, 4) + 4096;
        if (!read_firmware(rom, {directory, sizeof(value)}, value) || memcmp(value, "RFRD", 4))
            return false;
        start = read_le(value + 8, 4);
        break;
    }
    default:
        return false;
    }
    return start && !(start & 3) && within({start, 26}, rom.bytes);
}

bool pci_rom_extent(const FirmwareFile &rom, FirmwareRange &range, uint64_t &adjustment)
{
    uint64_t first = 0;
    if (!pci_rom_start(rom, first)) return false;
    uint64_t base_bytes = 0, extension = 0;
    for (uint64_t image = first; image < rom.bytes;)
    {
        uint8_t header[26], pci[22], ext[11];
        if (!read_firmware(rom, {image, sizeof(header)}, header) || !pci_rom_signature(read_le(header, 2)))
            return false;
        const uint64_t structure = read_le(header + 24, 2);
        if (structure < sizeof(header) || !read_firmware(rom, {image + structure, sizeof(pci)}, pci))
            return false;
        if ((memcmp(pci, "PCIR", 4) && memcmp(pci, "NPDS", 4) && memcmp(pci, "RGIS", 4)) ||
            read_le(pci + 4, 2) != 0x10de)
            return false;
        const uint64_t structure_bytes = read_le(pci + 10, 2);
        uint64_t blocks = read_le(pci + 16, 2);
        bool last = pci[21] & 0x80;
        const uint64_t next = (image + structure + structure_bytes + 15) & ~15ULL;
        if (structure_bytes < sizeof(pci)) return false;
        if (read_firmware(rom, {next, sizeof(ext)}, ext) && !memcmp(ext, "NPDE", 4))
        {
            const uint16_t revision = read_le(ext + 4, 2);
            if (revision == 0x100 || revision == 0x101)
            {
                const uint64_t extension_bytes = read_le(ext + 6, 2);
                if (extension_bytes < 10 || !within({next, extension_bytes}, rom.bytes)) return false;
                const uint64_t subimage = read_le(ext + 8, 2);
                if (!within({next - image, extension_bytes}, subimage * 512)) return false;
                last = extension_bytes >= sizeof(ext) ? (ext[10] & 0x80) != 0 : last && subimage >= blocks;
                blocks = subimage;
            }
        }
        const uint64_t bytes = blocks * 512;
        if (!within({structure, structure_bytes}, bytes) || !within({image, bytes}, rom.bytes))
            return false;
        if (pci[20] == 0 && !base_bytes) base_bytes = bytes;
        if (pci[20] == 0xe0 && !extension) extension = image - first;
        image += bytes;
        if (last)
        {
            if (!base_bytes || (extension && extension < base_bytes)) return false;
            // Falcon pointers skip intervening PCI images such as the UEFI GOP.
            adjustment = extension ? extension - base_bytes : 0;
            range = {first, image - first};
            return true;
        }
    }
    return false;
}

bool fwsec_command(const FirmwareFile &rom, FirmwareRange data, uint32_t interface_offset,
                   FirmwareRange signature, FalconVbiosLayout &layout)
{
    constexpr uint32_t kMapperBytes = 64;
    constexpr uint32_t kFrtsCommandBytes = 48;
    uint8_t header[4], entry[8], mapper[kMapperBytes];
    if (!within({interface_offset, sizeof(header)}, data.bytes) ||
        !read_firmware(rom, {data.offset + interface_offset, sizeof(header)}, header) ||
        header[0] != 1 || header[1] < sizeof(header) || header[2] < sizeof(entry) || header[3] < 2)
        return false;
    const FirmwareRange table{interface_offset + uint64_t(header[1]), uint64_t(header[2]) * header[3]};
    if (!within(table, data.bytes)) return false;
    for (uint32_t i = 0; i < header[3]; ++i)
    {
        if (!read_firmware(rom, {data.offset + table.offset + uint64_t(i) * header[2], sizeof(entry)}, entry))
            return false;
        if (read_le(entry, 4) != 4) continue; // FWSEC DMEM mapper
        const uint64_t offset = read_le(entry + 4, 4);
        if (!within({offset, sizeof(mapper)}, data.bytes) ||
            !read_firmware(rom, {data.offset + offset, sizeof(mapper)}, mapper))
            return false;
        const FirmwareRange command{read_le(mapper + 8, 4), kFrtsCommandBytes};
        if (read_le(mapper + 12, 4) < command.bytes || !within(command, data.bytes) ||
            overlaps(command, {offset, sizeof(mapper)}) ||
            (signature.bytes && (overlaps(command, signature) || overlaps(signature, {offset, sizeof(mapper)}))))
            return false;
        layout.command_offset = uint32_t(command.offset);
        layout.command_selector_offset = uint32_t(offset + 44);
        return true;
    }
    return false;
}

bool fwsec_from_descriptor(const FirmwareFile &rom, uint64_t offset, FalconVbiosLayout &layout)
{
    uint8_t desc[44];
    if (!read_firmware(rom, {offset, sizeof(desc)}, desc)) return false;
    const uint64_t descriptor_bytes = read_le(desc + 2, 2);
    const uint16_t versions = read_le(desc + 40, 2);
    const uint64_t signature_bytes = uint64_t(desc[39]) * kFalconSignatureBytes;
    if (!(desc[0] & 1) || desc[1] != 3 || !versions || !desc[39] ||
        __builtin_popcount(unsigned(versions)) > desc[39] ||
        descriptor_bytes < sizeof(desc) + signature_bytes || !within({offset, descriptor_bytes}, rom.bytes))
        return false;

    const FirmwareRange image{offset + descriptor_bytes, (read_le(desc + 4, 4) + 255) & ~255ULL};
    const uint32_t imem_pa = read_le(desc + 16, 4), imem_bytes = read_le(desc + 20, 4);
    const uint32_t imem_va = read_le(desc + 24, 4), dmem_pa = read_le(desc + 28, 4);
    const uint32_t dmem_bytes = read_le(desc + 32, 4), sig = read_le(desc + 8, 4);
    if (!within(image, rom.bytes) || !imem_bytes || !dmem_bytes ||
        ((imem_pa | imem_va | imem_bytes | dmem_pa | dmem_bytes) & 255U) ||
        !within({imem_bytes, dmem_bytes}, image.bytes) ||
        !within({sig, kFalconSignatureBytes}, dmem_bytes) || !read_le(desc + 36, 2))
        return false;
    if (!fwsec_command(rom, {image.offset + imem_bytes, dmem_bytes}, read_le(desc + 12, 4),
                       {sig, kFalconSignatureBytes}, layout))
        return false;
    layout.fwsec = {image, {offset + sizeof(desc), signature_bytes}, 0, imem_bytes, imem_pa, imem_va, imem_bytes,
                    dmem_bytes, dmem_pa, imem_bytes + sig, uint16_t(read_le(desc + 36, 2)), desc[38]};
    layout.signature_versions = versions;
    return true;
}

bool fwsec_from_legacy_descriptor(const FirmwareFile &rom, uint64_t offset, FalconVbiosLayout &layout)
{
    // FWSEC V2 carries its authenticated data in the VBIOS. The generic
    // Falcon loader consumes this older firmware's two IMEM regions.
    uint8_t desc[60];
    if (!read_firmware(rom, {offset, sizeof(desc)}, desc)) return false;
    const uint64_t descriptor_bytes = read_le(desc + 2, 2);
    if (!(desc[0] & 1) || desc[1] != 2 || descriptor_bytes < sizeof(desc) ||
        !within({offset, descriptor_bytes}, rom.bytes))
        return false;

    const uint64_t imem = read_le(desc + 24, 4), secure_bytes = read_le(desc + 36, 4);
    const uint64_t imem_base = read_le(desc + 28, 4), secure_base = read_le(desc + 32, 4);
    const uint64_t data_offset = read_le(desc + 40, 4), data_bytes = read_le(desc + 48, 4);
    const uint64_t image = offset + descriptor_bytes;
    if (read_le(desc + 20, 4) || read_le(desc + 44, 4) ||
        !imem || !secure_bytes || secure_bytes >= imem || secure_base < imem_base ||
        secure_base - imem_base != imem - secure_bytes || ((imem - secure_bytes) & 255) ||
        data_offset < imem || !data_bytes || !within({image, data_offset + data_bytes}, rom.bytes) ||
        !fwsec_command(rom, {image + data_offset, data_bytes}, read_le(desc + 16, 4), {}, layout))
        return false;

    auto &ucode = layout.fwsec;
    ucode.image = {image, data_offset + data_bytes};
    ucode.nonsecure_code = {0, imem - secure_bytes};
    ucode.code_offset = uint32_t(imem - secure_bytes);
    ucode.code_bytes = uint32_t((secure_bytes + 255) & ~255ULL);
    ucode.data_offset = uint32_t(data_offset);
    ucode.data_bytes = uint32_t(data_bytes);
    layout.legacy_code_bytes = uint32_t(imem);
    return true;
}

bool fwsec_from_bit(const FirmwareFile &rom, uint64_t bit, uint64_t base, uint64_t adjustment,
                    FalconVbiosLayout &layout, bool legacy)
{
    uint8_t header[255];
    if (!read_firmware(rom, {bit, 12}, header) || header[8] < 12 || header[9] < 6)
        return false;
    const uint32_t header_bytes = header[8], token_bytes = header[9], tokens = header[10];
    if (!within({bit, header_bytes + token_bytes * tokens}, rom.bytes) ||
        !read_firmware(rom, {bit, header_bytes}, header))
        return false;
    uint8_t checksum = 0;
    for (uint32_t i = 0; i < header_bytes; ++i) checksum += header[i];
    if (checksum) return false;

    for (uint32_t i = 0; i < tokens; ++i)
    {
        uint8_t token[8], pointer[4], table[6], entry[6];
        const uint32_t pointer_bytes = token_bytes >= 8 ? 4 : 2;
        if (!read_firmware(rom, {bit + header_bytes + uint64_t(i) * token_bytes, 4 + pointer_bytes}, token))
            return false;
        if (token[0] != 0x70 || token[1] != 2 || read_le(token + 2, 2) < sizeof(pointer)) continue;
        if (!read_firmware(rom, {base + read_le(token + 4, pointer_bytes), sizeof(pointer)}, pointer))
            return false;
        const uint64_t address = base + adjustment + read_le(pointer, 4);
        if (!read_firmware(rom, {address, sizeof(table)}, table) ||
            table[0] != 1 || table[1] < sizeof(table) || table[2] < sizeof(entry))
            return false;
        const uint64_t entries = address + table[1];
        if (!within({entries, uint64_t(table[2]) * table[3]}, rom.bytes)) return false;
        for (uint32_t j = 0; j < table[3]; ++j)
        {
            if (!read_firmware(rom, {entries + uint64_t(j) * table[2], sizeof(entry)}, entry))
                return false;
            if (entry[0] != 0x05 && entry[0] != 0x85) continue;
            const uint64_t desc = base + adjustment + read_le(entry + 2, 4);
            if (legacy ? fwsec_from_legacy_descriptor(rom, desc, layout) : fwsec_from_descriptor(rom, desc, layout))
                return true;
        }
    }
    return false;
}
} // namespace

bool read_firmware(const FirmwareFile &file, FirmwareRange range, void *dst)
{
    if (!file.read || !dst || !within(range, file.bytes)) return false;
    auto *bytes = static_cast<uint8_t *>(dst);
    while (range.bytes)
    {
        // Keep individual VFS transfers bounded. Accept short reads that progress.
        const size_t request = range.bytes < 65536 ? size_t(range.bytes) : 65536;
        const size_t count = file.read(file.context, range.offset, bytes, request);
        if (!count || count > request) return false;
        range.offset += count;
        range.bytes -= count;
        bytes += count;
    }
    return true;
}

const char *parse_firmware(const FirmwareFiles &files, FirmwareLayout &result)
{
    result = {};
    FirmwareLayout layout{};
    NamedSection gsp[] = {{".fwimage", kGspImageBytes, {}},
                          {".fwsignature_gb20x", kGspSignatureBytes, {}}};
    if (files.gsp.bytes != kGspFileBytes || !elf_sections(files.gsp, true, 243, gsp, 2))
        return kGspFile;
    if (files.bootloader.bytes != kBootloaderFileBytes ||
        !parse_bootloader(files.bootloader, kBootloaderBytes, layout))
        return kBootloaderFile;
    NamedSection fmc[] = {{"image", kFmcImageBytes, {}},
                          {"hash", sizeof(layout.fmc_hash), {}},
                          {"signature", sizeof(layout.fmc_signature), {}},
                          {"publickey", sizeof(layout.fmc_key), {}}};
    if (files.fmc.bytes != kFmcFileBytes || !elf_sections(files.fmc, false, 0, fmc, 4) ||
        !read_firmware(files.fmc, fmc[1].range, layout.fmc_hash) ||
        !read_firmware(files.fmc, fmc[2].range, layout.fmc_signature) ||
        !read_firmware(files.fmc, fmc[3].range, layout.fmc_key))
        return kFmcFile;
    layout.image = gsp[0].range;
    layout.image_signature = gsp[1].range;
    layout.fmc = fmc[0].range;
    result = layout;
    return nullptr;
}

const char *parse_falcon_firmware(const FalconBootFiles &files, GspArchitecture architecture,
                                 FalconBootLayout &result, bool tu11x)
{
    result = {};
    if (architecture == GspArchitecture::Blackwell) return kGspFile;
    FalconBootLayout layout{};
    const bool ampere = architecture == GspArchitecture::Ampere;
    const bool legacy = architecture == GspArchitecture::Turing;
    const char *const signature = legacy ? (tu11x ? ".fwsignature_tu11x" : ".fwsignature_tu10x") :
                                  ampere ? ".fwsignature_ga10x" : ".fwsignature_ad10x";
    constexpr char revision[] = "570.190";
    NamedSection gsp[] = {{".fwimage", legacy ? kTuringGspImageBytes : kGspImageBytes, {}},
                          {signature, kGspSignatureBytes, {}},
                          {".fwversion", sizeof(revision), {}}};
    char version[sizeof(revision)];
    if (files.gsp.bytes != (legacy ? kTuringGspFileBytes : kGspFileBytes) ||
        !elf_sections(files.gsp, true, 243, gsp, 3) ||
        !read_firmware(files.gsp, gsp[2].range, version) || memcmp(version, revision, sizeof(revision)))
        return legacy ? kTuringGspFile : kGspFile;
    if (legacy)
    {
        if (files.bootloader.bytes != kTuringBootloaderFileBytes ||
            !parse_bootloader(files.bootloader, kTuringBootloaderBytes, layout.gsp, true))
            return kTuringBootloaderFile;
        const FirmwareFile &booter = tu11x ? files.alternate_booter : files.booter;
        if (booter.bytes != (tu11x ? kTu11xBooterFileBytes : kTu10xBooterFileBytes) ||
            !parse_falcon_booter(booter, tu11x ? kTu11xBooterBytes : kTu10xBooterBytes, layout.booter, true))
            return tu11x ? kTu11xBooterFile : kTu10xBooterFile;
        if (files.generic_loader.bytes != kTuringLoaderFileBytes || !files.generic_loader.read)
            return kTuringLoaderFile;
    }
    else if (files.bootloader.bytes != (ampere ? kAmpereBootloaderFileBytes : kAdaBootloaderFileBytes) ||
             !parse_bootloader(files.bootloader, ampere ? kAmpereBootloaderBytes : kAdaBootloaderBytes, layout.gsp))
        return ampere ? kAmpereBootloaderFile : kAdaBootloaderFile;
    else if (files.booter.bytes != (ampere ? kAmpereBooterFileBytes : kAdaBooterFileBytes) ||
             !parse_falcon_booter(files.booter, ampere ? kAmpereBooterBytes : kAdaBooterBytes, layout.booter))
        return ampere ? kAmpereBooterFile : kAdaBooterFile;
    layout.gsp.image = gsp[0].range;
    layout.gsp.image_signature = gsp[1].range;
    result = layout;
    return nullptr;
}

bool parse_falcon_vbios(const FirmwareFile &rom, FalconVbiosLayout &result, bool legacy)
{
    result = {};
    if (rom.bytes > kFalconRomBytes) return false;
    FirmwareRange range{};
    uint64_t adjustment;
    if (!pci_rom_extent(rom, range, adjustment)) return false;
    FirmwareFile bios = rom;
    bios.bytes = range.offset + range.bytes;
    constexpr uint32_t window = 512;
    constexpr char bit_magic[] = "\xff\xb8" "BIT";
    uint8_t block[window + sizeof(bit_magic) - 1];
    for (uint64_t offset = range.offset; offset < bios.bytes; offset += window)
    {
        const uint64_t remaining = bios.bytes - offset;
        const uint32_t bytes = remaining < sizeof(block) ? uint32_t(remaining) : sizeof(block);
        if (bytes < sizeof(bit_magic)) break;
        if (!read_firmware(bios, {offset, bytes}, block)) return false;
        for (uint32_t i = 0; i < window && i + sizeof(bit_magic) <= bytes; ++i)
            if (!memcmp(block + i, bit_magic, sizeof(bit_magic)) &&
                fwsec_from_bit(bios, offset + i, range.offset, adjustment, result, legacy))
                return true;
    }
    return false;
}
} // namespace gpu::nvidia

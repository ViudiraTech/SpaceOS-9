#include "falcon.h"

namespace gpu::nvidia {
namespace {
// GA102 secure Falcon interface, also selected by R570 on AD10x.
constexpr uint32_t kEngine = 0x3c0, kFbif = 0x600, kSecond = 0x1000;
constexpr uint32_t kMailbox0 = 0x40, kMailbox1 = 0x44, kRm = 0x84, kHwcfg2 = 0xf4;
constexpr uint32_t kCpu = 0x100, kBootvec = 0x104, kDmaControl = 0x10c;
constexpr uint32_t kDmaBase = 0x110, kDmaDestination = 0x114, kDmaCommand = 0x118;
constexpr uint32_t kDmaOffset = 0x11c, kDmaBaseHigh = 0x128, kCpuAlias = 0x130;
constexpr uint32_t kBromAlgorithm = 0x180, kBromUcode = 0x198, kBromEngine = 0x19c, kBromSignature = 0x210;
constexpr uint32_t kBcr = 0x668, kBcrValid = 1, kBcrRiscv = 1U << 4, kBcrFetch = 1U << 8;
constexpr uint32_t kDmaFull = 1, kDmaIdle = 2, kDmaChunk = 256, kDmaRead = 6U << 8;
constexpr uint32_t kDmaSecureImem = (1U << 4) | (1U << 2);
constexpr uint32_t kCpuStart = 1U << 1, kCpuHalted = 1U << 4, kCpuAliasEnabled = 1U << 6;
constexpr uint32_t kRiscvEnabled = 1U << 10, kScrubbing = 1U << 12, kResetReady = 1U << 31;
constexpr uint64_t kTimeout = 3000000000ULL, kPreResetTimeout = 150000;
// TU10x/TU11x Falcon V4 host memory ports and generic loader.
constexpr uint32_t kHwcfg = 0x108, kImemControl = 0x180, kImemData = 0x184, kImemTag = 0x188;
constexpr uint32_t kDmemControl = 0x1c0, kDmemData = 0x1c4, kAutoIncrement = 1U << 24;
constexpr uint32_t kSecureBlock = 1U << 28, kTuringMemoryLimit = 1U << 16;
constexpr uint32_t kLoaderDmaContext = 4, kLoaderTag = 0xfd;

struct TuringLoaderDescriptor
{
    uint32_t reserved[4]{}, signature[4]{};
    uint32_t dma_context, code_low, code_high, nonsecure_offset, nonsecure_bytes, secure_offset, secure_bytes;
    uint32_t entry, data_low, data_high, data_bytes, argc{}, argv{};
};
static_assert(sizeof(TuringLoaderDescriptor) == 84 && __builtin_offsetof(TuringLoaderDescriptor, data_bytes) == 72);

G2DStatus wait_register(const BootRegisters &io, uint32_t reg, uint32_t mask, uint32_t expected,
                        uint32_t &last, uint64_t timeout = kTimeout)
{
    const uint64_t start = gpu_now_ns();
    for (;;)
    {
        last = io.read32(io.context, reg);
        if (!falcon_register_valid(last)) return G2D_DEVICE_LOST;
        if ((last & mask) == expected) return G2D_OK;
        const uint64_t elapsed = gpu_now_ns() - start;
        if (elapsed >= timeout) return G2D_TIMED_OUT;
        const uint64_t left = timeout - elapsed;
        gpu_sleep_ns(left < 1000000 ? left : 1000000);
    }
}

G2DStatus upload(const BootRegisters &io, uint32_t base, FalconDma &dma, uint64_t source,
                 uint32_t virtual_offset, uint32_t destination, uint32_t bytes, uint32_t command, uint32_t &last)
{
    G2DStatus status = wait_register(io, base + kDmaCommand, kDmaFull, 0, last);
    if (status != G2D_OK) return status;
    io.write32(io.context, base + kDmaBase, uint32_t(source >> 8));
    io.write32(io.context, base + kDmaBaseHigh, uint32_t(source >> 40));
    for (uint32_t offset = 0; offset < bytes; offset += kDmaChunk)
    {
        status = wait_register(io, base + kDmaCommand, kDmaFull, 0, last);
        if (status != G2D_OK) return status;
        io.write32(io.context, base + kDmaDestination, destination + offset);
        io.write32(io.context, base + kDmaOffset, virtual_offset + offset);
        dma.retained = true;
        io.write32(io.context, base + kDmaCommand, command);
    }
    status = wait_register(io, base + kDmaCommand, kDmaIdle, kDmaIdle, last);
    if (status == G2D_OK) dma.retained = false;
    return status;
}

bool region_fits(uint64_t offset, uint64_t bytes, uint64_t capacity)
{
    return bytes && offset <= capacity && bytes <= capacity - offset;
}

void turing_dmem(const BootRegisters &io, uint32_t base, uint32_t offset, const void *data, uint32_t bytes)
{
    const auto *const source = static_cast<const uint8_t *>(data);
    io.write32(io.context, base + kDmemControl, kAutoIncrement | offset);
    for (uint32_t index = 0; index < bytes; index += sizeof(uint32_t))
    {
        uint32_t word;
        __builtin_memcpy(&word, source + index, sizeof(word));
        io.write32(io.context, base + kDmemData, word);
    }
}

void turing_imem(const BootRegisters &io, uint32_t base, uint32_t offset, const void *data, uint32_t bytes,
                 uint32_t tag, bool secure)
{
    const auto *const source = static_cast<const uint8_t *>(data);
    io.write32(io.context, base + kImemControl, kAutoIncrement | offset | (secure ? kSecureBlock : 0));
    for (uint32_t index = 0; index < bytes; index += sizeof(uint32_t))
    {
        if (index % kDmaChunk == 0)
            io.write32(io.context, base + kImemTag, tag++);
        uint32_t word;
        __builtin_memcpy(&word, source + index, sizeof(word));
        io.write32(io.context, base + kImemData, word);
    }
}

BootResult turing_start(const BootRegisters &io, uint32_t base, const char *stage, FalconDma &dma, uint64_t metadata)
{
    const uint32_t cpu = io.read32(io.context, base + kCpu);
    if (!falcon_register_valid(cpu)) return {stage, G2D_DEVICE_LOST, cpu};
    if (metadata)
    {
        io.write32(io.context, base + kMailbox0, uint32_t(metadata));
        io.write32(io.context, base + kMailbox1, uint32_t(metadata >> 32));
    }
    dma.started = dma.retained = true;
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    io.write32(io.context, base + (cpu & kCpuAliasEnabled ? kCpuAlias : kCpu), kCpuStart);
    uint32_t last;
    const G2DStatus status = wait_register(io, base + kCpu, kCpuHalted, kCpuHalted, last);
    if (status != G2D_OK) return {stage, status, last, nullptr, true};
    if (!metadata) return {stage, G2D_OK, 0, nullptr, true};
    const uint32_t reply = io.read32(io.context, base + kMailbox0);
    return {stage, reply ? G2D_DEVICE_LOST : G2D_OK, reply, nullptr, true};
}
} // namespace

BootResult reset_falcon(const BootRegisters &io, FalconEngine engine, uint32_t chip, bool riscv, bool turing,
                        uint64_t budget_ns)
{
    const uint32_t base = uint32_t(engine);
    const char *const stage = riscv ? "falcon-gsp-riscv-reset" :
                              engine == FalconEngine::Gsp ? "falcon-fwsec-reset" : "falcon-sec2-reset";
    const uint64_t started = gpu_now_ns();
    auto limit = [&](uint64_t timeout) {
        const uint64_t elapsed = gpu_now_ns() - started;
        const uint64_t left = elapsed < budget_ns ? budget_ns - elapsed : 0;
        return left < timeout ? left : timeout;
    };
    uint32_t last;
    if (!turing)
    {
        const G2DStatus status = wait_register(io, base + kHwcfg2, kResetReady, kResetReady, last, limit(kPreResetTimeout));
        // The GA102 RESET_READY erratum makes this wait advisory on responsive hardware.
        if (status == G2D_DEVICE_LOST) return {stage, status, last};
    }
    if (!limit(kTimeout)) return {stage, G2D_TIMED_OUT};
    const uint32_t control = io.read32(io.context, base + kEngine);
    if (!falcon_register_valid(control)) return {stage, G2D_DEVICE_LOST, control};
    io.write32(io.context, base + kEngine, control | 1U);
    for (uint32_t i = 0; i < 10; ++i) io.read32(io.context, base + kEngine);
    io.write32(io.context, base + kEngine, control & ~1U);
    for (uint32_t i = 0; i < 10; ++i) io.read32(io.context, base + kEngine);
    if (turing)
    {
        const G2DStatus status = wait_register(io, base + kDmaControl, 6, 0, last, limit(kTimeout));
        if (status != G2D_OK) return {stage, status, last};
        // TU10x/TU11x Booter starts the RISC-V core after Falcon reset.
        io.write32(io.context, base + kRm, chip);
        return {stage, G2D_OK};
    }
    G2DStatus status = wait_register(io, base + kHwcfg2, kScrubbing, 0, last, limit(kTimeout));
    if (status != G2D_OK) return {stage, status, last};
    if (riscv && !(last & kRiscvEnabled)) return {stage, G2D_UNSUPPORTED, last};
    if (last & kRiscvEnabled)
    {
        const uint32_t reg = base + kSecond + kBcr;
        const uint32_t core = io.read32(io.context, reg);
        if (!falcon_register_valid(core)) return {stage, G2D_DEVICE_LOST, core};
        if (riscv || (core & kBcrRiscv))
        {
            if (!limit(kTimeout)) return {stage, G2D_TIMED_OUT};
            io.write32(io.context, reg, riscv ? kBcrValid | kBcrRiscv | kBcrFetch : 0);
            status = wait_register(io, reg, kBcrValid | kBcrRiscv, kBcrValid | (riscv ? kBcrRiscv : 0), last,
                                   limit(kTimeout));
            if (status != G2D_OK) return {stage, status, last};
        }
    }
    if (!riscv) io.write32(io.context, base + kRm, chip);
    return {stage, G2D_OK};
}

BootResult run_falcon(const BootRegisters &io, FalconEngine engine, const FalconFirmwareLayout &fw,
                         FalconDma &dma, uint64_t metadata)
{
    const bool sec2 = engine == FalconEngine::Sec2;
    const uint32_t base = uint32_t(engine);
    const char *const dma_stage = sec2 ? "falcon-sec2-dma" : "falcon-fwsec-dma";
    const char *const run_stage = sec2 ? "falcon-sec2-execute" : "falcon-fwsec-execute";
    const uint64_t physical = dma.buffer.physical;
    const uint64_t code = physical + fw.code_offset, data = physical + fw.data_offset;
    constexpr uint32_t address_limit = 1U << 24;
    if (!physical || !dma.buffer.data || dma.retained || dma.started || physical >= (1ULL << 32) ||
        dma.buffer.bytes > (1ULL << 32) - physical || fw.code_entry > code ||
        ((physical | fw.code_offset | fw.code_bytes | fw.code_address | fw.code_entry |
          fw.data_offset | fw.data_bytes | fw.data_address) & (kDmaChunk - 1)) ||
        !region_fits(fw.code_offset, fw.code_bytes, dma.buffer.bytes) ||
        !region_fits(fw.data_offset, fw.data_bytes, dma.buffer.bytes) ||
        !region_fits(fw.code_address, fw.code_bytes, address_limit) ||
        !region_fits(fw.code_entry, fw.code_bytes, 1ULL << 32) ||
        !region_fits(fw.data_address, fw.data_bytes, address_limit) || fw.signature_offset < fw.data_offset ||
        !region_fits(fw.signature_offset - fw.data_offset, kFalconSignatureBytes, fw.data_bytes))
        return {dma_stage, G2D_INVALID};

    const uint32_t fbif_control = io.read32(io.context, base + kFbif + 0x24);
    const uint32_t translation = io.read32(io.context, base + kFbif);
    if (!falcon_register_valid(fbif_control) || !falcon_register_valid(translation))
        return {dma_stage, G2D_DEVICE_LOST};
    io.write32(io.context, base + kFbif + 0x24, fbif_control | (1U << 7));
    io.write32(io.context, base + kDmaControl, 0);
    io.write32(io.context, base + kFbif, (translation & ~7U) | 5U); // Coherent system, physical.
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    uint32_t last;
    G2DStatus status = upload(io, base, dma, code - fw.code_entry, fw.code_entry, fw.code_address,
                              fw.code_bytes, kDmaRead | kDmaSecureImem, last);
    if (status == G2D_OK)
        status = upload(io, base, dma, data, 0, fw.data_address, fw.data_bytes, kDmaRead, last);
    if (status != G2D_OK) return {dma_stage, status, last, nullptr, dma.retained};

    const uint32_t cpu = io.read32(io.context, base + kCpu);
    if (!falcon_register_valid(cpu)) return {run_stage, G2D_DEVICE_LOST, cpu};
    const uint32_t second = base + kSecond;
    // BROM authenticates the production signature installed in Falcon DMEM.
    io.write32(io.context, second + kBromSignature, fw.signature_offset - fw.data_offset);
    io.write32(io.context, second + kBromEngine, fw.engine_mask);
    io.write32(io.context, second + kBromUcode, fw.ucode_id);
    io.write32(io.context, second + kBromAlgorithm, 1); // RSA-3072.
    io.write32(io.context, base + kBootvec, fw.code_entry);
    if (metadata)
    {
        io.write32(io.context, base + kMailbox0, uint32_t(metadata));
        io.write32(io.context, base + kMailbox1, uint32_t(metadata >> 32));
    }
    dma.started = dma.retained = true;
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    io.write32(io.context, base + (cpu & kCpuAliasEnabled ? kCpuAlias : kCpu), kCpuStart);
    status = wait_register(io, base + kCpu, kCpuHalted, kCpuHalted, last);
    if (status != G2D_OK) return {run_stage, status, last, nullptr, true};
    status = wait_register(io, base + kDmaCommand, kDmaIdle, kDmaIdle, last);
    if (status != G2D_OK) return {run_stage, status, last, nullptr, true};
    // A fresh FRTS or GSP response proves that this invocation of the firmware ran.
    if (!sec2) return {run_stage, G2D_OK, 0, nullptr, true};
    const uint32_t reply = io.read32(io.context, base + kMailbox0);
    return {run_stage, reply ? G2D_DEVICE_LOST : G2D_OK, reply, nullptr, true};
}

BootResult run_turing_fwsec(const BootRegisters &io, const FalconFirmwareLayout &fw, FalconDma &dma,
                           const uint32_t (&loader)[kTuringLoaderBytes / sizeof(uint32_t)])
{
    constexpr uint32_t base = uint32_t(FalconEngine::Gsp);
    constexpr const char *stage = "turing-fwsec-loader";
    const uint64_t physical = dma.buffer.physical;
    const auto &ns = fw.nonsecure_code;
    if (!physical || !dma.buffer.data || dma.retained || dma.started || physical >= (1ULL << 32) ||
        dma.buffer.bytes > (1ULL << 32) - physical ||
        ((physical | fw.code_offset | fw.data_offset) & (kDmaChunk - 1)) || ns.offset ||
        ns.bytes != fw.code_offset || !region_fits(fw.code_offset, fw.code_bytes, fw.data_offset) ||
        !region_fits(fw.data_offset, fw.data_bytes, dma.buffer.bytes))
        return {stage, G2D_INVALID};

    const uint32_t hwcfg = io.read32(io.context, base + kHwcfg);
    const uint32_t control = io.read32(io.context, base + kFbif + 0x24);
    const uint32_t translation_reg = base + kFbif + kLoaderDmaContext * sizeof(uint32_t);
    const uint32_t translation = io.read32(io.context, translation_reg);
    if (!falcon_register_valid(hwcfg) || !falcon_register_valid(control) || !falcon_register_valid(translation))
        return {stage, G2D_DEVICE_LOST};
    const uint32_t imem = (hwcfg & 0x1ff) * kDmaChunk;
    if (imem > kTuringMemoryLimit || imem < kTuringLoaderBytes ||
        fw.code_offset + fw.code_bytes > imem - kTuringLoaderBytes || fw.data_bytes > kTuringMemoryLimit)
        return {stage, G2D_UNSUPPORTED, hwcfg};

    const uint64_t data = physical + fw.data_offset;
    const TuringLoaderDescriptor descriptor{{}, {}, kLoaderDmaContext, uint32_t(physical), uint32_t(physical >> 32),
                                           0, uint32_t(ns.bytes), fw.code_offset, fw.code_bytes, 0,
                                           uint32_t(data), uint32_t(data >> 32), fw.data_bytes};
    io.write32(io.context, base + kFbif + 0x24, control | (1U << 7));
    io.write32(io.context, base + kDmaControl, 0);
    io.write32(io.context, translation_reg, (translation & ~7U) | 5U);
    turing_dmem(io, base, 0, &descriptor, sizeof(descriptor));
    turing_imem(io, base, imem - kTuringLoaderBytes, loader, sizeof(loader), kLoaderTag, false);
    io.write32(io.context, base + kBootvec, kLoaderTag * kDmaChunk);
    return turing_start(io, base, "turing-fwsec-execute", dma, 0);
}

BootResult run_turing_booter(const BootRegisters &io, const FalconFirmwareLayout &fw, FalconDma &dma,
                            uint64_t metadata)
{
    constexpr uint32_t base = uint32_t(FalconEngine::Sec2);
    constexpr const char *stage = "turing-sec2-imem";
    const auto &ns = fw.nonsecure_code;
    if (!metadata || !dma.buffer.data || dma.retained || dma.started || ns.offset || !ns.bytes ||
        ns.bytes != fw.code_offset || ((ns.bytes | fw.code_bytes | fw.data_offset | fw.data_bytes) & 255) ||
        !region_fits(fw.code_offset, fw.code_bytes, fw.data_offset) ||
        !region_fits(fw.data_offset, fw.data_bytes, dma.buffer.bytes) || fw.data_bytes > kTuringMemoryLimit)
        return {stage, G2D_INVALID};

    const uint32_t hwcfg = io.read32(io.context, base + kHwcfg);
    const uint32_t control = io.read32(io.context, base + kFbif + 0x24);
    if (!falcon_register_valid(hwcfg) || !falcon_register_valid(control))
        return {stage, G2D_DEVICE_LOST};
    const uint32_t imem = (hwcfg & 0x1ff) * kDmaChunk;
    if (fw.code_offset + fw.code_bytes > imem || fw.code_offset + fw.code_bytes > kTuringMemoryLimit)
        return {stage, G2D_UNSUPPORTED, hwcfg};

    const auto *const image = static_cast<const uint8_t *>(dma.buffer.data);
    io.write32(io.context, base + kFbif + 0x24, control | (1U << 7));
    io.write32(io.context, base + kDmaControl, 0);
    turing_imem(io, base, 0, image, uint32_t(ns.bytes), 0, false);
    turing_imem(io, base, fw.code_offset, image + fw.code_offset, fw.code_bytes, fw.code_offset / kDmaChunk, true);
    turing_dmem(io, base, 0, image + fw.data_offset, fw.data_bytes);
    io.write32(io.context, base + kBootvec, 0);
    return turing_start(io, base, "turing-sec2-execute", dma, metadata);
}
} // namespace gpu::nvidia

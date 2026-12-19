#pragma once

#include "boot.h"

namespace gpu::nvidia {
enum class FalconEngine : uint32_t
{
    Gsp = 0x110000,
    Sec2 = 0x840000
};

struct FalconDma
{
    GpuDmaBuffer buffer{};
    bool retained{}, started{};

    ~FalconDma()
    {
        if (!retained) gpu_dma_release(&buffer);
    }
};

constexpr bool falcon_register_valid(uint32_t value)
{
    return value != __UINT32_MAX__ && (value & 0xffff0000U) != 0xbadf0000U;
}

BootResult reset_falcon(const BootRegisters &io, FalconEngine engine, uint32_t chip, bool riscv = false,
                        bool turing = false, uint64_t budget_ns = __UINT64_MAX__);
BootResult run_falcon(const BootRegisters &io, FalconEngine engine, const FalconFirmwareLayout &code,
                         FalconDma &dma, uint64_t metadata = 0);
BootResult run_turing_fwsec(const BootRegisters &io, const FalconFirmwareLayout &code, FalconDma &dma,
                           const uint32_t (&loader)[kTuringLoaderBytes / sizeof(uint32_t)]);
BootResult run_turing_booter(const BootRegisters &io, const FalconFirmwareLayout &code, FalconDma &dma,
                            uint64_t metadata);
} // namespace gpu::nvidia

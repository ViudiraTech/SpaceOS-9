#pragma once

#include <graphics/gpu_platform.h>

namespace gpu {
enum class IntelGen95
{
    None,
    KabyLake,
    CoffeeLake,
    WhiskeyLake,
    AmberLakeKaby,
    AmberLakeCoffee,
    CometLake
};

// Client Gen9.5 PCI IDs. The CPU generation alone does not identify graphics IP.
constexpr IntelGen95 intel_gen95(const GpuPciDevice &pci)
{
    if (pci.vendor != 0x8086 || (pci.class_code >> 16) != 3) return IntelGen95::None;
    switch (pci.device)
    {
    case 0x5902: case 0x5906: case 0x5908: case 0x590a: case 0x590b: case 0x590e:
    case 0x5912: case 0x5913: case 0x5915: case 0x5916: case 0x5917: case 0x591a:
    case 0x591b: case 0x591d: case 0x591e: case 0x5921: case 0x5923: case 0x5926:
    case 0x5927: case 0x593b:
        return IntelGen95::KabyLake;
    case 0x3e90: case 0x3e91: case 0x3e92: case 0x3e93: case 0x3e94: case 0x3e96:
    case 0x3e98: case 0x3e99: case 0x3e9a: case 0x3e9b: case 0x3e9c:
    case 0x3ea5: case 0x3ea6: case 0x3ea7: case 0x3ea8: case 0x3ea9:
        return IntelGen95::CoffeeLake;
    case 0x3ea0: case 0x3ea1: case 0x3ea2: case 0x3ea3: case 0x3ea4:
        return IntelGen95::WhiskeyLake;
    case 0x591c: case 0x87c0:
        return IntelGen95::AmberLakeKaby;
    case 0x87ca:
        return IntelGen95::AmberLakeCoffee;
    case 0x9b21: case 0x9b41: case 0x9ba2: case 0x9ba4: case 0x9ba5: case 0x9ba8:
    case 0x9baa: case 0x9bac: case 0x9bc2: case 0x9bc4: case 0x9bc5: case 0x9bc6:
    case 0x9bc8: case 0x9bca: case 0x9bcc: case 0x9be6: case 0x9bf6:
        return IntelGen95::CometLake;
    default:
        return IntelGen95::None;
    }
}

constexpr uint32_t kGen95Fuse = 0x9120, kGen95EuDisable = 0x9134;
constexpr uint32_t kGen95MaxThreads = 72 * 7;

struct IntelGen95Render
{
    uint32_t threads{}, rpcs{};
    bool kaby_lake{}, early_kaby_lake{};
};

inline IntelGen95Render intel_gen95_render(const GpuPciDevice &pci, uint32_t fuse, const uint32_t (&disable)[3])
{
    const auto chip = intel_gen95(pci);
    const uint32_t slices = (fuse >> 25) & 7, subslices = ~(fuse >> 20) & 15;
    if (chip == IntelGen95::None || !slices || !subslices || fuse == ~0U) return {};
    uint32_t eus = 0;
    for (uint32_t s = 0; s < 3; ++s)
    {
        if (!(slices & (1U << s))) continue;
        for (uint32_t ss = 0; ss < 4; ++ss)
        {
            if (!(subslices & (1U << ss))) continue;
            const uint32_t active = (~disable[s] >> (ss * 8)) & 255;
            if (!active) return {};
            eus += __builtin_popcount(active);
        }
    }
    if (eus * 7 > kGen95MaxThreads) return {};
    const uint32_t slice_count = __builtin_popcount(slices);
    const uint32_t subslice_count = slice_count * __builtin_popcount(subslices);
    uint32_t rpcs = 0;
    // Request the full slice/EU configuration. Hardware applies its fuse mask
    // to the eight EU slots in each subslice when making this request.
    if (slice_count > 1) rpcs |= (1U << 31) | (1U << 18) | (slice_count << 15);
    if (eus > subslice_count * 2) rpcs |= (1U << 31) | 0x88U;
    const bool kaby = chip == IntelGen95::KabyLake || chip == IntelGen95::AmberLakeKaby;
    return {eus * 7, rpcs, kaby, chip == IntelGen95::KabyLake && pci.revision < 2};
}
} // namespace gpu

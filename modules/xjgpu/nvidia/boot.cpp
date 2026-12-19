#include "boot.h"

#include <graphics/accel2d_queue.h>

#include "falcon.h"
#include "gsp_queue.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu::nvidia {
namespace {
constexpr uint32_t kBoot42 = 0xa00;
constexpr uint32_t kRomBase = 0x300000;
constexpr uint32_t kAdaEepromGrant = 0x1400;
constexpr uint32_t kEepromValid = 1U << 3, kEepromRequest = 1U << 4, kEepromAllow = 1U << 5;
constexpr uint32_t kSec2VersionBase = 0x824140, kGspVersionBase = 0x8241c0;
static_assert(kRomBase + kFalconRomBytes <= kFalconProbeBarBytes && kGspVersionBase + 16 * 4 <= kFalconProbeBarBytes);
constexpr uint32_t kGfwAccess = 0x118128, kGfwProgress = 0x118234;
constexpr uint32_t kGspCpu = 0x110100, kGspMailbox0 = 0x110040, kGspMailbox1 = 0x110044;
constexpr uint32_t kGspCpuAlias = 0x110130, kGspDmaControl = 0x11010c, kGspFbifControl = 0x110624;
constexpr uint32_t kGspCoreLimit = 0x112000, kCpuStart = 1U << 1, kCpuHalted = 1U << 4, kCpuAliasEnabled = 1U << 6;
constexpr uint32_t kGspOs = 0x110080, kRiscvCpu = 0x111388;
constexpr uint32_t kRiscvActive = 1U << 7;
constexpr uint32_t kTuringRiscvStatus = 0x111240;
constexpr uint32_t kVgaWorkspace = 0x625f04, kFrtsError = 0x1438, kWpr2Low = 0x1fa824;
constexpr uint32_t kBar1Block = 0x1704, kRasterCounterV3 = 0x616330;
constexpr uint32_t kLoadVCounterV5 = 0x616320, kDisplayHeadStride = 2048, kDisplayHeads = 8;
constexpr uint32_t kAllDisplayHeads = (1U << kDisplayHeads) - 1;
constexpr uint32_t kThermScratch = 0xad00bc, kFspReady = 0xff;
constexpr uint32_t kWpr2High = 0x1fa828, kVramMib = 0x1183a4;
constexpr uint32_t kTuringMemoryRange = 0x100ce0;
constexpr uint32_t kFspEmemc = 0x8f2ac0, kFspEmemd = 0x8f2ac4;
constexpr uint32_t kFspHead = 0x8f2c00, kFspTail = 0x8f2c04;
constexpr uint32_t kFspMessageHead = 0x8f2c80, kFspMessageTail = 0x8f2c84;
constexpr uint32_t kGspHwcfg2 = 0x1100f4, kRiscvPrivilegeLock = 1U << 13;
constexpr uint32_t kGspQueueKick = 0x110c00;
constexpr uint32_t kVendorMessage = 0x0010de7e, kSinglePacket = 3U << 30;
constexpr uint32_t kCotRequest = 0x14, kCotResponse = 0x15, kFspChannelBytes = 1024;
constexpr uint32_t kGspGuestInfo = 1, kGspGuestInfoExt = 64, kGspGetStaticInfo = 65;
constexpr uint32_t kGspSystemInfo = 72, kGspRegistry = 73;
constexpr uint32_t kRpcVersionMajor = 0x29, kRpcVersionMinor = 0x0c, kRpcBuildChangelist = 36467544;
constexpr uint32_t kGspFirstEvent = 0x1000;
constexpr uint32_t kGspInitDone = 0x1001, kGspCpuSequencer = 0x1002, kGspRc = 0x1004;
constexpr uint32_t kGspMmuFault = 0x1005, kGspOsErrorLog = 0x1006;
constexpr uint32_t kOsErrorLogBytes = 272; // OS_ERROR_LOG v17.00, beginning with the Xid.
constexpr uint32_t kCorrectedEccRateXid = 92, kRecoveryActionChangedXid = 154;
constexpr uint32_t kSequenceHeaderWords = 10, kSequenceSaveSlots = 8;
constexpr uint32_t kPciCommand = 4, kPciIo = 1, kPciMemory = 2, kPciBusMaster = 4;
constexpr uint32_t kPciBar0 = 0x10, kPciBarCount = 6;
constexpr uint32_t kBootBars[] = {0, 1, 3};
constexpr uint32_t kPciCapabilities = 1U << 20, kPciCapabilityPointer = 0x34, kPciPowerCapability = 1;
constexpr uint32_t kPciPowerMask = 3, kPciD3hot = 3, kPciNoSoftReset = 1U << 3, kPciPmeStatus = 1U << 15;
constexpr uint64_t kPciPowerRecoveryNs = 10000000;
constexpr uint64_t kPollNs = 1000000, kFspTimeoutNs = 3000000000, kGspTimeoutNs = 10000000000;
constexpr uint64_t kSecureBootTimeoutNs = 5000000000ULL;
constexpr uint64_t kFrtsBytes = 0x100000, kFrtsFromVramEnd = 0x1c00000;
constexpr uint64_t kCoherentSystem = 1;

uint32_t blackwell_model(uint32_t boot42)
{
    // PMC_BOOT_42[29:20] includes the architecture and implementation.
    switch ((boot42 >> 20) & 0x3ff)
    {
    case 0x1b2: return 202;
    case 0x1b3: return 203;
    case 0x1b5: return 205;
    case 0x1b6: return 206;
    case 0x1b7: return 207;
    default: return 0;
    }
}

uint32_t falcon_model(uint32_t boot42, GspArchitecture architecture)
{
    const uint32_t chip = (boot42 >> 20) & 0x3ff;
    switch (chip)
    {
    case 0x162: case 0x164: case 0x166:
        if (architecture == GspArchitecture::Turing) return 100 + (chip & 15);
        break;
    case 0x167: case 0x168:
        if (architecture == GspArchitecture::Turing) return chip == 0x167 ? 117 : 116;
        break;
    case 0x172: case 0x173: case 0x174: case 0x176: case 0x177:
        if (architecture == GspArchitecture::Ampere) return 100 + (chip & 15);
        break;
    case 0x192: case 0x193: case 0x194: case 0x196: case 0x197:
        if (architecture == GspArchitecture::Ada) return 100 + (chip & 15);
        break;
    }
    return 0;
}

// GSP queue backing store is a PFN vector followed by the two rings.
constexpr uint32_t kQueuePages = 1 + 2 * kGspQueueBytes / kPageBytes;
constexpr uint32_t kTableEntries = kPageBytes / sizeof(uint64_t);
constexpr uint32_t kImagePages = kGspImageBytes / kPageBytes;
constexpr uint32_t kLeafPages = (kImagePages + kTableEntries - 1) / kTableEntries;
constexpr uint32_t kImageChunkBytes = kTableEntries * kPageBytes;
static_assert(kGspImageBytes % kPageBytes == 0 && kLeafPages <= kTableEntries);

struct GspBootArguments
{
    uint64_t shared_memory;
    uint32_t page_count, reserved;
    uint64_t command_offset, status_offset;
    uint8_t suspend_arguments[16];
    uint8_t use_dmem_stack, reserved2[7];
    uint64_t profiler_address, profiler_size;
};

struct LibosRegion
{
    uint64_t identifier, address, size;
    uint8_t kind, location, reserved[6];
};

struct FmcBootParameters
{
    uint64_t init;
    struct
    {
        uint32_t target, size;
        uint64_t descriptor, carveout;
        uint32_t carveout_size;
        uint8_t boot_rm, reserved[3];
    } wpr;
    struct
    {
        uint32_t target, reserved;
        uint64_t address;
    } rm;
    uint8_t spdm[24];
};

struct WprMetadata
{
    uint64_t magic, revision, image_table, image_size, bootloader, bootloader_size;
    uint64_t boot_code, boot_data, boot_manifest, signature, signature_size;
    uint64_t reserved_start, non_wpr_offset, non_wpr_size;
    uint64_t wpr_start, heap_offset, heap_size, firmware_offset, boot_offset;
    uint64_t frts_offset, frts_size, wpr_end, vram_size, vga_offset, vga_size;
    uint64_t boot_count;
    uint8_t partition_rpc[32], vf_heap_partitions, flags, reserved[2];
    uint32_t pmu_size;
    uint64_t verified;
};

struct __attribute__((packed)) CotPayload
{
    uint16_t version, size;
    uint64_t fmc, frts_sysmem;
    uint32_t frts_sysmem_size;
    uint64_t frts_vram_offset;
    uint32_t frts_vram_size;
    uint8_t hash[48], key[384], signature[384];
    uint64_t fmc_arguments;
};

struct CotPacket
{
    uint32_t mctp, nvdm;
    CotPayload payload;
};

struct SystemInfo
{
    uint64_t bar0, bar1, bar3, bar_io, bdf;
    uint8_t host_addresses[24];
    uint64_t console_bytes, max_user_va;
    uint32_t mirror_base, mirror_size, pci_device, subsystem, revision;
    uint8_t platform_data[740];
    uint8_t passthrough, options[55], primary, display_options[23];
    uint64_t host_page_size;
    uint8_t gsp_nocat_enabled, s0ix_supported;
    uint16_t virtual_config_bits;
    uint32_t reserved;
};

// SET_GUEST_SYSTEM_INFO v03.00. This is the version exchange that follows
// firmware readiness, separate from the PCI information sent before boot.
struct GuestInfo
{
    uint32_t major, minor, driver_version_bytes, branch_bytes, title_bytes, changelist;
    char driver_version[256], branch[256], title[256];
};

// SET_GUEST_SYSTEM_INFO_EXT v25.1B in R570.190.
struct GuestInfoExt
{
    char branch[256];
    uint32_t domain;
    uint16_t bus, device;
    uint32_t grid_csp;
};

struct FramebufferRegion
{
    uint64_t first, last, reserved_bytes;
    uint32_t performance;
    uint8_t compression, scanout, protected_region, legacy_types[17];
};
static_assert(sizeof(FramebufferRegion) == 48);

struct StaticInfo
{
    uint8_t capabilities[344];
    uint32_t region_count, padding;
    FramebufferRegion regions[16];
    uint8_t virtual_functions[84];
    uint32_t engine_caps[3];
    uint8_t poison_fuse_and_padding[8];
    uint64_t vram_bytes;
    uint8_t display_and_board[368];
    uint32_t internal_client, internal_device, internal_subdevice;
    uint8_t remaining[44];
};

constexpr char kSavePciConfiguration[] = "RMForcePcieConfigSave";
struct RegistryTable
{
    uint32_t size, entries;
    uint32_t name_offset;
    uint8_t type, reserved[3];
    uint32_t data, length;
    char name[sizeof(kSavePciConfiguration)];
};

static_assert(sizeof(GspBootArguments) == 72 && __builtin_offsetof(GspBootArguments, use_dmem_stack) == 48);
static_assert(sizeof(LibosRegion) == 32 && __builtin_offsetof(LibosRegion, kind) == 24);
static_assert(sizeof(FmcBootParameters) == 80 && __builtin_offsetof(FmcBootParameters, rm) == 40);
static_assert(sizeof(WprMetadata) == 256 && __builtin_offsetof(WprMetadata, pmu_size) == 244);
static_assert(__builtin_offsetof(WprMetadata, flags) == 241);
static_assert(sizeof(CotPayload) == 860 && __builtin_offsetof(CotPayload, fmc_arguments) == 852);
static_assert(sizeof(CotPacket) == 868 && sizeof(CotPacket) <= kFspChannelBytes);
static_assert(sizeof(SystemInfo) == 936 && __builtin_offsetof(SystemInfo, passthrough) == 840);
static_assert(sizeof(GuestInfo) == 792 && __builtin_offsetof(GuestInfo, driver_version) == 24);
static_assert(sizeof(GuestInfoExt) == 268 && __builtin_offsetof(GuestInfoExt, domain) == 256 &&
              __builtin_offsetof(GuestInfoExt, grid_csp) == 264);
static_assert(__builtin_offsetof(SystemInfo, console_bytes) == 64 &&
              __builtin_offsetof(SystemInfo, primary) == 896 &&
              __builtin_offsetof(SystemInfo, host_page_size) == 920 &&
              __builtin_offsetof(SystemInfo, virtual_config_bits) == 930 &&
              __builtin_offsetof(StaticInfo, regions) == 352);
static_assert(sizeof(StaticInfo) == 1656 && __builtin_offsetof(StaticInfo, vram_bytes) == 1224);
static_assert(__builtin_offsetof(StaticInfo, internal_client) == 1600);
static_assert(__builtin_offsetof(RegistryTable, name) == 24);

struct Workspace
{
    alignas(kPageBytes) uint64_t shared_pages[kQueuePages];
    alignas(kPageBytes) uint8_t commands[kGspQueueBytes];
    alignas(kPageBytes) uint8_t status[kGspQueueBytes];
    alignas(kPageBytes) uint64_t radix_root[kTableEntries];
    alignas(kPageBytes) uint64_t radix_mid[kTableEntries];
    alignas(kPageBytes) uint64_t radix_leaf[kLeafPages][kTableEntries];
    alignas(kPageBytes) uint64_t logs[5][0x10000 / sizeof(uint64_t)];
    alignas(kPageBytes) LibosRegion libos[7];
    alignas(kPageBytes) GspBootArguments gsp;
    alignas(kPageBytes) WprMetadata wpr;
    alignas(kPageBytes) FmcBootParameters fmc_arguments;
    alignas(kPageBytes) uint8_t signature[kGspSignatureBytes];
    alignas(kPageBytes) uint8_t bootloader[kBootloaderBytes];
    alignas(kPageBytes) uint8_t fmc[kFmcImageBytes];
    // Host snapshot. No LibOS region, queue PFN, or firmware argument references it.
    GspQueue::ReceiveStorage status_snapshot;
};

static_assert(__builtin_offsetof(Workspace, commands) == kPageBytes &&
              __builtin_offsetof(Workspace, status) == kPageBytes + kGspQueueBytes &&
              __builtin_offsetof(Workspace, radix_root) == kQueuePages * kPageBytes);

struct BootDma
{
    GpuDmaBuffer workspace{}, image[kLeafPages]{};
    bool published{};

    ~BootDma()
    {
        if (published) return;
        for (auto &buffer : image)
            gpu_dma_release(&buffer);
        gpu_dma_release(&workspace);
    }
};

uint32_t pci_identity(const GpuPciDevice &pci)
{
    return (uint32_t(pci.device) << 16) | pci.vendor;
}

bool matches_pci_identity(const GpuPciDevice &pci)
{
    return gpu_pci_read32(&pci, 0) == pci_identity(pci);
}

bool matches_bar(const GpuPciDevice &pci, uint32_t index)
{
    const auto &bar = pci.bars[index];
    if (!bar.memory || !bar.address || !bar.bytes || bar.bytes > __UINT64_MAX__ - bar.address) return false;
    const uint32_t reg = kPciBar0 + index * 4;
    const uint32_t low = gpu_pci_read32(&pci, reg);
    if (low == __UINT32_MAX__ || (low & 1)) return false;
    uint64_t address = low & ~0xfU;
    const uint32_t address_type = low & 6U;
    if (address_type == 4)
    {
        if (index >= kPciBarCount - 1) return false;
        const uint32_t high = gpu_pci_read32(&pci, reg + 4);
        if (high == __UINT32_MAX__) return false;
        address |= uint64_t(high) << 32;
    }
    else if (address_type != 0)
        return false;
    return address == bar.address;
}

struct PciPowerControl
{
    uint32_t offset, value;
};

PciPowerControl pci_power_control(const GpuPciDevice &pci, uint32_t config)
{
    if (config == __UINT32_MAX__) return {0, config};
    if (!(config & kPciCapabilities)) return {};
    uint32_t offset = gpu_pci_read32(&pci, kPciCapabilityPointer) & 0xff;
    uint64_t visited = 0;
    while (offset)
    {
        if (offset < 0x40 || (offset & 3) || (visited & (1ULL << (offset / 4)))) return {0, __UINT32_MAX__};
        visited |= 1ULL << (offset / 4);
        const uint32_t header = gpu_pci_read32(&pci, offset);
        if (header == __UINT32_MAX__) return {0, header};
        if ((header & 0xff) == kPciPowerCapability)
        {
            if (offset > 0xf8) return {0, __UINT32_MAX__};
            return {offset + 4, gpu_pci_read32(&pci, offset + 4)};
        }
        offset = (header >> 8) & 0xff;
    }
    return {};
}

class PciBootState
{
public:
    PciBootState(const GpuPciDevice &pci, uint16_t original) : pci_(pci), original_(original), command_(original) {}

    ~PciBootState()
    {
        if (retained || (!power_offset_ && command_ == original_) || !matches_pci_identity(pci_)) return;
        if (!power_offset_)
        {
            gpu_pci_write32(&pci_, kPciCommand, original_);
            return;
        }
        // Restore the firmware's bus-master bit only after the function is
        // back in D3hot. If power cannot be restored, keep bus mastering off.
        uint32_t config = gpu_pci_read32(&pci_, kPciCommand);
        auto power = pci_power_control(pci_, config);
        if (!matches_power(power)) return;
        if (!(power.value & kPciPowerMask))
        {
            if (!disable_for_transition(config)) return;
            set_power(power, kPciD3hot);
            if (!matches_pci_identity(pci_)) return;
            config = gpu_pci_read32(&pci_, kPciCommand);
            power = pci_power_control(pci_, config);
        }
        if (!matches_power(power) || (power.value & kPciPowerMask) != kPciD3hot || uint16_t(config) == original_)
            return;
        // A failed BAR restore must also leave memory and I/O decoding off.
        if (!reset_on_wake_ || first_changed_bar() == kPciBarCount)
            gpu_pci_write32(&pci_, kPciCommand, original_);
    }

    BootResult enter_d0(uint32_t &config, bool may_wake, const char *power_stage, const char *wake_stage)
    {
        const auto power = pci_power_control(pci_, config);
        if (power.value == __UINT32_MAX__) return {power_stage, G2D_UNSUPPORTED, power.value};
        const uint32_t state = power.value & kPciPowerMask;
        if (!state) return {power_stage, G2D_OK};
        if (!may_wake || state != kPciD3hot)
            return {power_stage, G2D_UNSUPPORTED, state};

        reset_on_wake_ = !(power.value & kPciNoSoftReset);
        if (reset_on_wake_)
        {
            // BAR0 has already been mapped from the firmware's PCI resources.
            // Restore only this function's existing assignments after reset.
            for (uint32_t bar : kBootBars)
                if (!matches_bar(pci_, bar)) return {"pci-d3hot-bar-snapshot", G2D_UNSUPPORTED, bar};
            for (uint32_t bar = 0; bar < kPciBarCount; ++bar)
            {
                saved_bars_[bar] = gpu_pci_read32(&pci_, kPciBar0 + bar * 4);
                if (saved_bars_[bar] == __UINT32_MAX__)
                    return {"pci-d3hot-bar-snapshot", G2D_UNSUPPORTED, bar};
            }
        }
        power_offset_ = power.offset;
        // D3hot blocks DMA, even with COMMAND.BusMaster set by firmware.
        // Mask it before waking. A reset also needs decoding off until BARs
        // have been restored and checked, including the high halves of 64-bit BARs.
        if (!disable_for_transition(config)) return {wake_stage, G2D_DEVICE_LOST, config};
        set_power(power, 0);
        const uint32_t identity = gpu_pci_read32(&pci_, 0);
        if (identity != ((uint32_t(pci_.device) << 16) | pci_.vendor))
            return {wake_stage, G2D_DEVICE_LOST, identity};
        config = gpu_pci_read32(&pci_, kPciCommand);
        const auto resumed = pci_power_control(pci_, config);
        if (!matches_power(resumed) || (resumed.value & kPciPowerMask))
            return {wake_stage, G2D_DEVICE_LOST, resumed.value};
        if (config & transition_disable_mask()) return {wake_stage, G2D_DEVICE_LOST, config};
        if (reset_on_wake_)
        {
            for (uint32_t bar = 0; bar < kPciBarCount; ++bar)
            {
                const uint32_t reg = kPciBar0 + bar * 4;
                const uint32_t observed = gpu_pci_read32(&pci_, reg);
                if (observed == __UINT32_MAX__) return {"pci-d3hot-bar-restore", G2D_DEVICE_LOST, bar};
                if (observed != saved_bars_[bar]) gpu_pci_write32(&pci_, reg, saved_bars_[bar]);
            }
            const uint32_t changed = first_changed_bar();
            if (changed != kPciBarCount) return {"pci-d3hot-bar-restore", G2D_DEVICE_LOST, changed};
            const uint16_t restored_command = original_ & ~kPciBusMaster;
            if (uint16_t(config) != restored_command)
            {
                gpu_pci_write32(&pci_, kPciCommand, restored_command);
                config = gpu_pci_read32(&pci_, kPciCommand);
                if (config == __UINT32_MAX__ || uint16_t(config) != restored_command)
                    return {wake_stage, G2D_DEVICE_LOST, config};
            }
        }
        command_ = uint16_t(config);
        return {wake_stage, G2D_OK};
    }

    bool enable(uint32_t bits, uint32_t &observed)
    {
        if (bits & ~command_)
        {
            command_ |= bits;
            // Only write the command half. PCI status contains write-one-to-clear bits.
            gpu_pci_write32(&pci_, kPciCommand, command_);
        }
        observed = gpu_pci_read32(&pci_, kPciCommand);
        return observed != __UINT32_MAX__ && (observed & bits) == bits;
    }

    bool woke_d3hot() const { return power_offset_ != 0; }
    bool restored_bars() const { return reset_on_wake_; }
    bool retained{};

private:
    bool matches_power(PciPowerControl power) const
    {
        return power.offset == power_offset_ && power.value != __UINT32_MAX__ &&
               bool(power.value & kPciNoSoftReset) != reset_on_wake_;
    }

    uint32_t transition_disable_mask() const
    {
        return kPciBusMaster | (reset_on_wake_ ? kPciIo | kPciMemory : 0);
    }

    bool disable_for_transition(uint32_t &config) const
    {
        const uint32_t mask = transition_disable_mask();
        const uint16_t quiet = original_ & ~mask;
        if (uint16_t(config) != quiet)
        {
            gpu_pci_write32(&pci_, kPciCommand, quiet);
            config = gpu_pci_read32(&pci_, kPciCommand);
        }
        return config != __UINT32_MAX__ && !(config & mask);
    }

    uint32_t first_changed_bar() const
    {
        for (uint32_t bar = 0; bar < kPciBarCount; ++bar)
            if (gpu_pci_read32(&pci_, kPciBar0 + bar * 4) != saved_bars_[bar]) return bar;
        return kPciBarCount;
    }

    void set_power(PciPowerControl power, uint32_t state)
    {
        // PME_Status is write-one-to-clear. Preserve the pending event and
        // every other control field across the power transition.
        gpu_pci_write32(&pci_, power.offset, (power.value & ~(kPciPowerMask | kPciPmeStatus)) | state);
        const uint64_t started = gpu_now_ns();
        for (uint64_t elapsed = 0; elapsed < kPciPowerRecoveryNs; elapsed = gpu_now_ns() - started)
            gpu_sleep_ns(kPciPowerRecoveryNs - elapsed);
    }

    const GpuPciDevice &pci_;
    uint16_t original_, command_;
    uint32_t power_offset_{};
    uint32_t saved_bars_[kPciBarCount]{};
    bool reset_on_wake_{};
};

uint32_t read(const BootRegisters &io, uint32_t reg)
{
    return io.read32(io.context, reg);
}

void write(const BootRegisters &io, uint32_t reg, uint32_t data)
{
    io.write32(io.context, reg, data);
}

__SIZE_TYPE__ read_falcon_rom(void *context, uint64_t offset, void *destination, __SIZE_TYPE__ bytes)
{
    const auto &io = *static_cast<const BootRegisters *>(context);
    auto *output = static_cast<uint8_t *>(destination);
    __SIZE_TYPE__ copied = 0;
    while (copied < bytes)
    {
        const uint32_t word = read(io, kRomBase + (uint32_t(offset) & ~3U));
        for (uint32_t byte = uint32_t(offset) & 3U; byte < 4 && copied < bytes; ++byte, ++offset)
            output[copied++] = uint8_t(word >> (byte * 8));
    }
    return copied;
}

uint32_t falcon_firmware_version(const BootRegisters &io, uint32_t base, uint8_t ucode_id)
{
    // NVIDIA numbers the Falcon microcode fuse slots from one.
    if (!ucode_id || ucode_id > 16) return __UINT32_MAX__;
    const uint32_t fuse = read(io, base + 4 * (ucode_id - 1));
    if (fuse & 0xffff0000U) return __UINT32_MAX__;
    return fuse ? 32U - __builtin_clz(fuse) : 0;
}

template<class Poll>
bool wait_for(uint64_t timeout, Poll ready)
{
    const uint64_t start = gpu_now_ns();
    do
    {
        if (ready()) return true;
        gpu_sleep_ns(kPollNs);
    } while (gpu_now_ns() - start < timeout);
    return false;
}

BootResult check_falcon_wpr(const BootRegisters &io)
{
    const uint32_t limit = read(io, kWpr2High);
    if (!falcon_register_valid(limit)) return {"falcon-wpr-read", G2D_DEVICE_LOST, limit};
    if (limit >> 4) return {"falcon-wpr-active", G2D_BUSY, limit};
    return {"falcon-wpr-read", G2D_OK};
}

BootResult ada_eeprom_access(const BootRegisters &io, bool can_request)
{
    constexpr const char *stage = "falcon-vbios-eeprom-grant";
    uint32_t grant = read(io, kAdaEepromGrant);
    if (!falcon_register_valid(grant)) return {stage, G2D_DEVICE_LOST, grant};
    if (!(grant & kEepromValid) || (grant & kEepromAllow)) return {stage, G2D_OK};
    // An inputs-only probe can use an existing grant.
    if (!can_request) return {stage, G2D_BUSY, grant};

    const BootResult wpr_check = check_falcon_wpr(io);
    if (wpr_check.status != G2D_OK) return wpr_check;
    // A pending request may already be owned by the pre-OS firmware.
    if (!(grant & kEepromRequest)) write(io, kAdaEepromGrant, grant | kEepromRequest);
    if (!wait_for(kSecureBootTimeoutNs, [&] {
            grant = read(io, kAdaEepromGrant);
            return !falcon_register_valid(grant) || !(grant & kEepromValid) || (grant & kEepromAllow);
        }))
        return {stage, G2D_TIMED_OUT, grant};
    if (!falcon_register_valid(grant) || !(grant & kEepromValid)) return {stage, G2D_DEVICE_LOST, grant};
    return {stage, G2D_OK};
}

uint32_t falcon_active_heads(const BootRegisters &io, uint32_t &readable)
{
    uint32_t initial[kDisplayHeads];
    for (uint32_t i = 0; i < kDisplayHeads; ++i) initial[i] = read(io, kRasterCounterV3 + i * kDisplayHeadStride);
    gpu_sleep_ns(50000000);
    uint32_t live = 0;
    readable = 0;
    for (uint32_t i = 0; i < kDisplayHeads; ++i)
    {
        const uint32_t value = read(io, kRasterCounterV3 + i * kDisplayHeadStride);
        if (!falcon_register_valid(value) || !falcon_register_valid(initial[i])) continue;
        readable |= 1U << i;
        if (value != initial[i]) live |= 1U << i;
    }
    return live;
}

uint32_t blackwell_active_heads(const BootRegisters &io, uint32_t candidates)
{
    constexpr uint64_t poll_ns = 10'000'000, initial_ns = 50'000'000, deadline_ns = 200'000'000;
    uint32_t previous[kDisplayHeads]{};
    uint32_t valid = 0, live = 0;
    const uint64_t began = gpu_now_ns();
    for (;;)
    {
        for (uint32_t head = 0; head < kDisplayHeads; ++head)
        {
            const uint32_t mask = 1U << head;
            if (!(candidates & mask)) continue;
            const uint32_t value = read(io, kLoadVCounterV5 + head * kDisplayHeadStride);
            if (!falcon_register_valid(value))
            {
                valid &= ~mask;
                live &= ~mask;
                continue;
            }
            // LOADV counts frames. Unsigned subtraction allows a forward
            // wrap, while an ordinary reset to zero cannot prove progress.
            const uint32_t advance = value - previous[head];
            if ((valid & mask) && advance)
            {
                if (advance < (1U << 31)) live |= mask;
                else live &= ~mask;
            }
            previous[head] = value;
            valid |= mask;
        }
        const uint64_t elapsed = gpu_now_ns() - began;
        if ((live && elapsed >= initial_ns) || elapsed >= deadline_ns) return live;
        const uint64_t remaining = deadline_ns - elapsed;
        gpu_sleep_ns(remaining < poll_ns ? remaining : poll_ns);
    }
}

uint64_t region_name(const char *name)
{
    uint64_t value = 0;
    for (; *name; ++name)
        value = (value << 8) | uint8_t(*name);
    return value;
}

BootResult load_gsp_dma(BootDma &dma, const FirmwareFile &gsp, const FirmwareFile &bootloader,
                        const GspFirmwareLayout &fw, GspArchitecture architecture, const char *boot_file,
                        const char *gsp_file = kGspFile)
{
    if (!fw.image.bytes || fw.image.bytes > kGspImageBytes ||
        fw.image_signature.bytes != kGspSignatureBytes || fw.bootloader.bytes > kBootloaderBytes)
        return {"dma-layout", G2D_INVALID};
    G2DStatus status = gpu_dma_allocate(sizeof(Workspace), &dma.workspace);
    if (status != G2D_OK) return {"dma-workspace", status};
    auto &workspace = *static_cast<Workspace *>(dma.workspace.data);
    const uint64_t base = dma.workspace.physical;
    for (uint32_t page = 0; page < kQueuePages; ++page)
        workspace.shared_pages[page] = base + uint64_t(page) * kPageBytes;

    // The image need only be contiguous within each DMA allocation. Each leaf
    // covers 2 MiB of image, so boot does not require a single 61 MiB free run.
    workspace.radix_root[0] = base + __builtin_offsetof(Workspace, radix_mid);
    for (uint32_t i = 0; uint64_t(i) * kImageChunkBytes < fw.image.bytes; ++i)
    {
        const uint64_t offset = uint64_t(i) * kImageChunkBytes;
        const uint64_t remaining = fw.image.bytes - offset;
        const uint64_t bytes = remaining < kImageChunkBytes ? remaining : kImageChunkBytes;
        auto &block = dma.image[i];
        status = gpu_dma_allocate(bytes, &block);
        if (status != G2D_OK) return {"dma-image", status, i};
        if (!read_firmware(gsp, {fw.image.offset + offset, bytes}, block.data))
            return {"firmware-read", G2D_INVALID, i, gsp_file};
        workspace.radix_mid[i] = base + __builtin_offsetof(Workspace, radix_leaf) + uint64_t(i) * kPageBytes;
        for (uint32_t page = 0; uint64_t(page) * kPageBytes < bytes; ++page)
            workspace.radix_leaf[i][page] = block.physical + uint64_t(page) * kPageBytes;
    }
    if (!read_firmware(gsp, fw.image_signature, workspace.signature))
        return {"firmware-read", G2D_INVALID, 0, gsp_file};
    if (!read_firmware(bootloader, fw.bootloader, workspace.bootloader))
        return {"firmware-read", G2D_INVALID, 0, boot_file};

    workspace.gsp.shared_memory = base;
    workspace.gsp.page_count = kQueuePages;
    workspace.gsp.command_offset = __builtin_offsetof(Workspace, commands);
    workspace.gsp.status_offset = __builtin_offsetof(Workspace, status);
    workspace.gsp.use_dmem_stack = 1;
    const char *const log_names[] = {"LOGINIT", "LOGINTR", "LOGRM", "LOGMNOC", "LOGKRNL"};
    // Turing's LibOS2 has no kernel log region.
    const __SIZE_TYPE__ log_count = sizeof(log_names) / sizeof(log_names[0]) -
                                     (architecture == GspArchitecture::Turing);
    const uint64_t log_base = base + __builtin_offsetof(Workspace, logs);
    for (__SIZE_TYPE__ i = 0; i < log_count; ++i)
    {
        const uint64_t size = sizeof(workspace.logs[i]);
        const uint64_t address = log_base + i * size;
        workspace.libos[i] = {region_name(log_names[i]), address, size, 1, 1, {}};
        // Word zero is the producer cursor. LibOS receives the physical
        // address of each log page in the words following it.
        for (uint64_t page = 0; page < size / kPageBytes; ++page)
            workspace.logs[i][page + 1] = address + page * kPageBytes;
    }
    workspace.libos[log_count] = {region_name("RMARGS"), base + __builtin_offsetof(Workspace, gsp), kPageBytes, 1, 1, {}};
    // The next descriptor remains zero, terminating the LibOS region table.

    WprMetadata &wpr = workspace.wpr;
    wpr.magic = 0xdc3aae21371a60b3ULL;
    wpr.revision = 1;
    wpr.image_table = base + __builtin_offsetof(Workspace, radix_root);
    wpr.image_size = fw.image.bytes;
    wpr.bootloader = base + __builtin_offsetof(Workspace, bootloader);
    wpr.bootloader_size = fw.bootloader.bytes;
    wpr.boot_code = fw.boot_code;
    wpr.boot_data = fw.boot_data;
    wpr.boot_manifest = fw.boot_manifest;
    wpr.signature = base + __builtin_offsetof(Workspace, signature);
    wpr.signature_size = fw.image_signature.bytes;
    return {"dma-load", G2D_OK};
}

BootResult load_dma(BootDma &dma, const FirmwareFiles &files, const FirmwareLayout &fw)
{
    const BootResult result = load_gsp_dma(dma, files.gsp, files.bootloader, fw, GspArchitecture::Blackwell,
                                          kBootloaderFile);
    if (result.status != G2D_OK) return result;
    auto &workspace = *static_cast<Workspace *>(dma.workspace.data);
    if (!read_firmware(files.fmc, fw.fmc, workspace.fmc))
        return {"firmware-read", G2D_INVALID, 0, kFmcFile};

    WprMetadata &wpr = workspace.wpr;
    const uint64_t base = dma.workspace.physical;
    // GB20x FMC creates the VRAM layout; the host supplies the reserve sizes.
    wpr.non_wpr_size = 0x230000;
    wpr.heap_size = 0x8700000;
    wpr.frts_size = kFrtsBytes;
    wpr.vga_size = 0x20000;
    wpr.pmu_size = 0x1820000;

    workspace.fmc_arguments.wpr.target = kCoherentSystem;
    workspace.fmc_arguments.wpr.size = sizeof(WprMetadata);
    workspace.fmc_arguments.wpr.descriptor = base + __builtin_offsetof(Workspace, wpr);
    workspace.fmc_arguments.wpr.boot_rm = 1;
    workspace.fmc_arguments.rm.target = kCoherentSystem;
    workspace.fmc_arguments.rm.address = base + __builtin_offsetof(Workspace, libos);
    return {"dma-load", G2D_OK};
}

bool falcon_framebuffer_layout(WprMetadata &wpr, uint32_t capacity_mib, uint32_t vga, bool turing)
{
    constexpr uint64_t mib = 1ULL << 20, gib = 1ULL << 30, kVgaBytes = 128 * 1024;
    const uint64_t capacity = uint64_t(capacity_mib) << 20;
    if (capacity < 512 * mib || !falcon_register_valid(vga)) return false;
    uint64_t vga_offset = capacity - mib; // R570's fallback reserves the PRAMIN aperture size.
    if (vga & 8)
    {
        vga_offset = uint64_t(vga >> 8) << 16;
        if (vga_offset < capacity - mib) vga_offset = capacity - kVgaBytes;
        if (vga_offset >= capacity) return false;
    }
    wpr.vram_size = capacity;
    wpr.vga_offset = vga_offset;
    wpr.vga_size = capacity - vga_offset;
    wpr.wpr_end = vga_offset & ~(kVgaBytes - 1);
    wpr.frts_size = kFrtsBytes;
    if (wpr.wpr_end <= wpr.frts_size + wpr.bootloader_size + wpr.image_size + kPageBytes)
        return false;
    wpr.frts_offset = wpr.wpr_end - wpr.frts_size;
    wpr.boot_offset = (wpr.frts_offset - wpr.bootloader_size) & ~(uint64_t(kPageBytes) - 1);
    wpr.firmware_offset = (wpr.boot_offset - wpr.image_size) & ~0xffffULL;

    // R570's bare-metal heap holds the base, clients and per-GiB allocations.
    // Only GA10x/AD10x add the 22 MiB firmware OS carveout.
    const uint64_t framebuffer_gib = (capacity + gib - 1) / gib;
    const uint64_t dynamic_heap = (framebuffer_gib * (96 * 1024) + mib - 1) & ~(mib - 1);
    const uint64_t firmware_heap = ((turing ? 0 : 22) + 8 + 96) * mib + dynamic_heap;
    if (wpr.firmware_offset < firmware_heap + 2 * mib) return false;
    wpr.heap_offset = (wpr.firmware_offset - firmware_heap) & ~(mib - 1);
    wpr.heap_size = (wpr.firmware_offset - wpr.heap_offset) & ~(mib - 1);
    wpr.wpr_start = wpr.heap_offset - mib;
    wpr.non_wpr_size = mib;
    wpr.non_wpr_offset = wpr.wpr_start - wpr.non_wpr_size;
    wpr.reserved_start = wpr.non_wpr_offset;
    wpr.flags = 1; // R570's cold-boot clock boost flag.
    // The admitted desktop profile fits in the top 256 MiB already scrubbed by GFW.
    return capacity - wpr.reserved_start <= 256 * mib;
}

struct FrtsCommand
{
    uint32_t bios_version, bios_bytes;
    uint64_t bios_offset;
    uint32_t bios_image_bytes, bios_flags;
    uint32_t region_version, region_bytes, offset_pages, region_pages, media, padding;
};
static_assert(sizeof(FrtsCommand) == 48 && __builtin_offsetof(FrtsCommand, offset_pages) == 32);

BootResult load_falcon_image(FalconDma &dma, const FirmwareFile &file, const FalconFirmwareLayout &layout,
                             FirmwareRange signature, const char *stage, const char *name = nullptr)
{
    const G2DStatus allocated = gpu_dma_allocate(layout.image.bytes, &dma.buffer);
    if (allocated != G2D_OK) return {stage, allocated};
    auto *const bytes = static_cast<uint8_t *>(dma.buffer.data);
    if (!read_firmware(file, layout.image, bytes) ||
        !read_firmware(file, signature, bytes + layout.signature_offset))
        return {stage, G2D_INVALID, 0, name};
    return {stage, G2D_OK};
}

BootResult load_turing_fwsec(FalconDma &dma, const FirmwareFile &rom, FalconVbiosLayout &bios)
{
    auto &layout = bios.fwsec;
    const uint64_t data_offset = (bios.legacy_code_bytes + 255ULL) & ~255ULL;
    const uint64_t data_extent = (layout.data_bytes + 255ULL) & ~255ULL;
    const G2DStatus status = gpu_dma_allocate(data_offset + data_extent, &dma.buffer);
    if (status != G2D_OK) return {"turing-fwsec-load", status};
    auto *const bytes = static_cast<uint8_t *>(dma.buffer.data);
    if (!read_firmware(rom, {layout.image.offset, bios.legacy_code_bytes}, bytes) ||
        !read_firmware(rom, {layout.image.offset + layout.data_offset, layout.data_bytes}, bytes + data_offset))
        return {"turing-fwsec-load", G2D_INVALID};
    layout.data_offset = uint32_t(data_offset);
    return {"turing-fwsec-load", G2D_OK};
}

void write_frts_command(FalconDma &dma, const FalconVbiosLayout &bios, const WprMetadata &wpr)
{
    auto *const dmem = static_cast<uint8_t *>(dma.buffer.data) + bios.fwsec.data_offset;
    const FrtsCommand command{1, 24, 0, 0, 2, 1, 20, uint32_t(wpr.frts_offset / kPageBytes),
                              uint32_t(wpr.frts_size / kPageBytes), 2, 0};
    const uint32_t frts = 0x15;
    memcpy(dmem + bios.command_offset, &command, sizeof(command));
    memcpy(dmem + bios.command_selector_offset, &frts, sizeof(frts));
}

G2DStatus queue_startup(GspQueue &queue, GspArchitecture architecture, const GpuPciDevice &pci, uint32_t subsystem,
                        uint64_t console_bytes)
{
    // bIsPassthru is for a physical function assigned to a virtualized guest.
    // Leave it zero when bootstrapping the system's own PCI display device.
    SystemInfo info{};
    info.bar0 = pci.bars[0].address;
    info.bar1 = pci.bars[1].address;
    info.bar3 = pci.bars[3].address;
    info.bdf = (uint32_t(pci.segment) << 16) | (uint32_t(pci.bus) << 8) | (pci.slot << 3) | pci.function;
    info.console_bytes = console_bytes;
    info.primary = console_bytes != 0;
    info.max_user_va = 0x7ffffffff000ULL;
    // R570's GB20x boot uses the EP_PCFGM window. The Falcon families
    // expose their PCI configuration through the legacy PCFG window.
    info.mirror_base = architecture == GspArchitecture::Blackwell ? 0x92000 : 0x88000;
    info.mirror_size = 0x1000;
    info.pci_device = (uint32_t(pci.device) << 16) | pci.vendor;
    info.subsystem = subsystem;
    info.revision = pci.revision;
    info.host_page_size = kPageBytes;
    G2DStatus status = queue.send(kGspSystemInfo, &info, sizeof(info));
    if (status != G2D_OK) return status;

    constexpr uint32_t bytes = __builtin_offsetof(RegistryTable, name) + sizeof(kSavePciConfiguration);
    RegistryTable registry{bytes, 1, __builtin_offsetof(RegistryTable, name), 1, {}, 1, 4, {}};
    memcpy(registry.name, kSavePciConfiguration, sizeof(registry.name));
    return queue.send(kGspRegistry, &registry, bytes);
}

BootResult check_blackwell_wpr(const BootRegisters &io)
{
    const uint32_t limit = read(io, kWpr2High);
    if (!falcon_register_valid(limit)) return {"wpr-read", G2D_DEVICE_LOST, limit};
    if (limit) return {"wpr-active", G2D_BUSY, limit};
    return {"wpr-read", G2D_OK};
}

BootResult start_fsp(const BootRegisters &io, const FirmwareLayout &fw, BootDma &dma)
{
    if (!wait_for(kFspTimeoutNs, [&] { return read(io, kFspHead) == read(io, kFspTail); }))
        return {"fsp-command-queue", G2D_TIMED_OUT};
    const uint32_t head = read(io, kFspMessageHead);
    if (head == 0xffffffff || head != read(io, kFspMessageTail))
        return {"fsp-status-queue", G2D_BUSY, head};
    const BootResult wpr = check_blackwell_wpr(io);
    if (wpr.status != G2D_OK) return wpr;

    CotPacket packet{};
    packet.mctp = kSinglePacket;
    packet.nvdm = kVendorMessage | (kCotRequest << 24);
    packet.payload.version = 2;
    packet.payload.size = sizeof(CotPayload);
    packet.payload.fmc = dma.workspace.physical + __builtin_offsetof(Workspace, fmc);
    packet.payload.fmc_arguments = dma.workspace.physical + __builtin_offsetof(Workspace, fmc_arguments);
    packet.payload.frts_vram_offset = kFrtsFromVramEnd;
    packet.payload.frts_vram_size = kFrtsBytes;
    memcpy(packet.payload.hash, fw.fmc_hash, sizeof(fw.fmc_hash));
    memcpy(packet.payload.key, fw.fmc_key, sizeof(fw.fmc_key));
    memcpy(packet.payload.signature, fw.fmc_signature, sizeof(fw.fmc_signature));

    write(io, kFspEmemc, 1U << 24);
    const auto *bytes = reinterpret_cast<const uint8_t *>(&packet);
    for (__SIZE_TYPE__ i = 0; i < sizeof(packet); i += sizeof(uint32_t))
    {
        uint32_t word;
        memcpy(&word, bytes + i, sizeof(word));
        write(io, kFspEmemd, word);
    }
    // From the first queue publication onward a lost ACK cannot tell us who
    // still reads these addresses. Keep bus master and all buffers reserved.
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    dma.published = true;
    write(io, kFspTail, sizeof(packet) - sizeof(uint32_t));
    write(io, kFspHead, 0);

    uint32_t reply_head = 0, reply_tail = 0;
    if (!wait_for(kFspTimeoutNs, [&] {
        reply_head = read(io, kFspMessageHead);
        reply_tail = read(io, kFspMessageTail);
        return reply_head != reply_tail || reply_head == 0xffffffff;
    }))
        return {"fsp-response", G2D_TIMED_OUT, reply_head, nullptr, true};
    // FSP's channel-zero tail is the offset of the final dword, inclusive.
    if (reply_head || reply_tail < 16 || reply_tail >= kFspChannelBytes || (reply_tail & 3))
        return {"fsp-response-bounds", G2D_DEVICE_LOST, reply_tail, nullptr, true};
    write(io, kFspEmemc, 1U << 25);
    uint32_t response[5]{};
    for (uint32_t i = 0; i <= reply_tail / 4; ++i)
    {
        const uint32_t word = read(io, kFspEmemd);
        if (i < sizeof(response) / sizeof(response[0])) response[i] = word;
    }
    if ((response[0] & kSinglePacket) != kSinglePacket ||
        response[1] != (kVendorMessage | (kCotResponse << 24)) || response[3] != kCotRequest)
        return {"fsp-response-format", G2D_DEVICE_LOST, response[1], nullptr, true};
    write(io, kFspMessageTail, reply_head);
    write(io, kFspMessageHead, reply_head);
    return {"fsp-response", response[4] ? G2D_DEVICE_LOST : G2D_OK, response[4], nullptr, true};
}

BootResult finish_fsp_boot(const BootRegisters &io, uint64_t arguments, uint32_t app_version)
{
    uint32_t control = 0;
    if (!wait_for(kFspTimeoutNs, [&] {
            // BAR0 can return zero or a PRIV error until FSP releases GSP.
            control = read(io, kGspHwcfg2);
            return control && falcon_register_valid(control);
        }))
        return {"gsp-target-mask", G2D_TIMED_OUT, control, nullptr, true};

    uint32_t mailbox = 0;
    if (!wait_for(kFspTimeoutNs, [&] {
            control = read(io, kGspHwcfg2);
            if (!control || !falcon_register_valid(control)) return false;
            mailbox = read(io, kGspMailbox0);
            if (!falcon_register_valid(mailbox)) return false;
            // FMC can still hold the boot argument address before consuming it.
            if (mailbox && mailbox == uint32_t(arguments) && read(io, kGspMailbox1) == uint32_t(arguments >> 32))
                return false;
            return mailbox || !(control & kRiscvPrivilegeLock);
        }))
        return {"gsp-priv-lockdown", G2D_TIMED_OUT, control, nullptr, true};
    if (mailbox) return {"gsp-fmc-error", G2D_DEVICE_LOST, mailbox, nullptr, true};

    write(io, kGspOs, app_version);
    const uint32_t cpu = read(io, kRiscvCpu);
    if (!falcon_register_valid(cpu) || !(cpu & kRiscvActive))
        return {"gsp-riscv-active", G2D_DEVICE_LOST, cpu, nullptr, true};
    return {"gsp-riscv-active", G2D_OK, cpu, nullptr, true};
}

enum SequenceOp : uint32_t
{
    SeqWrite, SeqModify, SeqPoll, SeqDelay, SeqStore, SeqCoreReset, SeqCoreStart, SeqCoreHalt
};

uint64_t sequence_time_left(uint64_t began, uint64_t timeout)
{
    const uint64_t elapsed = gpu_now_ns() - began;
    return elapsed < timeout ? timeout - elapsed : 0;
}

bool sequence_register_valid(const BootRegisters &io, uint32_t value)
{
    // An arbitrary register can legitimately contain a bus-error pattern.
    // Confirm that the device still responds before interpreting that value.
    return falcon_register_valid(value) || falcon_register_valid(read(io, kBoot42));
}

G2DStatus poll_sequence_register(const BootRegisters &io, uint32_t offset, uint32_t mask, uint32_t expected,
                                uint64_t timeout)
{
    const uint64_t started = gpu_now_ns();
    for (;;)
    {
        const uint32_t value = read(io, offset);
        if (!sequence_register_valid(io, value)) return G2D_DEVICE_LOST;
        if ((value & mask) == expected) return G2D_OK;
        const uint64_t elapsed = gpu_now_ns() - started;
        if (elapsed >= timeout) return G2D_TIMED_OUT;
        const uint64_t remaining = timeout - elapsed;
        gpu_sleep_ns(remaining < kPollNs ? remaining : kPollNs);
    }
}

BootResult run_cpu_sequence(GspSession &session, const BootRegisters &io, const GspRpcResponse &response,
                            uint64_t began, uint64_t timeout)
{
    constexpr uint32_t header_bytes = kSequenceHeaderWords * sizeof(uint32_t);
    if (response.result)
        return {"gsp-cpu-sequencer", G2D_DEVICE_LOST, response.result, nullptr, true};
    if (response.payload_bytes < header_bytes)
        return {"gsp-sequence-format", G2D_INVALID, response.payload_bytes, nullptr, true};
    auto *const packet = response.payload;
    const uint32_t limit = packet[1];
    if (!packet[0] || limit >= packet[0] || limit > (response.payload_bytes - header_bytes) / sizeof(uint32_t))
        return {"gsp-sequence-format", G2D_INVALID, limit, nullptr, true};

    const auto *const commands = packet + kSequenceHeaderWords;
    constexpr uint32_t arguments[] = {2, 3, 5, 1, 2, 0, 0, 0};
    uint64_t delay_ns = 0;
    // An R570 sequence can span several queue elements. Check every instruction
    // from the host snapshot before applying even the first MMIO write.
    for (uint32_t i = 0; i < limit;)
    {
        const uint32_t op = commands[i++];
        // Blackwell resets use the privileged reset handshake from the
        // suspend/shutdown path. The legacy direct reset is Falcon-only.
        if (op > SeqCoreHalt || (op == SeqCoreReset && session.architecture == GspArchitecture::Blackwell))
            return {"gsp-sequence-opcode", G2D_UNSUPPORTED, op, nullptr, true};
        if (arguments[op] > limit - i)
            return {"gsp-sequence-format", G2D_INVALID, i - 1, nullptr, true};
        if (op >= SeqCoreReset)
        {
            if (io.bar_bytes < kGspCoreLimit) return {"gsp-sequence-register", G2D_INVALID, kGspCpu, nullptr, true};
        }
        else if (op == SeqDelay)
            delay_ns += uint64_t(commands[i]) * 1000;
        else
        {
            const uint32_t offset = commands[i];
            if (io.bar_bytes < 4 || (offset & 3) || offset > io.bar_bytes - 4)
                return {"gsp-sequence-register", G2D_INVALID, offset, nullptr, true};
            if ((op == SeqStore && commands[i + 1] >= kSequenceSaveSlots) ||
                (op == SeqPoll && (commands[i + 2] & ~commands[i + 1])))
                return {"gsp-sequence-format", G2D_INVALID, i - 1, nullptr, true};
        }
        i += arguments[op];
    }
    if (delay_ns > sequence_time_left(began, timeout))
        return {"gsp-sequence-delay", G2D_TIMED_OUT, 0, nullptr, true};

    for (uint32_t i = 0; i < limit;)
    {
        const uint32_t op = commands[i++];
        const uint32_t *const args = commands + i;
        const uint64_t budget = sequence_time_left(began, timeout);
        if (!budget) return {"gsp-cpu-sequencer", G2D_TIMED_OUT, i - 1, nullptr, true};
        switch (op)
        {
        case SeqWrite:
            write(io, args[0], args[1]);
            break;
        case SeqModify:
        case SeqStore:
        {
            const uint32_t observed = read(io, args[0]);
            if (!sequence_register_valid(io, observed))
                return {"gsp-sequence-read", G2D_DEVICE_LOST, args[0], nullptr, true};
            if (op == SeqModify)
                write(io, args[0], (observed & ~args[1]) | args[2]);
            else
                packet[2 + args[1]] = observed;
            break;
        }
        case SeqPoll:
        case SeqCoreHalt:
        {
            const bool halt = op == SeqCoreHalt;
            const uint32_t offset = halt ? kGspCpu : args[0];
            // R570 passes the wire timeout to gpuSetTimeout in microseconds.
            const uint64_t requested = halt ? budget : uint64_t(args[3]) * 1000;
            const G2DStatus status = poll_sequence_register(io, offset, halt ? kCpuHalted : args[1],
                                                           halt ? kCpuHalted : args[2],
                                                           requested < budget ? requested : budget);
            if (status == G2D_DEVICE_LOST) return {"gsp-sequence-read", status, offset, nullptr, true};
            if (status != G2D_OK) return {"gsp-sequence-poll", status, halt ? offset : args[4], nullptr, true};
            break;
        }
        case SeqDelay:
        {
            const uint64_t duration = uint64_t(args[0]) * 1000;
            if (duration > budget) return {"gsp-sequence-delay", G2D_TIMED_OUT, 0, nullptr, true};
            const uint64_t started = gpu_now_ns();
            uint64_t elapsed = 0;
            while (elapsed < duration)
            {
                gpu_sleep_ns(duration - elapsed);
                elapsed = gpu_now_ns() - started;
            }
            break;
        }
        case SeqCoreReset:
        {
            const uint32_t chip = read(io, 0);
            if (!falcon_register_valid(chip))
                return {"gsp-sequence-core-reset", G2D_DEVICE_LOST, chip, nullptr, true};
            const BootResult reset = reset_falcon(io, FalconEngine::Gsp, chip, false,
                                                 session.architecture == GspArchitecture::Turing, budget);
            if (reset.status != G2D_OK)
                return {"gsp-sequence-core-reset", reset.status, reset.detail, nullptr, true};
            const uint32_t fbif = read(io, kGspFbifControl);
            if (!falcon_register_valid(fbif))
                return {"gsp-sequence-read", G2D_DEVICE_LOST, kGspFbifControl, nullptr, true};
            write(io, kGspFbifControl, fbif | (1U << 7));
            write(io, kGspDmaControl, 0);
            break;
        }
        case SeqCoreStart:
        {
            const uint32_t control = read(io, kGspCpu);
            if (!falcon_register_valid(control))
                return {"gsp-sequence-read", G2D_DEVICE_LOST, kGspCpu, nullptr, true};
            write(io, control & kCpuAliasEnabled ? kGspCpuAlias : kGspCpu, kCpuStart);
            break;
        }
        }
        i += arguments[op];
    }
    return {"gsp-cpu-sequencer", G2D_OK, 0, nullptr, true};
}

bool is_hardware_fault(const GspRpcResponse &event)
{
    if (event.function != kGspOsErrorLog) return event.function == kGspRc || event.function == kGspMmuFault;
    // A corrected ECC rate warning and a summary accompanying a separate Xid
    // do not retire a channel. Treat unknown or incomplete records conservatively.
    return event.payload_bytes != kOsErrorLogBytes ||
           (event.payload[0] != kCorrectedEccRateXid && event.payload[0] != kRecoveryActionChangedXid);
}

BootResult handle_gsp_event(GspSession &session, const BootRegisters &io, const GspRpcResponse &response,
                            const char *stage, uint64_t began, uint64_t timeout)
{
    // A late reply belongs to its original request.
    if (response.function < kGspFirstEvent) return {stage, G2D_OK, 0, nullptr, true};
    if (response.function == kGspCpuSequencer)
        return run_cpu_sequence(session, io, response, began, timeout);
    if (is_hardware_fault(response))
        return {"gsp-fault", G2D_DEVICE_LOST, response.function, nullptr, true};
    if (response.function == kGspOsErrorLog) return {stage, G2D_OK, 0, nullptr, true};
    if (response.result)
        return {stage, G2D_DEVICE_LOST, response.result, nullptr, true};
    return {stage, G2D_OK, 0, nullptr, true};
}

BootResult wait_rpc(GspSession &session, const BootRegisters &io, uint32_t expected, const char *stage,
                    void *payload, uint32_t bytes, uint32_t &received, const uint32_t *sequence, bool boot,
                    uint64_t begin)
{
    received = 0;
    GspRpcResponse response{};
    do
    {
        const G2DStatus status = session.queue.receive(response);
        if (status == G2D_PENDING || status == G2D_BUSY)
        {
            const uint64_t remaining = sequence_time_left(begin, kGspTimeoutNs);
            if (remaining) gpu_sleep_ns(remaining < kPollNs ? remaining : kPollNs);
            continue;
        }
        if (status != G2D_OK)
            return {"gsp-status-queue", status, 0, nullptr, true};
        if (response.function == expected)
        {
            if (sequence && response.sequence != *sequence) continue;
            received = response.payload_bytes;
            if (bytes && received)
                memcpy(payload, response.payload, received < bytes ? received : bytes);
            BootResult reply{stage, response.result ? G2D_DEVICE_LOST : G2D_OK, response.result, nullptr, true};
            reply.rpc_acknowledged = true;
            reply.rpc_private_result = response.private_result;
            return reply;
        }
        if (!boot && is_hardware_fault(response))
        {
            // A fault blocks new work. The actual reply still determines
            // which resources RM acquired or released for this request.
            if (!session.fault_event) session.fault_event = response.function;
            continue;
        }
        const BootResult event = handle_gsp_event(session, io, response, stage, begin, kGspTimeoutNs);
        if (event.status != G2D_OK) return event;
        if (boot && response.function == kGspCpuSequencer) ++session.boot_sequences;
    } while (gpu_now_ns() - begin < kGspTimeoutNs);
    return {stage, G2D_TIMED_OUT, response.function, nullptr, true};
}

BootResult request_rpc(GspSession &session, const BootRegisters &io, uint32_t function, const char *stage,
                       void *payload, uint32_t bytes, uint32_t &received, bool boot = false)
{
    received = 0;
    const uint64_t begin = gpu_now_ns();
    do
    {
        uint32_t sequence;
        const G2DStatus sent = session.queue.send(function, payload, bytes, &sequence);
        if (sent == G2D_OK)
        {
            __atomic_thread_fence(__ATOMIC_SEQ_CST);
            write(io, kGspQueueKick, 0);
            const auto reply = wait_rpc(session, io, function, stage, payload, bytes, received, &sequence, boot, begin);
            if (reply.status != G2D_OK && !reply.rpc_acknowledged) session.transport_failed = true;
            return reply;
        }
        if (sent != G2D_BUSY)
        {
            if (sent == G2D_DEVICE_LOST) session.transport_failed = true;
            return {stage, sent, 0, nullptr, true};
        }

        // GSP can wait for status space or a host register operation before
        // advancing the command read cursor. Service those records while
        // waiting to publish the request, leaving its sequence unused.
        GspRpcResponse event{};
        const auto status = session.queue.receive(event);
        if (status == G2D_OK)
        {
            const auto handled = handle_gsp_event(session, io, event, stage, begin, kGspTimeoutNs);
            if (handled.status != G2D_OK)
            {
                if (!boot && is_hardware_fault(event))
                {
                    if (!session.fault_event) session.fault_event = event.function;
                    if (function == kGspRmFree) continue;
                }
                else
                    session.transport_failed = true;
                return handled;
            }
            if (boot && event.function == kGspCpuSequencer) ++session.boot_sequences;
            continue;
        }
        if (status != G2D_PENDING && status != G2D_BUSY)
        {
            session.transport_failed = true;
            return {"gsp-status-queue", status, 0, nullptr, true};
        }
        const uint64_t remaining = sequence_time_left(begin, kGspTimeoutNs);
        if (remaining) gpu_sleep_ns(remaining < kPollNs ? remaining : kPollNs);
    } while (sequence_time_left(begin, kGspTimeoutNs));

    // No command was published. The session can retry once GSP creates space.
    return {"gsp-command-queue-full", G2D_BUSY, function, nullptr, true};
}

BootResult query_gsp(const GpuPciDevice &pci, const BootRegisters &io, GspSession &session,
                      uint32_t capacity_mib, uint64_t console_bytes, uint32_t boot_heads)
{
    uint32_t received;
    const BootResult ready =
        wait_rpc(session, io, kGspInitDone, "gsp-init-done", nullptr, 0, received, nullptr, true, gpu_now_ns());
    if (ready.status != G2D_OK) return ready;

    GuestInfo guest{kRpcVersionMajor, kRpcVersionMinor, 256, 256, 256, kRpcBuildChangelist,
                   "570.190", "rel/gpu_drv/r570/r570_00-575", "XJ380 GSP client"};
    const BootResult version = request_rpc(session, io, kGspGuestInfo, "gsp-guest-info",
                                           &guest, sizeof(guest), received, true);
    if (version.status != G2D_OK) return version;
    if (version.rpc_private_result)
        return {"gsp-rpc-version", G2D_UNSUPPORTED, version.rpc_private_result, nullptr, true};
    if (received < __builtin_offsetof(GuestInfo, driver_version_bytes))
        return {"gsp-guest-info", G2D_DEVICE_LOST, received, nullptr, true};
    // These object and control layouts are compiled for the pinned release.
    if (guest.major != kRpcVersionMajor || guest.minor != kRpcVersionMinor)
        return {"gsp-rpc-version", G2D_UNSUPPORTED, (guest.major << 16) | (guest.minor & 0xffff), nullptr, true};

    // The extension names the build branch and PCI slot. It is acknowledged
    // before the host can consume the static configuration.
    GuestInfoExt extension{"r570_00", pci.segment, pci.bus, pci.slot, 0};
    const BootResult extended = request_rpc(session, io, kGspGuestInfoExt, "gsp-guest-info-ext",
                                            &extension, sizeof(extension), received, true);
    if (extended.status != G2D_OK) return extended;

    StaticInfo info{};
    BootResult result = request_rpc(session, io, kGspGetStaticInfo, "gsp-static-info",
                                     &info, sizeof(info), received, true);
    if (result.status != G2D_OK) return result;
    if (received < sizeof(info)) return {result.stage, G2D_DEVICE_LOST, received, nullptr, true};
    if (!info.vram_bytes || info.vram_bytes > (uint64_t(capacity_mib) << 20))
        return {"gsp-static-info-vram", G2D_DEVICE_LOST, uint32_t(info.vram_bytes >> 20), nullptr, true};
    result.vram_bytes = info.vram_bytes;
    session.vram_bytes = info.vram_bytes;
    session.internal_client = info.internal_client;
    session.internal_subdevice = info.internal_subdevice;
    if (console_bytes)
    {
        // CPU-RM's R570 console descriptor takes its extent from FB region zero.
        // Check the split first so a general allocation cannot alias scanout.
        const auto &first = info.regions[0];
        const bool falcon = session.architecture != GspArchitecture::Blackwell;
        if (info.region_count < 2 || info.region_count > 16 || first.protected_region ||
            first.last < first.first || first.last >= info.vram_bytes || (first.first & (kPageBytes - 1)) ||
            first.last - first.first + 1 < console_bytes || (falcon && (first.first || first.scanout != 1)))
            return {"gsp-console-region", G2D_UNSUPPORTED, info.region_count, nullptr, true};
        for (uint32_t i = 1; i < info.region_count; ++i)
        {
            const auto &region = info.regions[i];
            if (region.last < region.first || (region.first <= first.last && first.first <= region.last))
                return {"gsp-console-overlap", G2D_DEVICE_LOST, i, nullptr, true};
        }
        uint32_t readable;
        const uint32_t live = falcon ? falcon_active_heads(io, readable) : blackwell_active_heads(io, boot_heads);
        const uint32_t retained = boot_heads & live;
        if (!retained || (falcon && retained != boot_heads))
            return {"scanout-head-after", G2D_DEVICE_LOST, boot_heads, nullptr, true};
        if (falcon)
        {
            const uint32_t block = read(io, kBar1Block);
            if (block) return {"falcon-console-bar1-after", G2D_DEVICE_LOST, block, nullptr, true};
        }
        result.detail = retained;
        session.console_base = first.first;
        session.console_bytes = first.last - first.first + 1;
    }
    session.pci = pci;
    memcpy(result.engine_caps, info.engine_caps, sizeof(info.engine_caps));
    return result;
}
} // namespace

PciState read_pci_state(const GpuPciDevice &pci)
{
    const uint32_t identity = gpu_pci_read32(&pci, 0);
    const uint32_t command = gpu_pci_read32(&pci, kPciCommand);
    const auto power = pci_power_control(pci, command);
    return {identity, command, power.offset, power.value};
}

BootResult check_active_pci_binding(const GpuPciDevice &pci, bool require_bar1)
{
    const uint32_t command = gpu_pci_read32(&pci, kPciCommand);
    constexpr uint32_t enabled = kPciMemory | kPciBusMaster;
    if (!matches_pci_identity(pci) || command == __UINT32_MAX__ || (command & enabled) != enabled)
        return {"restart-pci-command", G2D_UNSUPPORTED, command};
    const auto power = pci_power_control(pci, command);
    if (power.value & kPciPowerMask) return {"restart-pci-power", G2D_UNSUPPORTED, power.value};
    constexpr uint32_t bars[]{0, 1, 3};
    for (const uint32_t bar : bars)
        if ((require_bar1 || bar != 1) && !matches_bar(pci, bar))
            return {"restart-pci-bar", G2D_UNSUPPORTED, bar};
    return {"restart-pci-binding", G2D_OK};
}

BootResult check_console_binding(const BootRegisters &io, const GspSession &session)
{
    if (session.console_bytes)
    {
        const auto pci = check_active_pci_binding(session.pci);
        if (pci.status != G2D_OK) return {"scanout-pci-binding", G2D_DEVICE_LOST, pci.detail};
        if (session.architecture != GspArchitecture::Blackwell)
        {
            const uint32_t block = read(io, kBar1Block);
            if (block) return {"scanout-bar1-translation", G2D_DEVICE_LOST, block};
        }
    }
    else if (session.hybrid_gop.owner.cookie)
    {
        // The CE writes system memory. Only publish those pixels if the
        // other adapter still decodes the same GOP aperture.
        const auto &gop = session.hybrid_gop;
        const auto state = read_pci_state(gop.owner);
        if (state.identity != pci_identity(gop.owner))
            return {"scanout-gop-pci-identity", G2D_DEVICE_LOST, state.identity};
        if (state.command == __UINT32_MAX__ || !(state.command & kPciMemory))
            return {"scanout-gop-pci-decode", G2D_DEVICE_LOST, state.command};
        if (state.pmcsr & kPciPowerMask)
            return {"scanout-gop-pci-power", G2D_DEVICE_LOST, state.pmcsr};
        if (!matches_bar(gop.owner, gop.bar))
            return {"scanout-gop-pci-bar", G2D_DEVICE_LOST, gop.bar};
    }
    return {"scanout-binding", G2D_OK};
}

bool supports_blackwell_pci(uint16_t vendor, uint16_t device)
{
    if (vendor != kVendor) return false;
    // GeForce desktop and laptop device IDs from the 570.190 PCI table.
    switch (device)
    {
    case 0x2b85: case 0x2b87: // RTX 5090, RTX 5090 D
    case 0x2c02: case 0x2c05: // RTX 5080, RTX 5070 Ti
    case 0x2c18: case 0x2c58: // RTX 5090 Laptop
    case 0x2c19: case 0x2c59: // RTX 5080 Laptop
    case 0x2d04: case 0x2d05: // RTX 5060 Ti, RTX 5060
    case 0x2d18: case 0x2d58: // RTX 5070 Laptop
    case 0x2d19: case 0x2d59: // RTX 5060 Laptop
    case 0x2d98: case 0x2dd8: // RTX 5050 Laptop
    case 0x2f04:              // RTX 5070
    case 0x2f18: case 0x2f58: // RTX 5070 Ti Laptop
        return true;
    default:
        return false;
    }
}

bool supports_ada_pci(uint16_t vendor, uint16_t device)
{
    if (vendor != kVendor) return false;
    // GeForce desktop and laptop device IDs from the 570.190 PCI table.
    switch (device)
    {
    case 0x2684: case 0x2685: case 0x2689:
    case 0x2702: case 0x2704: case 0x2705: case 0x2709: case 0x2717: case 0x2757:
    case 0x2782: case 0x2783: case 0x2786: case 0x2788: case 0x27a0: case 0x27e0:
    case 0x2803: case 0x2805: case 0x2808: case 0x2820: case 0x2860:
    case 0x2882: case 0x28a0: case 0x28a1: case 0x28e0: case 0x28e1:
        return true;
    default:
        return false;
    }
}

bool supports_ampere_pci(uint16_t vendor, uint16_t device)
{
    if (vendor != kVendor) return false;
    // GA10x GeForce RTX 30 device IDs in NVIDIA's R570.190 table.
    switch (device)
    {
    case 0x2203: case 0x2204: case 0x2206: case 0x2207: case 0x2208: case 0x220a: case 0x2216:
    case 0x2414: case 0x2420: case 0x2460: case 0x2482: case 0x2484: case 0x2486: case 0x2487:
    case 0x2488: case 0x2489: case 0x249c: case 0x249d: case 0x24a0: case 0x24c7: case 0x24c9:
    case 0x24dc: case 0x24dd: case 0x24e0: case 0x2503: case 0x2504: case 0x2507: case 0x2508:
    case 0x2520: case 0x2521: case 0x2523: case 0x2544: case 0x2560: case 0x2563: case 0x2582:
    case 0x2584: case 0x25a0: case 0x25a2: case 0x25a5: case 0x25ab: case 0x25ac: case 0x25e0:
    case 0x25e2: case 0x25e5: case 0x25ec:
        return true;
    default:
        return false;
    }
}

bool supports_turing_pci(uint16_t vendor, uint16_t device)
{
    if (vendor != kVendor) return false;
    // TU10x/TU11x GeForce and TITAN desktop/laptop IDs in the R570.190 PCI table.
    switch (device)
    {
    case 0x1e02: case 0x1e04: case 0x1e07: case 0x1e81: case 0x1e82: case 0x1e84: case 0x1e87:
    case 0x1e89: case 0x1e90: case 0x1e91: case 0x1e93: case 0x1ec2: case 0x1ec7: case 0x1ed0:
    case 0x1ed1: case 0x1ed3: case 0x1f02: case 0x1f03: case 0x1f06: case 0x1f07: case 0x1f08:
    case 0x1f0a: case 0x1f10: case 0x1f11: case 0x1f12: case 0x1f14: case 0x1f15: case 0x1f42:
    case 0x1f47: case 0x1f50: case 0x1f51: case 0x1f54: case 0x1f55: case 0x1f82: case 0x1f83:
    case 0x1f91: case 0x1f95: case 0x1f96: case 0x1f99: case 0x1f9d: case 0x1fdd: case 0x2182:
    case 0x2184: case 0x2187: case 0x2188: case 0x2191: case 0x2192: case 0x21c4: case 0x21d1:
        return true;
    default:
        return false;
    }
}

BootResult boot_falcon(const GpuPciDevice &pci, const BootRegisters &io, const FalconBootFiles &files,
                       GspArchitecture architecture, FalconBootInputs &inputs, GspSession *session,
                       uint64_t console_bytes)
{
    inputs = {};
    if (session) *session = {};
    const bool ampere = architecture == GspArchitecture::Ampere;
    const bool turing = architecture == GspArchitecture::Turing;
    const bool supported = turing ? supports_turing_pci(pci.vendor, pci.device) :
                           ampere ? supports_ampere_pci(pci.vendor, pci.device) :
                           architecture == GspArchitecture::Ada && supports_ada_pci(pci.vendor, pci.device);
    const uint32_t needed = session ? kFalconBootBarBytes : kFalconProbeBarBytes;
    if (!supported || !io.read32 || (session && !io.write32) || pci.bars[0].bytes < needed)
        return {"falcon-pci-id", G2D_UNSUPPORTED};
    if (console_bytes && (!session || console_bytes > (64ULL << 20) || console_bytes > pci.bars[1].bytes ||
                          (console_bytes & (kConsoleAlignment - 1))))
        return {"falcon-console-size", G2D_UNSUPPORTED};
    uint32_t config = gpu_pci_read32(&pci, kPciCommand);
    if (!matches_pci_identity(pci) || config == __UINT32_MAX__)
        return {"falcon-pci-config", G2D_UNSUPPORTED, config};
    PciBootState command(pci, uint16_t(config));
    const BootResult power = command.enter_d0(config, session && !console_bytes, "falcon-pci-power", "falcon-pci-d3hot");
    if (power.status != G2D_OK) return power;

    for (uint32_t bar : kBootBars)
        if ((!bar || session) && !matches_bar(pci, bar)) return {"falcon-pci-bar-identity", G2D_UNSUPPORTED, bar};
    if (!(config & kPciMemory))
    {
        if (console_bytes) return {"falcon-console-decode", G2D_UNSUPPORTED, config};
        uint32_t observed;
        if (!command.enable(kPciMemory, observed)) return {"falcon-pci-memory-decode", G2D_DEVICE_LOST, observed};
    }
    const uint32_t chip = read(io, kBoot42);
    const uint32_t model = falcon_model(chip, architecture);
    if (!model) return {"falcon-architecture", G2D_UNSUPPORTED, chip};

    const bool tu11x = turing && model >= 116;
    const char *const boot_file = turing ? kTuringBootloaderFile : ampere ? kAmpereBootloaderFile : kAdaBootloaderFile;
    const char *const booter_file = turing ? (tu11x ? kTu11xBooterFile : kTu10xBooterFile) :
                                    ampere ? kAmpereBooterFile : kAdaBooterFile;
    const FirmwareFile &booter_source = tu11x ? files.alternate_booter : files.booter;
    FalconBootInputs candidate{};
    if (turing && !booter_source.read) return {"falcon-firmware-open", G2D_UNSUPPORTED, 0, booter_file};
    if (const char *file = parse_falcon_firmware(files, architecture, candidate.firmware, tu11x))
        return {"falcon-firmware-format", G2D_INVALID, 0, file};
    if (architecture == GspArchitecture::Ada)
    {
        const BootResult grant = ada_eeprom_access(io, session != nullptr);
        if (grant.status != G2D_OK) return grant;
    }
    BootRegisters rom = io;
    if (!parse_falcon_vbios({&rom, kFalconRomBytes, read_falcon_rom}, candidate.vbios, turing))
        return {"falcon-vbios-fwsec", G2D_INVALID};

    const auto &fwsec = candidate.vbios.fwsec;
    const auto &booter = candidate.firmware.booter;
    if (turing)
    {
        candidate.sec2_signature = booter.signatures;
    }
    else
    {
        candidate.fwsec_version = falcon_firmware_version(io, kGspVersionBase, fwsec.ucode_id);
        const uint32_t mask = candidate.vbios.signature_versions;
        if (candidate.fwsec_version >= 16 || !(mask & (1U << candidate.fwsec_version)))
            return {"falcon-fwsec-signature", G2D_UNSUPPORTED, candidate.fwsec_version};
        const uint32_t fwsec_slot = __builtin_popcount(mask & ((1U << candidate.fwsec_version) - 1));
        candidate.fwsec_signature = {fwsec.signatures.offset + fwsec_slot * kFalconSignatureBytes, kFalconSignatureBytes};

        candidate.sec2_version = falcon_firmware_version(io, kSec2VersionBase, booter.ucode_id);
        const uint64_t signatures = booter.signatures.bytes / kFalconSignatureBytes;
        if (candidate.sec2_version >= signatures)
            return {"falcon-sec2-signature", G2D_UNSUPPORTED, candidate.sec2_version};
        // The released Booter lists its production signatures newest first.
        const uint64_t sec2_slot = signatures - 1 - candidate.sec2_version;
        candidate.sec2_signature = {booter.signatures.offset + sec2_slot * kFalconSignatureBytes, kFalconSignatureBytes};
    }
    inputs = candidate;
    if (!session) return {"falcon-boot-inputs", G2D_OK, chip};

    const uint32_t subsystem = gpu_pci_read32(&pci, 0x2c);
    if (subsystem == __UINT32_MAX__) return {"falcon-pci-config", G2D_UNSUPPORTED, subsystem};
    const BootResult wpr_check = check_falcon_wpr(io);
    if (wpr_check.status != G2D_OK) return wpr_check;

    uint32_t gfw = 0;
    if (!wait_for(2050000000ULL, [&] {
            const uint32_t cpu = read(io, kGspCpu);
            const uint32_t access = read(io, kGfwAccess);
            if (!falcon_register_valid(cpu) || !(cpu & (1U << 4)) || !falcon_register_valid(access) || !(access & 1))
                return false;
            gfw = read(io, kGfwProgress);
            return falcon_register_valid(gfw) && (gfw & 0xff) == 0xff;
        }))
        return {"falcon-gfw-ready", G2D_TIMED_OUT, gfw};
    const uint32_t hwcfg = read(io, kGspHwcfg2);
    if (!falcon_register_valid(hwcfg) || !(hwcfg & (1U << 10)))
        return {"falcon-gsp-riscv-cap", G2D_UNSUPPORTED, hwcfg};
    uint32_t readable = 0;
    const uint32_t heads = falcon_active_heads(io, readable);
    if (!readable) return {"falcon-scanout-read", G2D_DEVICE_LOST};
    if (console_bytes)
    {
        if (!heads) return {"scanout-head-before", G2D_UNSUPPORTED};
        // Physical VID_MEM at offset zero. A virtual BAR1 requires an RM
        // mapping, and a GOP CPU address cannot attest to its translation.
        const uint32_t block = read(io, kBar1Block);
        if (block) return {"falcon-console-bar1-before", G2D_UNSUPPORTED, block};
    }
    else if (heads)
    {
        return {"falcon-active-scanout", G2D_BUSY, heads};
    }
    const uint32_t memory_range = read(io, turing ? kTuringMemoryRange : kVramMib);
    if (!falcon_register_valid(memory_range)) return {"falcon-vram-size", G2D_DEVICE_LOST, memory_range};
    uint32_t capacity_mib = memory_range;
    if (turing)
    {
        capacity_mib = ((memory_range >> 4) & 63) << (memory_range & 15);
        if (memory_range & (1U << 30)) capacity_mib = capacity_mib * 15 / 16; // ECC takes one sixteenth.
    }
    if (capacity_mib < 512 || capacity_mib > 32768)
        return {"falcon-vram-size", G2D_UNSUPPORTED, capacity_mib};
    const uint32_t chip0 = read(io, 0);
    if (!falcon_register_valid(chip0)) return {"falcon-chip-register", G2D_DEVICE_LOST, chip0};

    BootDma dma;
    BootResult result = load_gsp_dma(dma, files.gsp, files.bootloader, candidate.firmware.gsp, architecture, boot_file,
                                     turing ? kTuringGspFile : kGspFile);
    if (result.status != G2D_OK) return result;
    auto &workspace = *static_cast<Workspace *>(dma.workspace.data);
    const uint32_t vga = read(io, kVgaWorkspace);
    if (!falcon_framebuffer_layout(workspace.wpr, capacity_mib, vga, turing))
        return {"falcon-vram-layout", G2D_UNSUPPORTED, vga};
    if (console_bytes > workspace.wpr.reserved_start)
        return {"falcon-console-wpr-overlap", G2D_UNSUPPORTED};

    FalconDma fwsec_dma, sec2_dma;
    const FirmwareFile prom{&rom, kFalconRomBytes, read_falcon_rom};
    uint32_t loader[kTuringLoaderBytes / sizeof(uint32_t)];
    if (turing && !read_firmware(files.generic_loader, {0, sizeof(loader)}, loader))
        return {"turing-fwsec-loader-read", G2D_INVALID, 0, kTuringLoaderFile};
    result = turing ? load_turing_fwsec(fwsec_dma, prom, candidate.vbios) :
             load_falcon_image(fwsec_dma, prom, fwsec, candidate.fwsec_signature, "falcon-fwsec-load");
    if (result.status != G2D_OK) return result;
    result = load_falcon_image(sec2_dma, booter_source, booter, candidate.sec2_signature, "falcon-sec2-load", booter_file);
    if (result.status != G2D_OK) return result;
    write_frts_command(fwsec_dma, candidate.vbios, workspace.wpr);

    session->architecture = architecture;
    session->chip_model = model;
    session->pci_woke_d3hot = command.woke_d3hot();
    session->pci_restored_bars = command.restored_bars();
    session->queue.initialize(workspace.commands, workspace.status, workspace.status_snapshot);
    auto finish = [&](BootResult state) {
        state.published = dma.published || fwsec_dma.retained || sec2_dma.retained;
        // FWSEC can leave device-side WPR state after its DMA buffer retires.
        command.retained = state.published || (command.woke_d3hot() && fwsec_dma.started);
        if (state.status != G2D_OK) *session = {};
        return state;
    };
    const G2DStatus queue = queue_startup(session->queue, architecture, pci, subsystem, console_bytes);
    if (queue != G2D_OK) return finish({"falcon-gsp-command-queue", queue});
    uint32_t active;
    if (!command.enable(kPciMemory | kPciBusMaster, active))
        return finish({"falcon-pci-bus-master", G2D_DEVICE_LOST, active});
    result = reset_falcon(io, FalconEngine::Gsp, chip0, false, turing);
    if (result.status != G2D_OK) return finish(result);
    result = turing ? run_turing_fwsec(io, fwsec, fwsec_dma, loader) :
             run_falcon(io, FalconEngine::Gsp, fwsec, fwsec_dma);
    if (result.status != G2D_OK) return finish(result);
    const uint32_t scratch = read(io, kFrtsError);
    const uint32_t locked_low = read(io, kWpr2Low), locked_high = read(io, kWpr2High);
    if (!falcon_register_valid(scratch) || scratch >> 16)
        return finish({"falcon-frts-status", G2D_DEVICE_LOST, scratch});
    if (!falcon_register_valid(locked_low) || !falcon_register_valid(locked_high) || !(locked_high >> 4) ||
        (locked_low >> 4) != workspace.wpr.frts_offset / kPageBytes)
        return finish({"falcon-frts-region", G2D_DEVICE_LOST, locked_low});
    fwsec_dma.retained = false;

    result = reset_falcon(io, FalconEngine::Gsp, chip0, true, turing);
    if (result.status != G2D_OK) return finish(result);
    result = reset_falcon(io, FalconEngine::Sec2, chip0, false, turing);
    if (result.status != G2D_OK) return finish(result);
    const uint64_t libos = dma.workspace.physical + __builtin_offsetof(Workspace, libos);
    const uint64_t wpr = dma.workspace.physical + __builtin_offsetof(Workspace, wpr);
    dma.published = true;
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    write(io, kGspMailbox0, uint32_t(libos));
    write(io, kGspMailbox1, uint32_t(libos >> 32));
    result = turing ? run_turing_booter(io, booter, sec2_dma, wpr) :
             run_falcon(io, FalconEngine::Sec2, booter, sec2_dma, wpr);
    if (result.status != G2D_OK) return finish(result);
    write(io, kGspOs, candidate.firmware.gsp.boot_app_version);
    uint32_t cpu = 0;
    if (!wait_for(kFspTimeoutNs, [&] {
            cpu = read(io, turing ? kTuringRiscvStatus : kRiscvCpu);
            return falcon_register_valid(cpu) && (cpu & (turing ? 1U : kRiscvActive));
        }))
        return finish({"falcon-gsp-riscv-active", G2D_TIMED_OUT, cpu});
    result = query_gsp(pci, io, *session, capacity_mib, console_bytes, heads);
    if (result.status == G2D_OK) sec2_dma.retained = false;
    return finish(result);
}

BootResult gsp_drain_events(GspSession &session, const BootRegisters &io, const char *stage)
{
    if (session.transport_failed) return {stage, G2D_DEVICE_LOST, 0, nullptr, true};
    if (session.fault_event) return {"gsp-fault", G2D_DEVICE_LOST, session.fault_event, nullptr, true};
    const uint64_t begin = gpu_now_ns();
    // The ring bounds work per fence poll even if the device posts new events
    // while we drain it. A busy ring will be checked again before retirement.
    for (uint32_t i = 0; i < kGspQueueEntries; ++i)
    {
        GspRpcResponse event{};
        const auto status = session.queue.receive(event);
        if (status == G2D_PENDING) return {stage, G2D_OK, 0, nullptr, true};
        if (status == G2D_BUSY) return {stage, G2D_PENDING, 0, nullptr, true};
        const BootResult result = status == G2D_OK
                                 ? handle_gsp_event(session, io, event, stage, begin, G2D_DEVICE_TIMEOUT_NS)
                                 : BootResult{stage, status, 0, nullptr, true};
        if (result.status == G2D_OK) continue;
        if (status == G2D_OK && is_hardware_fault(event))
            session.fault_event = event.function;
        else
            session.transport_failed = true;
        return result;
    }
    return {stage, G2D_PENDING, 0, nullptr, true};
}

BootResult gsp_request(GspSession &session, const BootRegisters &io, uint32_t function, const char *stage,
                       void *payload, uint32_t bytes, uint32_t &received)
{
    return request_rpc(session, io, function, stage, payload, bytes, received);
}

BootResult boot_blackwell(const GpuPciDevice &pci, const BootRegisters &io, const FirmwareFiles &files,
                          GspSession &session, uint64_t console_bytes)
{
    session = {};
    if (!supports_blackwell_pci(pci.vendor, pci.device) || !io.read32 || !io.write32 ||
        console_bytes > (64ULL << 20) || (console_bytes & (kPageBytes - 1)))
        return {"pci-id", G2D_UNSUPPORTED};
    uint32_t config = gpu_pci_read32(&pci, kPciCommand);
    if (!matches_pci_identity(pci) || config == __UINT32_MAX__)
        return {"pci-config", G2D_UNSUPPORTED, config};
    PciBootState command(pci, uint16_t(config));
    const BootResult power = command.enter_d0(config, !console_bytes, "pci-power", "pci-d3hot");
    if (power.status != G2D_OK) return power;
    const uint32_t subsystem = gpu_pci_read32(&pci, 0x2c);
    if (subsystem == __UINT32_MAX__) return {"pci-config", G2D_UNSUPPORTED, subsystem};
    for (uint32_t bar : kBootBars)
        if (!matches_bar(pci, bar)) return {"pci-bar-identity", G2D_UNSUPPORTED, bar};

    if (!(config & kPciMemory))
    {
        // The console path borrows an already active firmware aperture.
        if (console_bytes) return {"pci-console-decode", G2D_UNSUPPORTED, config};
        uint32_t observed;
        if (!command.enable(kPciMemory, observed)) return {"pci-memory-decode", G2D_DEVICE_LOST, observed};
    }
    const uint32_t chip = read(io, kBoot42);
    const uint32_t model = blackwell_model(chip);
    if (!model)
        return {"architecture", G2D_UNSUPPORTED, chip};
    // PCI configuration can be accessible before FSP finishes booting
    // after a chip reset. Read the protected region only once FSP is ready.
    if (!wait_for(kSecureBootTimeoutNs, [&] { return read(io, kThermScratch) == kFspReady; }))
        return {"fsp-ready", G2D_TIMED_OUT, read(io, kThermScratch)};
    BootResult result = check_blackwell_wpr(io);
    if (result.status != G2D_OK) return result;
    const uint32_t vram = read(io, kVramMib);
    if (vram < 512 || vram > 32768)
        return {"vram-size", G2D_UNSUPPORTED, vram};
    const uint32_t boot_heads = console_bytes ? blackwell_active_heads(io, kAllDisplayHeads) : 0;
    if (console_bytes && !boot_heads) return {"scanout-head-before", G2D_UNSUPPORTED};

    FirmwareLayout firmware{};
    if (const char *file = parse_firmware(files, firmware))
        return {"firmware-format", G2D_INVALID, 0, file};
    BootDma dma;
    result = load_dma(dma, files, firmware);
    if (result.status != G2D_OK) return result;
    auto &workspace = *static_cast<Workspace *>(dma.workspace.data);
    session.chip_model = model;
    session.pci_woke_d3hot = command.woke_d3hot();
    session.pci_restored_bars = command.restored_bars();
    session.queue.initialize(workspace.commands, workspace.status, workspace.status_snapshot);
    const G2DStatus status = queue_startup(session.queue, GspArchitecture::Blackwell, pci, subsystem, console_bytes);
    if (status != G2D_OK) return {"gsp-command-queue", status};

    uint32_t active;
    if (!command.enable(kPciMemory | kPciBusMaster, active)) return {"pci-bus-master", G2D_DEVICE_LOST, active};
    result = start_fsp(io, firmware, dma);
    command.retained = dma.published;
    if (result.status != G2D_OK) return result;
    result = finish_fsp_boot(io, dma.workspace.physical + __builtin_offsetof(Workspace, fmc_arguments),
                             firmware.boot_app_version);
    if (result.status != G2D_OK) return result;
    return query_gsp(pci, io, session, vram, console_bytes, boot_heads);
}
} // namespace gpu::nvidia

#pragma once

#include <graphics/gpu_platform.h>

#include "firmware.h"
#include "gsp_queue.h"

namespace gpu::nvidia {
inline constexpr uint16_t kVendor = 0x10de;
inline constexpr uint32_t kBootBarBytes = 0xad1000;
inline constexpr uint32_t kFalconProbeBarBytes = 0x825000;
inline constexpr uint32_t kFalconBootBarBytes = 0x842000;
inline constexpr uint64_t kConsoleAlignment = 64 * 1024;
inline constexpr uint32_t kGspRmFree = 10;

bool supports_blackwell_pci(uint16_t vendor, uint16_t device);
bool supports_ada_pci(uint16_t vendor, uint16_t device);
bool supports_ampere_pci(uint16_t vendor, uint16_t device);
bool supports_turing_pci(uint16_t vendor, uint16_t device);

struct BootRegisters
{
    void *context;
    uint32_t (*read32)(void *context, uint32_t offset);
    void (*write32)(void *context, uint32_t offset, uint32_t value);
    uint32_t bar_bytes{};
};

struct BootResult
{
    const char *stage;
    G2DStatus status;
    uint32_t detail{};
    const char *file{};
    bool published{};
    uint64_t vram_bytes{};
    uint32_t engine_caps[3]{};
    bool rpc_acknowledged{};
    uint32_t rpc_private_result{};
};

struct GopBarBinding
{
    GpuPciDevice owner{};
    uint32_t bar{};
};

struct PciState
{
    uint32_t identity, command, pmcsr_offset, pmcsr;
};

struct GspSession
{
    GspQueue queue;
    GpuPciDevice pci{};
    GspArchitecture architecture{};
    uint32_t internal_client{}, internal_subdevice{};
    uint32_t chip_model{};
    uint32_t boot_sequences{};
    uint64_t vram_bytes{};
    uint64_t console_base{}, console_bytes{};
    GopBarBinding hybrid_gop{};
    bool pci_woke_d3hot{};
    bool pci_restored_bars{};
    // The boot worker, then the registered renderer, owns the RPC queue.
    // A missing or invalid reply makes the next response ambiguous for both engines.
    bool transport_failed{};
    // An asynchronous hardware alarm stops drawing but may leave RM able to free clients.
    uint32_t fault_event{};

    bool can_submit() const { return !transport_failed && !fault_event; }
};

struct FalconBootInputs
{
    FalconBootLayout firmware;
    FalconVbiosLayout vbios;
    FirmwareRange fwsec_signature, sec2_signature;
    uint32_t fwsec_version, sec2_version;
};

// A null session inspects the firmware and fuse inputs. Pass the aligned
// console extent only when GOP is backed by the beginning of this BAR1.
BootResult boot_falcon(const GpuPciDevice &pci, const BootRegisters &registers, const FalconBootFiles &files,
                       GspArchitecture architecture, FalconBootInputs &inputs, GspSession *session = nullptr,
                       uint64_t console_bytes = 0);

// Called by one boot worker. FSP ownership of any of the DMA memory makes the
// entire allocation set boot-lived, including on failed or timed-out boots.
BootResult boot_blackwell(const GpuPciDevice &pci, const BootRegisters &registers, const FirmwareFiles &firmware,
                          GspSession &session, uint64_t console_bytes = 0);
PciState read_pci_state(const GpuPciDevice &pci);
BootResult check_active_pci_binding(const GpuPciDevice &pci, bool require_bar1 = true);
BootResult check_console_binding(const BootRegisters &registers, const GspSession &session);

// One in-flight RPC. Record hardware alarms on the session while waiting
// for the matched reply that establishes RM ownership.
BootResult gsp_request(GspSession &session, const BootRegisters &registers, uint32_t function, const char *stage,
                       void *payload, uint32_t bytes, uint32_t &received);
BootResult gsp_drain_events(GspSession &session, const BootRegisters &registers, const char *stage);
} // namespace gpu::nvidia

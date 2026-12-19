#pragma once

#include <graphics/accel2d.h>

// Boot-lived PCI descriptors. Cookie belongs to the kernel; modules must not dereference it.
typedef struct GpuPciBar
{
    uint64_t address, bytes; // I/O BAR bytes may be zero when boot discovery did not size them.
    uint32_t memory;
} GpuPciBar;

typedef struct GpuPciDevice
{
    uint16_t  vendor, device, segment;
    uint8_t   bus, slot, function, revision;
    uint32_t  class_code;
    GpuPciBar bars[6];
    void     *cookie;
} GpuPciDevice;

typedef struct GpuDmaBuffer
{
    uint64_t physical, bytes;
    void    *data;
} GpuDmaBuffer;

#ifdef __cplusplus
extern "C" {
#endif

// Enumerates display-class devices only; INVALID marks the end. No PCI BAR probing/reassignment.
G2DStatus gpu_pci_device(uint32_t index, GpuPciDevice *device);
uint32_t  gpu_pci_read32(const GpuPciDevice *device, uint32_t offset);
void      gpu_pci_write32(const GpuPciDevice *device, uint32_t offset, uint32_t value);
// New supervisor/NX/UC alias of a validated memory BAR slice, never an identity/HHDM remap.
// The one-GiB graphics MMIO aperture at ffffc07f00000000 shares the heap's permanent
// upper-half root, beyond its 2-GiB growth limit, and is reserved for the entire boot.
G2DStatus gpu_mmio_map(const GpuPciDevice *device, uint32_t bar, uint64_t offset, uint64_t bytes, void **mapped);
// Physically contiguous, page-aligned, zeroed, coherent x86 DMA memory below 4 GiB.
// The driver must prove DMA stopped before freeing. A timeout alone is insufficient.
G2DStatus gpu_dma_allocate(uint64_t bytes, GpuDmaBuffer *buffer);
void      gpu_dma_release(GpuDmaBuffer *buffer);
uint64_t  gpu_now_ns(void);
void      gpu_sleep_ns(uint64_t ns);
// The product boot owner publishes this only after its final GOP/debug writes.
// Native primary-device reset/takeover must wait for that release.
uint32_t  gpu_boot_display_ready(void);
void      gpu_boot_display_release(void);

#ifdef __cplusplus
}
#endif

#include "vmware_svga.h"

namespace gpu {
// Keep register access separate from the transport so host ownership tests can
// drive the unmodified command/retirement paths with device-owned register state.
uint32_t VmwareSvga::read(uint32_t index) const
{
    uint32_t value;
    __asm__ volatile("outl %0, %1" : : "a"(index), "Nd"(io_base_) : "memory");
    __asm__ volatile("inl %1, %0" : "=a"(value) : "Nd"(uint16_t(io_base_ + 1)) : "memory");
    return value;
}

void VmwareSvga::write(uint32_t index, uint32_t value) const
{
    __asm__ volatile("outl %0, %1" : : "a"(index), "Nd"(io_base_) : "memory");
    __asm__ volatile("outl %0, %1" : : "a"(value), "Nd"(uint16_t(io_base_ + 1)) : "memory");
}
} // namespace gpu

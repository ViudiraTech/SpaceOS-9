/* SPDX-License-Identifier: Apache-2.0 */
/* NVIDIA GSP-RM R570.190 backend for SpaceKernel's Linux-ABI nouveau DRM core. */
#pragma once

#include "boot.h"

namespace gpu::nvidia {

bool nouveau_hw_register(const GpuPciDevice &pci, GspSession &session, const BootRegisters &io,
                         uint32_t width, uint32_t height);
void nouveau_hw_unregister();

} // namespace gpu::nvidia

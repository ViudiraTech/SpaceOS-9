#include "svga_memory.h"

namespace gpu {
G2DStatus svga_memory_allocate(uint32_t bytes, SvgaMemory *memory)
{
    if (!memory || memory->data.data || memory->tables.data || !bytes || bytes > 32U * 1024 * 1024) return G2D_INVALID;
    G2DStatus status = gpu_dma_allocate(bytes, &memory->data);
    if (status != G2D_OK) return status;
    const uint32_t pages = (bytes + 4095U) / 4096;
    memory->bytes        = bytes;
    memory->root_pfn     = uint32_t(memory->data.physical >> 12);
    if (pages == 1) return G2D_OK; // PT_0: the root is the data page itself.
    const uint32_t leaves      = (pages + 1023U) / 1024;
    const uint32_t table_pages = leaves == 1 ? 1 : leaves + 1;
    status                     = gpu_dma_allocate(uint64_t(table_pages) * 4096, &memory->tables);
    if (status != G2D_OK)
    {
        svga_memory_release(memory);
        return status;
    }
    memory->root_pfn = uint32_t(memory->tables.physical >> 12);
    memory->depth    = leaves == 1 ? 1 : 2;
    auto *root       = static_cast<uint32_t *>(memory->tables.data);
    auto *entries    = leaves == 1 ? root : root + 1024;
    for (uint32_t i = 0; i < pages; ++i)
        entries[i] = uint32_t((memory->data.physical >> 12) + i);
    if (leaves > 1)
        for (uint32_t i = 0; i < leaves; ++i)
            root[i] = memory->root_pfn + i + 1;
    __atomic_thread_fence(__ATOMIC_RELEASE);
    return G2D_OK;
}

void svga_memory_release(SvgaMemory *memory)
{
    if (!memory) return;
    gpu_dma_release(&memory->tables);
    gpu_dma_release(&memory->data);
    *memory = {};
}
} // namespace gpu

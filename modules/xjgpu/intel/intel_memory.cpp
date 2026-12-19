#include "intel_memory.h"

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);

namespace gpu {
G2DStatus intel_ggtt_pte(IntelGeneration generation, uint64_t physical, uint64_t *entry)
{
    if (!entry) return G2D_INVALID;
    *entry = 0;
    if (generation != IntelGeneration::Haswell && generation != IntelGeneration::Skylake) return G2D_UNSUPPORTED;
    if ((physical & 4095) || physical >= (1ULL << 39)) return G2D_INVALID;
    // Gen7.5 packs physical [38:32] into [10:4] of a 32-bit PTE. Cache
    // control is UC (zero), suitable for initial private ring/staging pages.
    // Gen9 client GGTT has 64-bit PTEs, physical [38:12], present [0];
    // [11:1] is ignored. Do not confuse it with Gen9 PPGTT's PAT/RW bits.
    *entry = generation == IntelGeneration::Haswell ? (physical & 0xfffff000ULL) | ((physical >> 28) & 0x7f0) | 1
                                                    : physical | 1;
    return G2D_OK;
}

uint64_t IntelGgtt::read_entry(uint32_t index) const
{
    return generation_ == IntelGeneration::Haswell ? static_cast<volatile uint32_t *>(table_)[index]
                                                   : static_cast<volatile uint64_t *>(table_)[index];
}

void IntelGgtt::write_entry(uint32_t index, uint64_t value)
{
    if (generation_ == IntelGeneration::Haswell)
        static_cast<volatile uint32_t *>(table_)[index] = uint32_t(value);
    else
        static_cast<volatile uint64_t *>(table_)[index] = value;
}

G2DStatus IntelGgtt::initialize(IntelGeneration generation, volatile void *table, uint32_t table_bytes, uint32_t first,
                                uint32_t pages, Invalidate invalidate, void *context, bool restore_allocations_only)
{
    if (table_) return G2D_BUSY;
    if (generation != IntelGeneration::Haswell && generation != IntelGeneration::Skylake) return G2D_UNSUPPORTED;
    const uint32_t entry_bytes = generation == IntelGeneration::Haswell ? 4 : 8;
    if (!table || (uintptr_t(table) & (entry_bytes - 1)) || !invalidate || !pages || pages > 65536 ||
        (table_bytes % entry_bytes) || uint64_t(first) + pages > table_bytes / entry_bytes ||
        uint64_t(first) + pages > (1U << 20))
        return G2D_INVALID;
    auto *original = static_cast<uint64_t *>(malloc(uint64_t(pages) * 8));
    auto *used     = static_cast<uint8_t *>(malloc(pages));
    if (!original || !used)
    {
        free(original);
        free(used);
        return G2D_NO_MEMORY;
    }
    for (uint32_t i = 0; i < pages; ++i)
    {
        original[i] = entry_bytes == 4 ? static_cast<volatile uint32_t *>(table)[first + i]
                                       : static_cast<volatile uint64_t *>(table)[first + i];
        used[i]     = 0;
        if (original[i] & 1)
        {
            free(original);
            free(used);
            return G2D_BUSY; // An existing mapping may belong to the firmware display.
        }
    }
    generation_ = generation;
    table_      = table;
    first_      = first;
    pages_      = pages;
    original_   = original;
    used_       = used;
    invalidate_ = invalidate;
    context_    = context;
    fault_      = false;
    restore_allocations_only_ = restore_allocations_only;
    return G2D_OK;
}

bool IntelGgtt::overlaps(uint64_t address, uint64_t bytes) const
{
    const uint64_t first = uint64_t(first_) * 4096, end = uint64_t(first_ + pages_) * 4096;
    return pages_ && bytes && address < end && (address >= first || bytes > first - address);
}

G2DStatus IntelGgtt::allocate(uint32_t bytes, IntelGttAllocation **result)
{
    if (!bytes || bytes > 32U * 1024 * 1024) return G2D_INVALID;
    return allocate_aligned(bytes, 4096, result);
}

G2DStatus IntelGgtt::allocate_aligned(uint32_t bytes, uint32_t alignment_bytes, IntelGttAllocation **result)
{
    if (!result) return G2D_INVALID;
    *result = nullptr;
    if (!healthy()) return G2D_DEVICE_LOST;
    constexpr uint32_t kMaximumBytes = 32U * 1024 * 1024 + 136U * 4096;
    if (!bytes || bytes > kMaximumBytes || alignment_bytes < 4096 || (alignment_bytes & (alignment_bytes - 1)) ||
        (alignment_bytes & 4095))
        return G2D_INVALID;
    const uint32_t count = (bytes + 4095) / 4096;
    const uint32_t alignment_pages = alignment_bytes / 4096;
    uint32_t       start = 0;
    bool           found = false;
    for (uint32_t candidate = 0; candidate + count < pages_;)
    {
        const uint32_t absolute = first_ + candidate;
        const uint32_t aligned  = (absolute + alignment_pages - 1) & ~(alignment_pages - 1);
        candidate               = aligned - first_;
        if (candidate + count >= pages_) break;

        uint32_t occupied = candidate + count + 1;
        for (uint32_t i = candidate; i <= candidate + count; ++i)
        {
            if (used_[i])
            {
                occupied = i;
                break;
            }
        }
        if (occupied == candidate + count + 1)
        {
            start = candidate;
            found = true;
            break;
        }
        candidate = occupied + 1;
    }
    if (!found) return G2D_NO_MEMORY; // One invalid trailing guard per allocation.
    for (uint32_t i = start; i <= start + count; ++i)
        if (read_entry(first_ + i) != original_[i])
        {
            fault_ = true;
            return G2D_DEVICE_LOST;
        }
    auto *allocation = static_cast<IntelGttAllocation *>(malloc(sizeof(IntelGttAllocation)));
    if (!allocation) return G2D_NO_MEMORY;
    *allocation      = {};
    G2DStatus status = gpu_dma_allocate(uint64_t(count) * 4096, &allocation->memory);
    uint64_t  pte    = 0;
    if (status == G2D_OK && (!allocation->memory.data || allocation->memory.bytes < uint64_t(count) * 4096 ||
                             allocation->memory.physical > (1ULL << 39) - uint64_t(count) * 4096 ||
                             intel_ggtt_pte(generation_, allocation->memory.physical, &pte) != G2D_OK))
        status = G2D_INVALID;
    if (status != G2D_OK)
    {
        gpu_dma_release(&allocation->memory);
        free(allocation);
        return status; // Nothing was published.
    }
    allocation->first   = start;
    allocation->pages   = count;
    allocation->address = uint64_t(first_ + start) * 4096;
    allocation->next    = allocations_;
    allocations_        = allocation; // Journal before the first address reaches hardware.
    for (uint32_t i = start; i <= start + count; ++i)
        used_[i] = 1;
    for (uint32_t i = 0; i < count; ++i)
    {
        intel_ggtt_pte(generation_, allocation->memory.physical + uint64_t(i) * 4096, &pte);
        write_entry(first_ + start + i, pte);
    }
    __asm__ volatile("sfence" ::: "memory");
    for (uint32_t i = 0; i < count; ++i)
    {
        intel_ggtt_pte(generation_, allocation->memory.physical + uint64_t(i) * 4096, &pte);
        if (read_entry(first_ + start + i) != pte)
        {
            fault_ = true;
            return G2D_DEVICE_LOST;
        }
    }
    status = invalidate_(context_);
    if (status != G2D_OK)
    {
        fault_ = true;
        // Publication has happened. Never report a harmless rejection such as
        // BUSY/NO_MEMORY/PENDING: callers must treat this arena as lost and
        // leave the journal pinned until the engines are proven stopped.
        return status == G2D_TIMED_OUT ? G2D_TIMED_OUT : G2D_DEVICE_LOST;
    }
    *result = allocation;
    return G2D_OK;
}

void IntelGgtt::restore(const IntelGttAllocation &allocation)
{
    for (uint32_t i = 0; i < allocation.pages; ++i)
        write_entry(first_ + allocation.first + i, original_[allocation.first + i]);
    __asm__ volatile("sfence" ::: "memory");
}

bool IntelGgtt::original_matches(uint32_t first, uint32_t pages) const
{
    for (uint32_t i = first; i < first + pages; ++i)
        if (read_entry(first_ + i) != original_[i]) return false;
    return true;
}

G2DStatus IntelGgtt::release(IntelGttAllocation *allocation)
{
    if (!allocation) return G2D_OK;
    if (!healthy()) return G2D_DEVICE_LOST;
    IntelGttAllocation **link = &allocations_;
    while (*link && *link != allocation)
        link = &(*link)->next;
    if (!*link) return G2D_INVALID;
    restore(*allocation);
    if (!original_matches(allocation->first, allocation->pages))
    {
        fault_ = true;
        return G2D_DEVICE_LOST;
    }
    G2DStatus status = invalidate_(context_);
    if (status != G2D_OK)
    {
        fault_ = true;
        return status == G2D_TIMED_OUT ? G2D_TIMED_OUT : G2D_DEVICE_LOST;
    }
    *link = allocation->next;
    for (uint32_t i = allocation->first; i <= allocation->first + allocation->pages; ++i)
        used_[i] = 0;
    gpu_dma_release(&allocation->memory);
    free(allocation);
    return G2D_OK;
}

G2DStatus IntelGgtt::close_after_stop()
{
    if (!table_) return G2D_OK;
    if (restore_allocations_only_)
    {
        // A later firmware mapping may occupy a page we never allocated.
        // Keep it intact, including pages used only as allocation guards.
        for (auto *allocation = allocations_; allocation; allocation = allocation->next)
        {
            restore(*allocation);
            if (!original_matches(allocation->first, allocation->pages))
            {
                fault_ = true;
                return G2D_DEVICE_LOST;
            }
        }
    }
    else
    {
        // Fixed-range owners restore invalid firmware values exactly.
        for (uint32_t i = 0; i < pages_; ++i)
            write_entry(first_ + i, original_[i]);
        __asm__ volatile("sfence" ::: "memory");
        if (!original_matches(0, pages_))
        {
            fault_ = true;
            return G2D_DEVICE_LOST;
        }
    }
    while (allocations_)
    {
        auto *allocation = allocations_;
        allocations_     = allocation->next;
        gpu_dma_release(&allocation->memory);
        free(allocation);
    }
    free(original_);
    free(used_);
    original_ = nullptr;
    used_     = nullptr;
    table_    = nullptr;
    first_ = pages_ = 0;
    invalidate_     = nullptr;
    context_        = nullptr;
    fault_          = false;
    return G2D_OK;
}
} // namespace gpu

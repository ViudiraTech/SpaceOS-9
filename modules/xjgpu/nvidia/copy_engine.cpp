#include "copy_engine.h"

extern "C" void *memset(void *, int, __SIZE_TYPE__);

namespace gpu::nvidia {
namespace {
constexpr uint32_t kCopySubchannel = 4;
constexpr uint32_t kSetObject = 0, kLaunchDma = 0x300, kOffsetInUpper = 0x400, kSemaphoreUpper = 0x240;
constexpr uint32_t kOffsetOutUpper = 0x408, kLineLength = 0x418, kRemapConstant = 0x700;
constexpr uint32_t kPitchedTransfer = 2 | (1U << 7) | (1U << 8);
constexpr uint32_t kCopyPitch = kPitchedTransfer | (1U << 9);
constexpr uint32_t kFillPitch = kPitchedTransfer | (1U << 10);
constexpr uint32_t kRemapDwordConstantA = (3U << 16) | 4U;
constexpr uint32_t kReleaseAfterFlush = (1U << 2) | (1U << 3);
constexpr uint32_t kReleaseWords = 6, kCopyWords = 11;
constexpr uint32_t kPage = 4096, kPagesPerTable = kPage / sizeof(uint64_t);
constexpr uint32_t kLeafSpan = kPage * kPagesPerTable;
constexpr uint64_t kVirtualLimit = 1ULL << 40;
constexpr uint64_t kSystemLimit = 1ULL << 32;
constexpr uint64_t kVer3Directory = (2ULL << 1) | (2ULL << 3); // coherent, cached, ATS disabled
constexpr uint64_t kVer3SystemPage = 1 | (2ULL << 1) | (1ULL << 3) | (6ULL << 8);
constexpr uint64_t kVer3VideoPage = 1 | (6ULL << 8);
constexpr uint64_t kVer2Directory = (2ULL << 1) | (1ULL << 3); // coherent, volatile
constexpr uint64_t kVer2VideoPage = 1 | (1ULL << 7) | (6ULL << 56); // valid, no atomics, generic
constexpr uint64_t kVer2SystemPage = kVer2VideoPage | (2ULL << 1) | (1ULL << 3);
static_assert(kCopySystemVa % (1ULL << 29) == 0 && kCopyVideoVa - kCopySystemVa + kCopyMaxVideoBytes < (1ULL << 29));
static_assert(kGrSystemVa % (1ULL << 29) == 0 && kGrVideoVa < kVirtualLimit);
constexpr uint64_t kScanoutOffset = kCopyScanoutVa - kCopySystemVa;
constexpr uint64_t kTransferOffset = kCopyTransferVa - kCopySystemVa;
static_assert(kScanoutOffset % kLeafSpan == 0 && kCopyVideoVa + kCopyMaxVideoBytes <= kCopyScanoutVa);
static_assert(kTransferOffset % kLeafSpan == 0 && kTransferOffset + kMaxCopyTransferBytes <= (1ULL << 29));

constexpr uint32_t method(uint32_t reg, uint32_t words)
{
    return (2U << 28) | (words << 16) | (kCopySubchannel << 13) | (reg >> 2);
}

bool pixels_fit(CopyPixels area, uint64_t row_bytes, uint32_t height)
{
    if ((area.gpu_va | area.pitch) & 3 || area.gpu_va < kCopySystemVa || area.gpu_va >= kVirtualLimit ||
        row_bytes > area.pitch)
        return false;
    const uint64_t last = uint64_t(height - 1) * area.pitch;
    return last <= area.bytes && row_bytes <= area.bytes - last &&
           last < kVirtualLimit - area.gpu_va && row_bytes <= kVirtualLimit - area.gpu_va - last;
}

bool valid_pages(CopyPages pages, uint64_t limit, uint64_t max_bytes)
{
    return !((pages.physical | pages.bytes) & (kPage - 1)) &&
           pages.bytes && pages.bytes <= max_bytes &&
           pages.physical < limit && pages.bytes <= limit - pages.physical;
}

bool overlaps(CopyPages a, CopyPages b)
{
    return a.physical < b.physical + b.bytes && b.physical < a.physical + a.bytes;
}

constexpr uint32_t upper_table_pages(CopyPageFormat format)
{
    return format == CopyPageFormat::Ver2 ? 4 : 5;
}

constexpr uint32_t leaf_pages(uint64_t bytes)
{
    return uint32_t((bytes + kLeafSpan - 1) / kLeafSpan);
}

void write_pages(uint64_t *leaf, CopyPages pages, uint64_t flags, uint32_t address_shift)
{
    for (uint64_t offset = 0; offset < pages.bytes; offset += kPage)
        leaf[offset / kPage] = ((pages.physical + offset) >> address_shift) | flags;
}
} // namespace

CopyBatch::CopyBatch(uint32_t *words, uint32_t capacity, uint32_t object) : words_(words), capacity_(capacity)
{
    if (!words_ || capacity_ < 2 + kReleaseWords) return;
    words_[0] = method(kSetObject, 1);
    words_[1] = object;
    length_ = 2;
}

bool CopyBatch::reserve(uint32_t words) const
{
    return length_ && words <= capacity_ - length_ - kReleaseWords;
}

G2DStatus CopyBatch::fill(CopyPixels target, uint32_t width, uint32_t height, uint32_t pixel)
{
    const uint64_t row_bytes = uint64_t(width) * sizeof(uint32_t);
    if (sealed_ || !width || !height || !pixels_fit(target, row_bytes, height))
        return G2D_INVALID;

    // Remap one row then double the initialized prefix with non-overlapping
    // CE copies. A strided rectangle takes logarithmic push-buffer space.
    const uint64_t rectangle_pixels = uint64_t(width) * height;
    const bool tight = row_bytes == target.pitch && rectangle_pixels <= 0xffffffffU;
    const uint32_t pixels = tight ? uint32_t(rectangle_pixels) : width;
    const uint32_t copies = tight || height == 1 ? 0 : 32U - __builtin_clz(height - 1);
    constexpr uint32_t fill_words = 11;
    if (!reserve(fill_words + copies * kCopyWords)) return G2D_BUSY;

    auto *next = words_ + length_;
    *next++ = method(kRemapConstant, 3);
    *next++ = pixel;
    *next++ = 0;
    *next++ = kRemapDwordConstantA;
    *next++ = method(kOffsetOutUpper, 2);
    *next++ = uint32_t(target.gpu_va >> 32);
    *next++ = uint32_t(target.gpu_va);
    // With remapping enabled LINE_LENGTH counts pixels, each four bytes.
    *next++ = method(kLineLength, 1);
    *next++ = pixels;
    *next++ = method(kLaunchDma, 1);
    *next = kFillPitch;
    length_ += fill_words;
    for (uint32_t filled = tight ? height : 1; filled < height;)
    {
        const uint32_t rows = filled < height - filled ? filled : height - filled;
        const uint64_t offset = uint64_t(filled) * target.pitch;
        append_blit(target, {target.gpu_va + offset, target.bytes - offset, target.pitch}, uint32_t(row_bytes), rows);
        filled += rows;
    }
    return G2D_OK;
}

G2DStatus CopyBatch::blit(CopyPixels source, CopyPixels target, uint32_t width, uint32_t height)
{
    const uint64_t row_bytes = uint64_t(width) * 4;
    if (sealed_ || !width || !height || !pixels_fit(source, row_bytes, height) ||
        !pixels_fit(target, row_bytes, height))
        return G2D_INVALID;
    const uint64_t src_end = source.gpu_va + uint64_t(height - 1) * source.pitch + row_bytes;
    const uint64_t dst_end = target.gpu_va + uint64_t(height - 1) * target.pitch + row_bytes;
    if (source.gpu_va < dst_end && target.gpu_va < src_end) return G2D_UNSUPPORTED;
    if (!reserve(kCopyWords)) return G2D_BUSY;
    append_blit(source, target, uint32_t(row_bytes), height);
    return G2D_OK;
}

void CopyBatch::append_blit(CopyPixels source, CopyPixels target, uint32_t row_bytes, uint32_t height)
{
    // OFFSET_IN_UPPER through LINE_COUNT are eight consecutive methods.
    auto *next = words_ + length_;
    *next++ = method(kOffsetInUpper, 8);
    *next++ = uint32_t(source.gpu_va >> 32);
    *next++ = uint32_t(source.gpu_va);
    *next++ = uint32_t(target.gpu_va >> 32);
    *next++ = uint32_t(target.gpu_va);
    *next++ = source.pitch;
    *next++ = target.pitch;
    *next++ = row_bytes;
    *next++ = height;
    *next++ = method(kLaunchDma, 1);
    *next = kCopyPitch;
    length_ += kCopyWords;
}

G2DStatus CopyBatch::finish(uint64_t semaphore, uint32_t value)
{
    if (sealed_ || empty() || (semaphore & 3) || semaphore < kCopySystemVa ||
        semaphore >= kCopyVideoVa || !value)
        return G2D_INVALID;
    auto *next = words_ + length_;
    *next++ = method(kSemaphoreUpper, 3);
    *next++ = uint32_t(semaphore >> 32);
    *next++ = uint32_t(semaphore);
    *next++ = value;
    *next++ = method(kLaunchDma, 1);
    *next = kReleaseAfterFlush;
    length_ += kReleaseWords;
    sealed_ = true;
    return G2D_OK;
}

uint32_t copy_page_table_bytes(uint64_t video_bytes, uint64_t scanout_bytes, CopyPageFormat format,
                              uint64_t transfer_bytes)
{
    if (!video_bytes || video_bytes > kCopyMaxVideoBytes || scanout_bytes > kMaxScanoutBytes ||
        transfer_bytes > kMaxCopyTransferBytes || ((video_bytes | scanout_bytes | transfer_bytes) & (kPage - 1)))
        return 0;
    const uint64_t covered = kCopyVideoVa - kCopySystemVa + video_bytes;
    return (upper_table_pages(format) + leaf_pages(covered) + leaf_pages(scanout_bytes) + leaf_pages(transfer_bytes)) *
           kPage;
}

bool build_copy_page_tables(uint64_t *tables, uint64_t physical, uint32_t bytes, CopyPages system, CopyPages video,
                            uint64_t system_va, CopyPages scanout, CopyPageFormat format,
                            const CopyPages *transfer, uint32_t transfer_count)
{
    const bool ver2 = format == CopyPageFormat::Ver2;
    const uint64_t video_limit = 1ULL << (ver2 ? 37 : 40);
    if (transfer_count > kMaxCopyTransferChunks || (transfer_count && !transfer)) return false;
    uint64_t transfer_bytes = 0;
    for (uint32_t i = 0; i < transfer_count; ++i)
    {
        const auto &pages = transfer[i];
        if (!pages.physical || !valid_pages(pages, kSystemLimit, kMaxCopyTransferBytes - transfer_bytes))
            return false;
        transfer_bytes += pages.bytes;
    }
    const uint32_t needed = copy_page_table_bytes(video.bytes, scanout.bytes, format, transfer_bytes);
    if ((system_va != kCopySystemVa && system_va != kGrSystemVa) || !tables || !physical || !system.physical ||
        !needed || bytes < needed || !valid_pages({physical, needed}, kSystemLimit, needed) ||
        !valid_pages(system, kSystemLimit, kCopyVideoVa - kCopySystemVa) ||
        !valid_pages(video, video_limit, kCopyMaxVideoBytes))
        return false;
    const CopyPages directory_pages{physical, needed};
    if (overlaps(directory_pages, system) || (scanout.bytes && system_va != kCopySystemVa))
        return false;
    if (scanout.bytes && (!valid_pages(scanout, video_limit, kMaxScanoutBytes) || overlaps(scanout, video)))
        return false;
    for (uint32_t i = 0; i < transfer_count; ++i)
    {
        if (overlaps(transfer[i], system) || overlaps(transfer[i], directory_pages)) return false;
        for (uint32_t j = 0; j < i; ++j)
            if (overlaps(transfer[i], transfer[j])) return false;
    }
    memset(tables, 0, needed);
    // VER2 starts at PDE3 (48:47), while VER3 adds PDE4 at bit 56.
    constexpr uint32_t shifts[] = {56, 47, 38, 29};
    const uint32_t upper = upper_table_pages(format);
    const uint32_t address_shift = ver2 ? 4 : 0;
    const uint64_t directory_flags = ver2 ? kVer2Directory : kVer3Directory;
    const uint64_t system_flags = ver2 ? kVer2SystemPage : kVer3SystemPage;
    const uint64_t video_flags = ver2 ? kVer2VideoPage : kVer3VideoPage;
    for (uint32_t level = 0; level < upper - 1; ++level)
    {
        const uint32_t index = (system_va >> shifts[level + (ver2 ? 1 : 0)]) & 511;
        tables[level * kPagesPerTable + index] =
            ((physical + uint64_t(level + 1) * kPage) >> address_shift) | directory_flags;
    }
    auto *directory = tables + (upper - 1) * kPagesPerTable;
    const uint32_t leaves = leaf_pages(kCopyVideoVa - kCopySystemVa + video.bytes);
    for (uint32_t i = 0; i < leaves; ++i)
        directory[i * 2 + 1] = ((physical + uint64_t(upper + i) * kPage) >> address_shift) | directory_flags;
    auto *leaf = tables + upper * kPagesPerTable;
    write_pages(leaf, system, system_flags, address_shift);
    write_pages(leaf + (kCopyVideoVa - kCopySystemVa) / kPage, video, video_flags, address_shift);
    uint32_t next_leaf = leaves;
    const auto map_extra = [&](uint64_t bytes, uint64_t offset) {
        const uint32_t count = leaf_pages(bytes);
        const uint32_t first = uint32_t(offset / kLeafSpan);
        for (uint32_t i = 0; i < count; ++i)
            directory[(first + i) * 2 + 1] =
                ((physical + uint64_t(upper + next_leaf + i) * kPage) >> address_shift) | directory_flags;
        auto *entries = leaf + uint64_t(next_leaf) * kPagesPerTable;
        next_leaf += count;
        return entries;
    };
    if (scanout.bytes)
        write_pages(map_extra(scanout.bytes, kScanoutOffset), scanout, video_flags, address_shift);
    if (transfer_count)
    {
        // COH_SYS pages are contiguous in the channel's address space even
        // when a CE readback is split across multiple DMA32 allocations.
        auto *entries = map_extra(transfer_bytes, kTransferOffset);
        for (uint32_t i = 0; i < transfer_count; ++i)
        {
            write_pages(entries, transfer[i], system_flags, address_shift);
            entries += transfer[i].bytes / kPage;
        }
    }
    return true;
}

bool encode_copy_fifo_entry(uint64_t push_address, uint32_t dwords, uint64_t &entry, uint64_t system_va)
{
    const uint64_t video_va = system_va + kChannelVideoOffset;
    if ((system_va != kCopySystemVa && system_va != kGrSystemVa) ||
        push_address < system_va || push_address >= video_va || (push_address & 3) ||
        !dwords || dwords > 0x1fffff || uint64_t(dwords) * 4 > video_va - push_address)
        return false;
    // C56F and CA6F MAIN entry, unconditional fetch, proceed. The push address is
    // 40-bit and its low word shares the fetch flags.
    entry = push_address | (uint64_t(dwords) << 42);
    return true;
}
} // namespace gpu::nvidia

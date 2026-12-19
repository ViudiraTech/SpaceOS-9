#pragma once

#include <graphics/accel2d.h>

#include "firmware.h"

namespace gpu::nvidia {
inline constexpr uint32_t kBlackwellCopyClass = 0xcab5;
inline constexpr uint32_t kBlackwellFifoClass = 0xca6f;
inline constexpr uint32_t kAmpereCopyClass = 0xc7b5;
inline constexpr uint32_t kAmpereFifoClass = 0xc56f;
inline constexpr uint32_t kTuringCopyClass = 0xc5b5;
inline constexpr uint32_t kTuringFifoClass = 0xc46f;

constexpr uint32_t copy_object_class(GspArchitecture architecture)
{
    if (architecture == GspArchitecture::Blackwell) return kBlackwellCopyClass;
    return architecture == GspArchitecture::Turing ? kTuringCopyClass : kAmpereCopyClass;
}

constexpr uint32_t fifo_object_class(GspArchitecture architecture)
{
    if (architecture == GspArchitecture::Blackwell) return kBlackwellFifoClass;
    return architecture == GspArchitecture::Turing ? kTuringFifoClass : kAmpereFifoClass;
}

inline constexpr uint32_t kSubmitDoorbell = 0xbb0090;
inline constexpr uint32_t kUserdPutOffset = 0x8c;
inline constexpr uint64_t kCopySystemVa = 0x1000000000ULL;
inline constexpr uint64_t kChannelVideoOffset = 0x100000;
inline constexpr uint64_t kCopyVideoVa = kCopySystemVa + kChannelVideoOffset;
// Leave a different PDE2 branch for the GSP-owned GR template addresses.
inline constexpr uint64_t kGrSystemVa = 0x5000000000ULL;
inline constexpr uint64_t kGrVideoVa = kGrSystemVa + kChannelVideoOffset;
inline constexpr uint64_t kCopyMaxVideoBytes = 256ULL << 20;
inline constexpr uint64_t kCopyScanoutVa = kCopySystemVa + (258ULL << 20);
inline constexpr uint64_t kMaxScanoutBytes = 64ULL << 20;
inline constexpr uint64_t kCopyTransferVa = kCopyScanoutVa + kMaxScanoutBytes;
inline constexpr uint64_t kMaxCopyTransferBytes = 32ULL << 20;
inline constexpr uint32_t kCopyTransferChunkBytes = 2U << 20;
inline constexpr uint32_t kMaxCopyTransferChunks = kMaxCopyTransferBytes / kCopyTransferChunkBytes;

struct CopyPixels
{
    uint64_t gpu_va, bytes;
    uint32_t pitch;
};

// One push buffer with a single CE release for the whole set of operations.
class CopyBatch
{
public:
    CopyBatch(uint32_t *words, uint32_t capacity, uint32_t object = kBlackwellCopyClass);

    G2DStatus fill(CopyPixels target, uint32_t width, uint32_t height, uint32_t pixel);
    G2DStatus blit(CopyPixels source, CopyPixels target, uint32_t width, uint32_t height);
    G2DStatus finish(uint64_t semaphore, uint32_t value);
    const uint32_t *words() const { return words_; }
    uint32_t length() const { return sealed_ ? length_ : 0; }
    bool empty() const { return length_ <= 2; }

private:
    bool reserve(uint32_t words) const;
    void append_blit(CopyPixels source, CopyPixels target, uint32_t row_bytes, uint32_t height);

    uint32_t *words_;
    uint32_t capacity_;
    uint32_t length_{};
    bool sealed_{};
};

struct CopyPages
{
    uint64_t physical, bytes;
};

enum class CopyPageFormat : uint8_t
{
    Ver2,
    Ver3
};

uint32_t copy_page_table_bytes(uint64_t video_bytes, uint64_t scanout_bytes = 0,
                               CopyPageFormat format = CopyPageFormat::Ver3, uint64_t transfer_bytes = 0);
bool build_copy_page_tables(uint64_t *tables, uint64_t physical, uint32_t bytes, CopyPages system, CopyPages video,
                            uint64_t system_va = kCopySystemVa, CopyPages scanout = {},
                            CopyPageFormat format = CopyPageFormat::Ver3,
                            const CopyPages *transfer = nullptr, uint32_t transfer_count = 0);
bool encode_copy_fifo_entry(uint64_t push_address, uint32_t dwords, uint64_t &entry,
                            uint64_t system_va = kCopySystemVa);
} // namespace gpu::nvidia

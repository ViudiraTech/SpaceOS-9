#include "vega10_sdma.h"

#include "vega10_regs.h"

namespace gpu::amd {
namespace {
using namespace vega10;
constexpr uint32_t kRingWords = kVegaSdmaRingBytes / 4, kRingLog2Words = 14;
static_assert(kRingWords == (1U << kRingLog2Words));
constexpr uint32_t kCopyLinear = 1, kFence = 5, kFill = 11, kNop = 0;
constexpr uint32_t kPointerMask = kRingWords - 1;
constexpr uint64_t kTimeout     = 150000000;

bool overlap(VegaVram a, VegaVram b)
{
    return a.address < b.address + b.bytes && b.address < a.address + a.bytes;
}
} // namespace

VegaStatus VegaSdma::available(const VegaIo &io, unsigned instance)
{
    if (instance >= 2) return {"sdma-instance", G2D_INVALID};
    const uint32_t base     = kSdmaBase[instance];
    const uint32_t queues[] = {kRingControl, kPageRingControl, kRlc0RingControl, kRlc1RingControl};
    for (const uint32_t reg : queues)
    {
        const uint32_t value = io.get(base + reg);
        if (value == __UINT32_MAX__) return {"sdma-registers", G2D_DEVICE_LOST, base + reg};
        if (value & kRingEnable) return {"sdma-existing-queue", G2D_BUSY, base + reg};
    }
    const uint32_t status = io.get(base + kSdmaStatus);
    if (status == __UINT32_MAX__) return {"sdma-registers", G2D_DEVICE_LOST, base + kSdmaStatus};
    if (!(status & 1U)) return {"sdma-engine-busy", G2D_BUSY, status};
    return {"sdma-available", G2D_OK, status};
}

VegaStatus VegaSdma::start(const VegaIo &io, unsigned instance, VegaVram ring, VegaVram fence, VegaVram pixels)
{
    if (published_ || !ring.valid(256) || ring.bytes != kVegaSdmaRingBytes || !fence.valid(4) || !pixels.valid(4) ||
        overlap(ring, fence) || overlap(ring, pixels) || overlap(fence, pixels))
        return {"sdma-memory", G2D_INVALID};
    const auto admission = available(io, instance);
    if (admission.status != G2D_OK) return admission;
    base_                   = kSdmaBase[instance];
    io_                     = io;
    ring_                   = ring;
    fence_                  = fence;
    pixels_                 = pixels;
    const uint32_t halt     = get(kSdmaHalt);
    const uint32_t control  = get(kSdmaControl);
    const uint32_t doorbell = get(kDoorbell);
    const uint32_t poll     = get(kRingPollControl);
    const uint32_t indirect = get(kIndirectControl);
    if (halt == __UINT32_MAX__ || control == __UINT32_MAX__ || doorbell == __UINT32_MAX__ || poll == __UINT32_MAX__ ||
        indirect == __UINT32_MAX__)
        return {"sdma-read-queue", G2D_DEVICE_LOST};
    set(kSdmaHalt, halt | kEngineHalt);
    if (io_.wait(base_ + kSdmaHalt, kEngineHalt, kEngineHalt, kTimeout) != G2D_OK)
        return {"sdma-halt", G2D_DEVICE_LOST};

    ring_.clear();
    fence_.words[0] = 0;
    io_.flush_writes();
    set(kRingControl, kRingLog2Words << 1); // VMID 0, little endian, MMIO RPTR and WPTR.
    set(kRingBase, uint32_t(ring_.address >> 8));
    set(kRingBaseHigh, uint32_t(ring_.address >> 40));
    set(kRingReadPtr, 0);
    set(kRingReadPtrHigh, 0);
    set(kMinorPtrUpdate, 1);
    set(kRingWritePtr, 0);
    set(kRingWritePtrHigh, 0);
    set(kMinorPtrUpdate, 0);
    set(kDoorbell, doorbell & ~kDoorbellEnable);
    set(kRingPollControl, poll & ~5U);
    set(kIndirectControl, indirect & ~1U);
    set(kSdmaControl, (control & ~1U) | kL1Enable);
    published_ = true;
    set(kRingControl, (kRingLog2Words << 1) | kRingEnable);
    set(kSdmaHalt, halt & ~kEngineHalt);
    if (get(kRingControl) != ((kRingLog2Words << 1) | kRingEnable) || (get(kSdmaHalt) & kEngineHalt))
        return {"sdma-start-ring", G2D_DEVICE_LOST, get(kRingControl)};
    active_ = true;
    return {"sdma-start-ring", G2D_OK};
}

void VegaSdma::put(uint32_t word)
{
    ring_.words[produced_++ & kPointerMask] = word;
}

void VegaSdma::put_address(uint64_t addr)
{
    put(uint32_t(addr));
    put(uint32_t(addr >> 32));
}

G2DStatus VegaSdma::submit(const VegaSdmaTransfer *transfers, uint32_t count)
{
    if (!active_) return G2D_DEVICE_LOST;
    if (accepted_) return G2D_BUSY;
    if (!transfers || !count || count > (kRingWords - 16) / 5) return G2D_INVALID;
    uint32_t words = 4; // One retirement fence after the entire batch.
    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &transfer = transfers[i];
        if (transfer.bytes > kVegaSdmaMaxBytes || ((transfer.target | transfer.bytes) & 3) ||
            !pixels_.contains(transfer.target, transfer.bytes))
            return G2D_INVALID;
        if (transfer.kind == VegaSdmaTransfer::Kind::Copy)
        {
            if ((transfer.source & 3) || !pixels_.contains(transfer.source, transfer.bytes) ||
                (transfer.source < transfer.target + transfer.bytes &&
                 transfer.target < transfer.source + transfer.bytes))
                return G2D_INVALID;
            words += 7;
        }
        else if (transfer.kind == VegaSdmaTransfer::Kind::Fill)
            words += 5;
        else
            return G2D_INVALID;
    }
    if (words > kRingWords - 8) return G2D_UNSUPPORTED;
    const uint32_t status = get(kSdmaStatus);
    if (status == __UINT32_MAX__ || get(kRingControl) != ((kRingLog2Words << 1) | kRingEnable)) return G2D_DEVICE_LOST;

    for (uint32_t i = 0; i < count; ++i)
    {
        const auto &transfer = transfers[i];
        if (transfer.kind == VegaSdmaTransfer::Kind::Copy)
        {
            put(kCopyLinear);
            put(transfer.bytes - 1);
            put(0); // Both source and destination use little-endian byte order.
            put_address(transfer.source);
            put_address(transfer.target);
        }
        else
        {
            put(kFill);
            put_address(transfer.target);
            put(transfer.color);
            put(transfer.bytes - 1);
        }
    }
    if (++sequence_ == 0) ++sequence_;
    put(kFence);
    put_address(fence_.address);
    put(sequence_);
    while (produced_ & 7)
        put(kNop); // SDMA4 has a 32-byte submission alignment.
    io_.flush_writes();
    const uint64_t pointer = produced_ * 4;
    accepted_              = true;
    set(kRingWritePtr, uint32_t(pointer));
    set(kRingWritePtrHigh, uint32_t(pointer >> 32));
    return G2D_PENDING;
}

G2DStatus VegaSdma::wait()
{
    if (!accepted_) return G2D_INVALID;
    const uint64_t start = io_.now_ns();
    do
    {
        io_.invalidate_reads();
        const uint32_t status = get(kSdmaStatus);
        if (status == __UINT32_MAX__) return G2D_DEVICE_LOST;
        if (fence_.words[0] == sequence_ && (status & kIdleAndEmpty) == kIdleAndEmpty)
        {
            accepted_ = false;
            return G2D_OK;
        }
        io_.sleep_ns(1000000);
    } while (io_.now_ns() - start < kTimeout);
    return G2D_TIMED_OUT;
}

VegaStatus VegaSdma::park()
{
    if (!active_) return {"sdma-park-ring", G2D_DEVICE_LOST};
    if (accepted_)
    {
        const G2DStatus retired = wait();
        if (retired != G2D_OK) return {"sdma-park-ring", retired};
    }
    const uint32_t halt   = get(kSdmaHalt);
    const uint32_t status = get(kSdmaStatus);
    if (halt == __UINT32_MAX__ || status == __UINT32_MAX__ ||
        get(kRingControl) != ((kRingLog2Words << 1) | kRingEnable))
        return {"sdma-park-ring", G2D_DEVICE_LOST};
    if ((status & kIdleAndEmpty) != kIdleAndEmpty) return {"sdma-park-ring", G2D_BUSY, status};
    set(kRingControl, kRingLog2Words << 1);
    set(kSdmaHalt, halt | kEngineHalt);
    if (get(kRingControl) & kRingEnable || !(get(kSdmaHalt) & kEngineHalt)) return {"sdma-park-ring", G2D_DEVICE_LOST};
    active_ = false;
    return {"sdma-park-ring", G2D_OK};
}
} // namespace gpu::amd

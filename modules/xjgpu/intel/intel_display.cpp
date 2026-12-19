#include "intel_display.h"

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern void      write_serial_fmt(const char *, ...);

namespace gpu {
namespace {
// Intel HSW PRM vol. 2c pp. 478, 481, 514-515, 579, 629, 637, 717-729;
// vol. 11a, Primary Plane. These are hardware facts, not i915 implementation.
constexpr uint32_t kEnable = 1U << 31, kWellState = 1U << 30;
constexpr uint32_t kPrimary = 0x70180, kStride = 0x70188, kOffset = 0x701a4, kLive = 0x701ac;
constexpr uint32_t kSurface = 0x7019c, kFlipTimeoutNs = 100000000, kFlipPollNs = 100000;
constexpr uint32_t kSource = 0x6001c, kPower = 0x45400;
constexpr uint32_t kCursor = 0x70080, kSprite = 0x70280, kPipeStride = 0x1000;
constexpr uint32_t kFbc = 0x43208, kIps = 0x43408, kPsr = 0x64800, kPsrState = 0x64840;
constexpr uint32_t kScanoutTailPages = 136, kScanoutAlignment = 256 * 1024;
} // namespace

void HaswellBootDisplay::remember(uint32_t offset, uint32_t value, uint32_t mask)
{
    registers_[register_count_++] = {offset, value & mask, mask};
}

G2DStatus HaswellBootDisplay::configure(const GpuPciDevice &pci, const IntelRegisterIo &io, volatile uint32_t *table,
                                        uint32_t table_bytes, uint32_t private_first, uint32_t private_pages,
                                        IntelGgtt &arena,
                                        const G2DSurfaceDesc &desc, uint64_t aperture_physical, bool owned_render)
{
    if (configured()) return G2D_BUSY;
    const auto &bar = pci.bars[2];
    if (!io.read || !table || (uintptr_t(table) & 3) || !table_bytes || (table_bytes & 3) || !bar.memory ||
        !bar.address || !bar.bytes || aperture_physical < bar.address || aperture_physical - bar.address >= bar.bytes ||
        !desc.width || !desc.height || desc.width > 8176 || desc.height > 4096 ||
        desc.stride_bytes < uint64_t(desc.width) * 4 || desc.stride_bytes > 32767 || (desc.stride_bytes & 63) ||
        desc.alpha_mode != G2D_ALPHA_STRAIGHT || (desc.format != G2D_RGBA8888 && desc.format != G2D_BGRA8888))
        return G2D_UNSUPPORTED;
    const uint64_t address = aperture_physical - bar.address, bytes = desc.stride_bytes * desc.height;
    if ((address & 4095) || bytes > 32U * 1024 * 1024 || bytes > bar.bytes - address ||
        address >= uint64_t(table_bytes / 4) * 4096 || bytes > uint64_t(table_bytes / 4) * 4096 - address)
        return G2D_UNSUPPORTED;
    const uint32_t first = uint32_t(address / 4096), pages = uint32_t((bytes + 4095) / 4096);
    if (first < uint64_t(private_first) + private_pages && private_first < uint64_t(first) + pages)
        return G2D_UNSUPPORTED; // Never reinterpret a private render/guard page as scanout.

    const auto     read        = [&](uint32_t offset) { return io.read(io.context, offset); };
    const uint32_t power       = read(kPower);
    const uint32_t last_pipe   = power & kWellState ? 2 * kPipeStride : 0;
    uint32_t       pipe_offset = 0, control = 0;
    // Pipe A's plane registers are always accessible. Observe B/C only in the
    // powered well, and keep the well state first in later validation.
    register_count_ = 0;
    remember(kPower, power, kWellState);
    for (uint32_t offset = 0; offset <= last_pipe; offset += kPipeStride)
    {
        if (offset && !(read(kPower) & kWellState)) return G2D_UNSUPPORTED;
        const uint32_t primary = read(kPrimary + offset), cursor = read(kCursor + offset);
        const uint32_t sprite = read(kSprite + offset);
        if ((cursor & 0x3f) || (sprite & kEnable)) return G2D_UNSUPPORTED;
        if (primary & kEnable)
        {
            if (control) return G2D_UNSUPPORTED;
            control     = primary;
            pipe_offset = offset;
        }
        remember(kPrimary + offset, primary);
        remember(kCursor + offset, cursor);
        remember(kSprite + offset, sprite);
    }
    const uint32_t format = (control >> 26) & 15, size = (desc.width - 1) << 16 | (desc.height - 1);
    if (!control || (pipe_offset && !(read(kPower) & kWellState)) ||
        (control & ((1U << 15) | (1U << 10) | (1U << 9))) ||
        format != (desc.format == G2D_BGRA8888 ? 6U : 14U) || read(kStride + pipe_offset) != desc.stride_bytes ||
        read(kOffset + pipe_offset) || read(kLive + pipe_offset) != address || read(kSource + pipe_offset) != size ||
        (read(kFbc) & kEnable) || (read(kIps) & kEnable) || (read(kPsr) & kEnable) || (read(kPsrState) & (7U << 29)) ||
        bool(read(0x203c) & 1) != owned_render)
        return G2D_UNSUPPORTED;
    remember(kStride + pipe_offset, uint32_t(desc.stride_bytes));
    remember(kOffset + pipe_offset, 0);
    remember(kSource + pipe_offset, size);
    remember(kFbc, 0, kEnable);
    remember(kIps, 0, kEnable);
    remember(kPsr, 0, kEnable);
    remember(kPsrState, 0, 7U << 29);

    auto *entries = static_cast<uint32_t *>(malloc(uint64_t(pages) * 4));
    if (!entries) return G2D_NO_MEMORY;
    for (uint32_t i = 0; i < pages; ++i)
    {
        entries[i] = table[first + i];
        if (!(entries[i] & 1))
        {
            free(entries);
            return G2D_UNSUPPORTED;
        }
    }
    IntelGttAllocation *scanout_allocations[2]{};
    const uint64_t     scanout_bytes = bytes + uint64_t(kScanoutTailPages) * 4096;
    if (scanout_bytes > ~uint32_t(0))
    {
        free(entries);
        return G2D_UNSUPPORTED;
    }
    G2DStatus allocation_status = arena.allocate_aligned(uint32_t(scanout_bytes), kScanoutAlignment,
                                                          &scanout_allocations[0]);
    if (allocation_status == G2D_OK)
        allocation_status = arena.allocate_aligned(uint32_t(scanout_bytes), kScanoutAlignment,
                                                   &scanout_allocations[1]);
    if (allocation_status != G2D_OK)
    {
        for (auto *allocation : scanout_allocations)
        {
            const G2DStatus release_status = arena.release(allocation);
            if (release_status != G2D_OK) allocation_status = release_status;
        }
        free(entries);
        return allocation_status;
    }
    io_                    = io;
    table_                 = table;
    entries_               = entries;
    arena_                 = &arena;
    scanout_allocations_[0] = scanout_allocations[0];
    scanout_allocations_[1] = scanout_allocations[1];
    first_                 = first;
    pages_                 = pages;
    pipe_offset_           = pipe_offset;
    target_                = {address, bytes, desc.width, desc.height, uint32_t(desc.stride_bytes), desc.format};
    for (uint32_t i = 0; i < 2; ++i)
        scanouts_[i] = {scanout_allocations_[i]->address, bytes, desc.width, desc.height,
                        uint32_t(desc.stride_bytes), desc.format};
    front_ = ~uint32_t(0);
    flip_uncertain_ = false;
    scanout_initialized_[0] = scanout_initialized_[1] = false;
    // Recheck after allocation/snapshotting; no device writes were made on rejection.
    const G2DStatus result = validate();
    if (result != G2D_OK)
    {
        G2DStatus release_status = arena.release(scanout_allocations_[0]);
        if (release_status == G2D_OK) scanout_allocations_[0] = nullptr;
        else return release_status;
        release_status = arena.release(scanout_allocations_[1]);
        if (release_status == G2D_OK) scanout_allocations_[1] = nullptr;
        else return release_status;
        close_after_stop();
    }
    else write_serial_fmt("gpu haswell display: selected firmware pipe=%c\n", 'A' + int(pipe_offset / kPipeStride));
    return result;
}

G2DStatus HaswellBootDisplay::validate_static() const
{
    if (!configured()) return G2D_UNSUPPORTED;
    for (uint32_t i = 0; i < register_count_; ++i)
    {
        const auto &reg = registers_[i];
        if ((io_.read(io_.context, reg.offset) & reg.mask) != reg.value) return G2D_DEVICE_LOST;
    }
    for (uint32_t i = 0; i < pages_; ++i)
        if (table_[first_ + i] != entries_[i]) return G2D_DEVICE_LOST;
    return G2D_OK;
}

G2DStatus HaswellBootDisplay::validate() const
{
    const G2DStatus result = validate_static();
    if (result != G2D_OK || flip_uncertain_) return result == G2D_OK ? G2D_DEVICE_LOST : result;
    const uint64_t expected = front_ < 2 ? scanouts_[front_].address : target_.address;
    return io_.read(io_.context, kLive + pipe_offset_) == expected ? G2D_OK : G2D_DEVICE_LOST;
}

G2DStatus HaswellBootDisplay::flip_and_wait(uint32_t address)
{
    if (pipe_offset_ && !(io_.read(io_.context, kPower) & kWellState)) return G2D_DEVICE_LOST;
    flip_uncertain_ = true;
    io_.write(io_.context, kSurface + pipe_offset_, address);
    const uint64_t start = io_.now(io_.context);
    for (;;)
    {
        // A power loss after arming leaves the new live address unknown.
        // Preserve both scanout slots until restoration can be confirmed.
        if (pipe_offset_ && !(io_.read(io_.context, kPower) & kWellState)) return G2D_DEVICE_LOST;
        if (io_.read(io_.context, kLive + pipe_offset_) == address) return G2D_OK;
        const uint64_t now = io_.now(io_.context);
        if (now < start || now - start >= kFlipTimeoutNs) return G2D_TIMED_OUT;
        io_.sleep(io_.context, kFlipPollNs);
    }
}

G2DStatus HaswellBootDisplay::flip_to_scanout(uint32_t index)
{
    if (index >= 2 || !configured()) return G2D_INVALID;
    G2DStatus result = validate();
    if (result != G2D_OK || front_ == index) return result;
    result = flip_and_wait(uint32_t(scanouts_[index].address));
    if (result != G2D_OK) return result;
    front_ = index;
    flip_uncertain_ = false;
    return validate();
}

G2DStatus HaswellBootDisplay::restore_firmware()
{
    G2DStatus result = validate_static();
    if (result != G2D_OK) return result;
    if (front_ == ~uint32_t(0) && !flip_uncertain_) return validate();
    // Keep the private scanout pinned until the restored address and the
    // display snapshot both survive a post-flip check. A failed check remains
    // retryable by stop().
    result = flip_and_wait(uint32_t(target_.address));
    if (result != G2D_OK) return result;
    result = validate_static();
    if (result != G2D_OK || io_.read(io_.context, kLive + pipe_offset_) != target_.address)
        return result == G2D_OK ? G2D_DEVICE_LOST : result;
    front_          = ~uint32_t(0);
    flip_uncertain_ = false;
    return G2D_OK;
}

void HaswellBootDisplay::close_after_stop()
{
    free(entries_);
    entries_ = nullptr;
    table_   = nullptr;
    target_  = {};
    scanouts_[0] = scanouts_[1] = {};
    scanout_allocations_[0] = scanout_allocations_[1] = nullptr;
    arena_   = nullptr;
    front_   = ~uint32_t(0);
    flip_uncertain_ = false;
    scanout_initialized_[0] = scanout_initialized_[1] = false;
    first_ = pages_ = register_count_ = pipe_offset_ = 0;
}
} // namespace gpu

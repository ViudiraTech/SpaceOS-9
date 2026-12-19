#include "intel_skylake_cursor.h"

extern "C" void *memset(void *, int, __SIZE_TYPE__);
extern void write_serial_fmt(const char *, ...);

namespace gpu {
namespace {
// Original implementation from SKL PRM Vol. 2a pp. 380-389, Vol. 2c
// pp. 539, 555-558, 608-612, Vol. 12 pp. 164-168, 192-196.
constexpr uint32_t kControl = 0x70080, kBase = 0x70084, kPosition = 0x70088, kFbc = 0x700a0;
constexpr uint32_t kLive = 0x700ac, kFrame = 0x70040, kBuffer = 0x7017c, kWatermark = 0x70140;
constexpr uint32_t kTransition = 0x70168, kArgb64 = 0x27, kAddressMask = 0xfffff000U;
constexpr uint32_t kControlMask = (1U << 26) | (1U << 24) | (1U << 23) | (3U << 14) | (15U << 8) | 63U;
constexpr uint32_t kBufferMask = 0x03ff03ff, kWatermarkMask = 0x8007c3ff;
constexpr uint64_t kTimeout = 100000000ULL;

uint32_t position(int32_t x, int32_t y)
{
    const uint32_t ax = uint32_t(x < 0 ? -int64_t(x) : x), ay = uint32_t(y < 0 ? -int64_t(y) : y);
    return ax | (x < 0 ? 1U << 15 : 0) | ay << 16 | (y < 0 ? 1U << 31 : 0);
}
} // namespace

bool SkylakeCursor::powered() const
{
    return (io_.read(io_.context, 0x45400) & (1U << 28)) && !(io_.read(io_.context, 0x45504) & 3U);
}

G2DStatus SkylakeCursor::configure(const IntelRegisterIo &io, IntelGgtt &arena, uint32_t width, uint32_t height)
{
    if (configured() || allocation_) return G2D_BUSY;
    if (!io.read || !io.write || !io.now || !io.sleep || width < 64 || !height) return G2D_UNSUPPORTED;
    io_ = io;
    if (!powered()) return G2D_UNSUPPORTED;
    const auto     read = [&](uint32_t offset) { return io_.read(io_.context, offset); };
    // The parent admits a single linear, unscaled, 32-bpp primary on pipe A.
    // Reuse its working level-0 watermark as a conservative upper bound: the
    // cursor has the same byte/pixel and pixel clock, but fewer bytes per line.
    // Disable higher cursor levels, so enabling this plane cannot enable a new
    // package low-power state. Never shrink or change another plane's buffer.
    const uint32_t primary = read(0x7027c) & kBufferMask, wm = read(0x70240) & kWatermarkMask;
    const uint32_t first = primary & 1023U, last = (primary >> 16) & 1023U;
    const uint32_t blocks = wm & 1023U, count = blocks + 2 > 32 ? blocks + 2 : 32;
    saved_control_  = read(kControl);
    saved_base_     = read(kBase) & kAddressMask;
    saved_position_ = read(kPosition);
    saved_fbc_      = read(kFbc);
    saved_buffer_   = read(kBuffer);
    write_serial_fmt("gpu skylake cursor: admission primary_ddb=%x primary_wm0=%x control=%x fbc=%x\n",
                     primary, wm, saved_control_, saved_fbc_);
    if ((saved_control_ & kControlMask) || (saved_fbc_ & 0x800000ffU) || !(wm & (1U << 31)) || !blocks ||
        first > last || last >= 892 || count > 892 || (read(0x70380) & (1U << 31)))
        return G2D_UNSUPPORTED;
    uint32_t begin = 892 - count;
    if (begin <= last && first <= begin + count - 1)
    {
        if (first < count) return G2D_UNSUPPORTED;
        begin = first - count;
    }
    buffer_    = (begin + count - 1) << 16 | begin;
    watermark_ = (1U << 31) | blocks;
    write_serial_fmt("gpu skylake cursor: isolated ddb=%x wm0=%x\n", buffer_, watermark_);
    for (uint32_t i = 0; i < 8; ++i)
        saved_wm_[i] = read(kWatermark + i * 4);
    saved_wm_[8] = read(kTransition);
    // CUR_BASE workaround: 64-KiB aligned GGTT address and at least two PTEs
    // after each 16-KiB image. Separate slots satisfy the tail requirement; the
    // last slot has two additional mapped pages too. Never overwrite a slot.
    const auto result = arena.allocate_aligned(kSlots * kSlotBytes + 8192, kSlotBytes, &allocation_);
    if (result != G2D_OK) return result;
    memset(allocation_->memory.data, 0, allocation_->memory.bytes);
    screen_width_  = width;
    screen_height_ = height;
    io_.write(io_.context, kBuffer, buffer_);
    io_.write(io_.context, kWatermark, watermark_);
    for (uint32_t i = 1; i < 8; ++i)
        io_.write(io_.context, kWatermark + i * 4, 0);
    io_.write(io_.context, kTransition, 0);
    // Cursor is disabled, so these double-buffered values update immediately.
    __atomic_store_n(&state_, 1U, __ATOMIC_RELEASE);
    __atomic_add_fetch(&epoch_, 1ULL, __ATOMIC_ACQ_REL);
    __atomic_store_n(&closing_, false, __ATOMIC_RELEASE);
    return validate();
}

bool SkylakeCursor::enter()
{
    const uint64_t epoch = __atomic_load_n(&epoch_, __ATOMIC_ACQUIRE);
    if (!available()) return false;
    __atomic_add_fetch(&updaters_, 1U, __ATOMIC_ACQ_REL);
    if (__atomic_load_n(&closing_, __ATOMIC_ACQUIRE) || epoch != __atomic_load_n(&epoch_, __ATOMIC_ACQUIRE))
    {
        leave();
        return false;
    }
    return true;
}

void SkylakeCursor::leave()
{
    __atomic_sub_fetch(&updaters_, 1U, __ATOMIC_RELEASE);
}

bool SkylakeCursor::owned_base(uint32_t value) const
{
    value &= kAddressMask;
    return value == saved_base_ ||
           (allocation_ && value >= allocation_->address &&
            value < allocation_->address + uint64_t(kSlots) * kSlotBytes && !(value & (kSlotBytes - 1)));
}

G2DStatus SkylakeCursor::validate_owned() const
{
    if (!powered()) return G2D_DEVICE_LOST;
    const uint32_t control = io_.read(io_.context, kControl) & kControlMask;
    // CUR_BASE arms control/position together. Readers may observe either end
    // of our enable/disable transaction, but never accept a foreign format.
    if ((control != 0 && control != kArgb64) || !owned_base(io_.read(io_.context, kBase)) ||
        (io_.read(io_.context, kFbc) & 0x800000ffU) || (io_.read(io_.context, kBuffer) & kBufferMask) != buffer_ ||
        (io_.read(io_.context, kWatermark) & kWatermarkMask) != watermark_ ||
        (io_.read(io_.context, 0x70380) & (1U << 31)))
        return G2D_DEVICE_LOST;
    for (uint32_t i = 1; i < 8; ++i)
        if (io_.read(io_.context, kWatermark + i * 4) & (1U << 31)) return G2D_DEVICE_LOST;
    if (io_.read(io_.context, kTransition) & (1U << 31)) return G2D_DEVICE_LOST;
    return G2D_OK;
}

G2DStatus SkylakeCursor::validate() const
{
    const uint32_t state = __atomic_load_n(&state_, __ATOMIC_ACQUIRE);
    if (state == 1) return validate_owned();
    if (state == 2 &&
        (!powered() || (io_.read(io_.context, kControl) & kControlMask) != (saved_control_ & kControlMask)))
        return G2D_DEVICE_LOST;
    return G2D_OK;
}

G2DStatus SkylakeCursor::update(const uint32_t *rgba, uint32_t width, uint32_t height, int32_t x, int32_t y,
                                bool visible)
{
    if (!rgba || !width || !height || width > 64 || height > 64 || x < -63 || y < -63 || x > 8191 || y > 4095)
        return G2D_UNSUPPORTED;
    if (!enter()) return G2D_BUSY;
    G2DStatus result = validate_owned();
    if (result != G2D_OK)
    {
        leave();
        return result;
    }
    uint32_t slot = 0;
    // Pixel alpha is binary in the three product cursors. Restrict admission to
    // those exact pixels: legacy /256 partial-alpha blending is not ARGB /255.
    for (uint32_t i = 0; i < width * height; ++i)
        if ((rgba[i] >> 24) != 0 && (rgba[i] >> 24) != 255)
        {
            leave();
            return G2D_UNSUPPORTED;
        }
    for (; slot < used_; ++slot)
    {
        const auto *image = reinterpret_cast<const uint32_t *>(static_cast<const uint8_t *>(allocation_->memory.data) +
                                                               slot * kSlotBytes);
        bool        equal = true;
        for (uint32_t cy = 0; cy < 64 && equal; ++cy)
            for (uint32_t cx = 0; cx < 64; ++cx)
            {
                uint32_t p = cy < height && cx < width ? rgba[cy * width + cx] : 0;
                p          = p >> 24 ? (p & 0xff00ff00U) | (p & 255U) << 16 | (p >> 16 & 255U) : 0;
                if (image[cy * 64 + cx] != p)
                {
                    equal = false;
                    break;
                }
            }
        if (equal) break;
    }
    if (slot == used_)
    {
        if (used_ == kSlots)
        {
            leave();
            return G2D_UNSUPPORTED;
        }
        auto *image =
            reinterpret_cast<uint32_t *>(static_cast<uint8_t *>(allocation_->memory.data) + slot * kSlotBytes);
        for (uint32_t cy = 0; cy < 64; ++cy)
            for (uint32_t cx = 0; cx < 64; ++cx)
            {
                uint32_t p          = cy < height && cx < width ? rgba[cy * width + cx] : 0;
                image[cy * 64 + cx] = p >> 24 ? (p & 0xff00ff00U) | (p & 255U) << 16 | (p >> 16 & 255U) : 0;
            }
        for (uint32_t i = 0; i < kPixels * 4; i += 64)
            __asm__ volatile("clflush (%0)" : : "r"(reinterpret_cast<const uint8_t *>(image) + i) : "memory");
        __asm__ volatile("mfence" : : : "memory");
        ++used_;
    }
    visible = visible && int64_t(x) + width > 0 && int64_t(y) + height > 0 && x < int64_t(screen_width_) &&
              y < int64_t(screen_height_);
    if (current_ != slot || x_ != x || y_ != y || visible_ != visible)
    {
        if (visible_ != visible) io_.write(io_.context, kControl, visible ? kArgb64 : 0);
        io_.write(io_.context, kPosition, position(x, y));
        io_.write(io_.context, kBase, uint32_t(allocation_->address + uint64_t(slot) * kSlotBytes));
        (void)io_.read(io_.context, kControl); // Posted MMIO write drain; no wait for the primary plane.
        current_   = slot;
        x_         = x;
        y_         = y;
        visible_   = visible;
        published_ = true;
    }
    leave();
    return G2D_OK;
}

G2DStatus SkylakeCursor::stop()
{
    if (__atomic_exchange_n(&stopping_, true, __ATOMIC_ACQ_REL)) return G2D_BUSY;
    __atomic_store_n(&closing_, true, __ATOMIC_RELEASE);
    __atomic_add_fetch(&epoch_, 1ULL, __ATOMIC_ACQ_REL);
    const uint64_t began  = io_.now ? io_.now(io_.context) : 0;
    G2DStatus      result = G2D_OK;
    while (__atomic_load_n(&updaters_, __ATOMIC_ACQUIRE))
    {
        const uint64_t now = io_.now(io_.context);
        if (now < began || now - began >= kTimeout)
        {
            result = G2D_TIMED_OUT;
            break;
        }
        io_.sleep(io_.context, 100000);
    }
    if (result == G2D_OK && __atomic_load_n(&state_, __ATOMIC_ACQUIRE) == 1)
    {
        result = validate_owned();
        if (result == G2D_OK)
        {
            const uint32_t frame = io_.read(io_.context, kFrame);
            io_.write(io_.context, kControl, saved_control_ & kControlMask);
            io_.write(io_.context, kPosition, saved_position_);
            io_.write(io_.context, kBase, saved_base_);
            // Two new vblanks plus SURFLIVE prove that no old image can still
            // be fetched. A stopped pipe/timeout is not proof of retirement.
            while (published_ && ((io_.read(io_.context, kLive) & kAddressMask) != saved_base_ ||
                                  uint32_t(io_.read(io_.context, kFrame) - frame) < 2))
            {
                const uint64_t now = io_.now(io_.context);
                if (!powered())
                {
                    result = G2D_DEVICE_LOST;
                    break;
                }
                if (now < began || now - began >= kTimeout)
                {
                    result = G2D_TIMED_OUT;
                    break;
                }
                io_.sleep(io_.context, 100000);
            }
            if (result == G2D_OK)
            {
                io_.write(io_.context, kBuffer, saved_buffer_);
                for (uint32_t i = 0; i < 8; ++i)
                    io_.write(io_.context, kWatermark + i * 4, saved_wm_[i]);
                io_.write(io_.context, kTransition, saved_wm_[8]);
                io_.write(io_.context, kFbc, saved_fbc_);
                io_.write(io_.context, kBase, saved_base_);
                __atomic_store_n(&state_, 2U, __ATOMIC_RELEASE);
                result = validate();
            }
        }
    }
    __atomic_store_n(&stopping_, false, __ATOMIC_RELEASE);
    return result;
}

void SkylakeCursor::close_after_stop()
{
    // Called only after stop() and arena.close_after_stop() both succeeded.
    allocation_ = nullptr;
    used_       = 0;
    current_    = ~0U;
    visible_ = published_ = false;
    __atomic_store_n(&state_, 0U, __ATOMIC_RELEASE);
}
} // namespace gpu

#include "intel_skylake_display.h"

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern void write_serial_fmt(const char *, ...);

namespace gpu {
namespace {
// SKL PRM Vol. 2c, pp. 559-607, 640-642, 690-693 and 861-870.
// Gen9 format, pitch units, alpha, rotation and SRD addresses differ from HSW.
// All observations are read-only and gated on the documented PG1/PG2 state.
constexpr uint32_t kEnable = 1U << 31, kPg1 = 1U << 28, kPg2 = 1U << 30;
constexpr uint32_t kPrimary = 0x70180, kStride = 0x70188, kOffset = 0x701a4, kLive = 0x701ac;
constexpr uint32_t kSurface = 0x7019c, kFlipTimeoutNs = 100000000, kFlipPollNs = 100000;
constexpr uint32_t kPosition = 0x7018c, kSize = 0x70190;
constexpr uint32_t kSource = 0x6001c, kPower = 0x45400;
constexpr uint32_t kFbc = 0x43208, kPsr = 0x6f800, kPsrState = 0x6f840, kDcState = 0x45504;
constexpr uint32_t kPsr2 = 0x6f900, kPsr2State = 0x6f940, kPsr2StateMask = 15U << 28;
// KBL PRM Vol. 2c part 2 and Vol. 12: pipe registers have a 4 KiB step;
// scalers have a 2 KiB step. Pipe C implements only the first scaler.
constexpr uint32_t kPipeStep = 0x1000, kPipeC = 2 * kPipeStep, kFrame = 0x70040;
constexpr uint32_t kFirstScaler = 0x68180, kScalerStep = 0x800;
constexpr uint32_t kScalerWindowPosition = 0x10, kScalerWindowSize = 0x0c;
// KBL PRM Vol. 12, Pipe Scaler and Transcoder. The separate eDP
// transcoder takes its input from a pipe selected in its DDI control.
constexpr uint32_t kTransA = 0x60000, kTransEdp = 0x6f000;
constexpr uint32_t kTransDdi = 0x400, kTransVertical = 0x0c;
constexpr uint32_t kCursor = 0x70080, kSecondPlane = 0x70280, kThirdPlane = 0x70380;
constexpr uint32_t kScanoutTailPages = 136, kScanoutAlignment = 256 * 1024;
// PLANE_SURFLIVE[31:12] is the address; low bits are reserved (PRM Vol. 2c p. 606).
// Read-only observations must not treat unspecified reserved values as address bits.
constexpr uint32_t kLiveAddressMask = 0xfffff000U;

G2DStatus reject_display(const char *reason, uint32_t offset, uint64_t value, uint64_t expected)
{
    write_serial_fmt("gpu skylake display: rejected reason=%s reg=%x value=%llx expected=%llx\n",
                     reason, offset, value, expected);
    return G2D_UNSUPPORTED;
}

bool secondary_pipe_powered(const IntelRegisterIo &io)
{
    return (io.read(io.context, kPower) & (kPg1 | kPg2)) == (kPg1 | kPg2) &&
           !(io.read(io.context, kDcState) & 3U);
}

G2DStatus wait_for_scanout(const IntelRegisterIo &io, uint32_t pipe_offset, uint32_t address,
                          bool require_vblank = false)
{
    const auto read = [&](uint32_t offset) { return io.read(io.context, offset); };
    if (require_vblank && !secondary_pipe_powered(io)) return G2D_DEVICE_LOST;
    const uint32_t frame = require_vblank ? read(kFrame + pipe_offset) : 0;
    const uint64_t start = io.now(io.context);
    for (;;)
    {
        if (pipe_offset && !secondary_pipe_powered(io)) return G2D_DEVICE_LOST;
        if ((read(kLive + pipe_offset) & kLiveAddressMask) == address &&
            (!require_vblank || read(kFrame + pipe_offset) != frame))
            return G2D_OK;
        const uint64_t now = io.now(io.context);
        if (now < start || now - start >= kFlipTimeoutNs) return G2D_TIMED_OUT;
        io.sleep(io.context, kFlipPollNs);
    }
}
} // namespace

void log_gen95_boot_display(const IntelRegisterIo &io)
{
    const auto read = [&](uint32_t offset) { return io.read(io.context, offset); };
    const uint32_t power = read(kPower), dc = read(kDcState);
    const bool accessible = power != ~0U && (power & kPg1) && !(dc & 3U);
    write_serial_fmt("gpu intel gen9.5: firmware display power=%08x dc=%08x accessible=%u\n",
                     power, dc, unsigned(accessible));
    if (!accessible) return;
    write_serial_fmt("gpu intel gen9.5: firmware display psr=%08x psr_status=%08x psr2=%08x psr2_status=%08x\n",
                     read(kPsr), read(kPsrState), read(kPsr2), read(kPsr2State));

    const auto log_transcoder = [&](const char *name, uint32_t base) {
        const uint32_t ddi = read(base + kTransDdi);
        if (!(ddi & kEnable))
        {
            write_serial_fmt("gpu intel gen9.5: firmware transcoder=%s ddi=%08x\n", name, ddi);
            return;
        }
        const uint32_t htotal = read(base), vtotal = read(base + kTransVertical);
        write_serial_fmt("gpu intel gen9.5: firmware transcoder=%s ddi=%08x mode=%u port=%u edp_input=%u "
                         "active=%ux%u htotal=%08x vtotal=%08x\n",
                         name, ddi, (ddi >> 24) & 7, (ddi >> 28) & 7, (ddi >> 12) & 7,
                         (htotal & 0xffffU) + 1, (vtotal & 0xffffU) + 1, htotal, vtotal);
    };
    log_transcoder("eDP", kTransEdp);
    const uint32_t pipes = power & kPg2 ? 3 : 1;
    const char *names[] = {"A", "B", "C"};
    for (uint32_t pipe = 0; pipe < pipes; ++pipe)
    {
        const uint32_t offset = pipe * kPipeStep, control = read(kPrimary + offset);
        log_transcoder(names[pipe], kTransA + offset);
        if (!(control & kEnable))
        {
            write_serial_fmt("gpu intel gen9.5: firmware pipe=%s plane=%08x\n", names[pipe], control);
            continue;
        }
        const uint32_t source = read(kSource + offset), size = read(kSize + offset);
        write_serial_fmt("gpu intel gen9.5: firmware pipe=%s plane=%08x source=%ux%u size=%ux%u "
                         "stride=%x live=%08x\n", names[pipe], control,
                         (source >> 16) + 1, (source & 0xffffU) + 1, (size & 0xffffU) + 1, (size >> 16) + 1,
                         read(kStride + offset), read(kLive + offset));
        const uint32_t scalers = pipe == 2 ? 1 : 2;
        for (uint32_t index = 0; index < scalers; ++index)
        {
            const uint32_t reg = kFirstScaler + pipe * kScalerStep + index * 0x100;
            const uint32_t scaler = read(reg);
            const uint32_t position = scaler & kEnable ? read(reg - kScalerWindowPosition) : 0;
            const uint32_t window = scaler & kEnable ? read(reg - kScalerWindowSize) : 0;
            write_serial_fmt("gpu intel gen9.5: firmware pipe=%s scaler=%u control=%08x "
                             "position=%ux%u window=%ux%u\n",
                             names[pipe], index + 1, scaler, position >> 16, position & 0xffffU,
                             window >> 16, window & 0xffffU);
        }
    }
}

void SkylakeBootDisplay::remember(uint32_t offset, uint32_t value, uint32_t mask)
{
    registers_[register_count_++] = {offset, value & mask, mask};
}

G2DStatus SkylakeBootDisplay::configure(const GpuPciDevice &pci, const IntelRegisterIo &io, volatile uint64_t *table,
                                        uint32_t table_bytes, IntelGgtt &arena,
                                        const G2DSurfaceDesc &desc, uint64_t aperture_physical, bool owned_render,
                                        bool gen95)
{
    if (configured()) return G2D_BUSY;
    const auto &bar = pci.bars[2];
    write_serial_fmt("gpu skylake display: request size=%ux%u stride=%llu format=%u physical=%llx "
                     "BAR2=%llx bytes=%llu ggtt=%u owned-render=%u\n",
                     desc.width, desc.height, desc.stride_bytes, desc.format, aperture_physical,
                     bar.address, bar.bytes, table_bytes, unsigned(owned_render));
    if (!io.read || !table || (uintptr_t(table) & 7) || !table_bytes || (table_bytes & 7) || !bar.memory ||
        !bar.address || !bar.bytes || aperture_physical < bar.address || aperture_physical - bar.address >= bar.bytes ||
        !desc.width || !desc.height || desc.width > 8176 || desc.height > 4096 ||
        desc.stride_bytes < uint64_t(desc.width) * 4 || desc.stride_bytes > 32767 || (desc.stride_bytes & 63) ||
        desc.alpha_mode != G2D_ALPHA_STRAIGHT || (desc.format != G2D_RGBA8888 && desc.format != G2D_BGRA8888))
        return reject_display("surface-or-aperture-layout", 0, aperture_physical, bar.address);
    const uint64_t address = aperture_physical - bar.address, bytes = desc.stride_bytes * desc.height;
    const uint64_t ggtt_bytes = uint64_t(table_bytes / 8) * 4096;
    if ((address & 4095) || bytes > 32U * 1024 * 1024 || bytes > bar.bytes - address || address >= ggtt_bytes ||
        bytes > ggtt_bytes - address)
        return reject_display("aperture-range", 0, address, ggtt_bytes);
    const uint32_t first = uint32_t(address / 4096), pages = uint32_t((bytes + 4095) / 4096);
    if (arena.overlaps(address, bytes))
        return reject_display("private-ggtt-overlap", 0, first, arena.first_page());

    const auto     read  = [&](uint32_t offset) { return io.read(io.context, offset); };
    const uint32_t power = read(kPower), dc_state = read(kDcState);
    // DC5/DC6 can remove PG1 between observations. No gated display access is
    // allowed until the firmware state proves PG1 is static and powered.
    if (!(power & kPg1)) return reject_display("power-well-1", kPower, power, kPg1);
    if (dc_state & 3) return reject_display("dynamic-display-power", kDcState, dc_state, 0);
    uint32_t pipe_offset = 0, control = read(kPrimary);
    if (gen95 && (power & kPg2) && !(control & kEnable))
    {
        for (uint32_t offset = kPipeStep; offset <= kPipeC; offset += kPipeStep)
        {
            const uint32_t candidate = read(kPrimary + offset);
            if (!(candidate & kEnable)) continue;
            pipe_offset = offset;
            control     = candidate;
            break;
        }
    }
    const uint32_t primary = kPrimary + pipe_offset, stride = read(kStride + pipe_offset);
    const uint32_t format = (control >> 24) & 15, order = (control >> 20) & 1;
    const uint32_t reject = (3U << 21) | (1U << 15) | (7U << 10) | (1U << 9) | (3U << 6) | (3U << 4) | 3U;
    const uint32_t size   = (desc.height - 1) << 16 | (desc.width - 1);
    if (!(control & kEnable))
        return reject_display(gen95 ? "primary-disabled" : "pipe-a-primary-disabled", primary, control, kEnable);
    if (control & reject) return reject_display("primary-layout", primary, control & reject, 0);
    if (format != 4) return reject_display("primary-format", primary, format, 4);
    const uint32_t expected_order = desc.format == G2D_RGBA8888 ? 1U : 0U;
    if (order != expected_order) return reject_display("primary-channel-order", primary, order, expected_order);
    if (stride != desc.stride_bytes / 64)
        return reject_display("primary-pitch", kStride + pipe_offset, stride, desc.stride_bytes / 64);
    // Check only the same read-safe registers as admission did before adding
    // diagnostics. In particular, PLANE_SURF must never be read for logging.
    const auto match = [&](uint32_t offset, uint32_t mask, uint32_t expected, const char *reason) {
        const uint32_t value = read(offset) & mask;
        if (value == expected) return true;
        reject_display(reason, offset, value, expected);
        return false;
    };
    // Gen9.5 firmware may enter PSR2 even with the legacy PSR fields clear.
    if (gen95 &&
        (!match(kPsr2, kEnable, 0, "panel-self-refresh-2") ||
         !match(kPsr2State, kPsr2StateMask, 0, "panel-self-refresh-2-state")))
        return G2D_UNSUPPORTED;
    const uint32_t scaler = kFirstScaler + kScalerStep * (pipe_offset / kPipeStep);
    const bool two_scalers = pipe_offset != kPipeC;
    if (!match(kOffset + pipe_offset, ~0U, 0, "primary-offset") ||
        !match(kPosition + pipe_offset, ~0U, 0, "primary-position") ||
        !match(kSize + pipe_offset, ~0U, size, "primary-size") ||
        !match(kLive + pipe_offset, kLiveAddressMask, uint32_t(address), "primary-live-address") ||
        !match(kSource + pipe_offset, ~0U, (desc.width - 1) << 16 | (desc.height - 1), "pipe-source") ||
        !match(kFbc, kEnable, 0, "framebuffer-compression") || !match(kPsr, 3U << 30, 0, "panel-self-refresh") ||
        !match(kPsrState, 7U << 29, 0, "panel-self-refresh-state") ||
        (!owned_render && !match(0x203c, 1, 0, "firmware-render-ring")) ||
        (owned_render && (!match(0x229c, 0x8200, 0x8000, "owned-render-mode") ||
                          !match(0x2234, 0xc01c, 0, "owned-render-error"))) ||
        !match(scaler, kEnable, 0, "scaler-1") ||
        (two_scalers && !match(scaler + 0x100, kEnable, 0, "scaler-2")))
        return G2D_UNSUPPORTED;
    const uint32_t cursor = read(kCursor + pipe_offset), second = read(kSecondPlane + pipe_offset),
                   third = read(kThirdPlane + pipe_offset);
    if (cursor & 0x3f)
        return reject_display(pipe_offset ? "primary-cursor" : "pipe-a-cursor", kCursor + pipe_offset,
                              cursor & 0x3f, 0);
    if (second & kEnable)
        return reject_display(pipe_offset ? "primary-plane-2" : "pipe-a-plane-2", kSecondPlane + pipe_offset,
                              second, 0);
    if (third & kEnable)
        return reject_display(pipe_offset ? "primary-plane-3" : "pipe-a-plane-3", kThirdPlane + pipe_offset, third, 0);

    register_count_ = 0;
    remember(kPower, power, kPg1 | kPg2);
    remember(kDcState, dc_state, 3);
    if (power & kPg2)
    {
        // All three planes exist on each pipe. Do not assume Gen7's single
        // primary/sprite pair, or read PG2 registers while that well is off.
        for (uint32_t offset = 0; offset <= kPipeC; offset += kPipeStep)
        {
            if (offset == pipe_offset) continue;
            const uint32_t cur = read(kCursor + offset);
            if (cur & 0x3f) return reject_display("other-pipe-cursor", kCursor + offset, cur & 0x3f, 0);
            remember(kCursor + offset, cur);
            for (uint32_t plane = kPrimary; plane <= kThirdPlane; plane += 0x100)
            {
                const uint32_t reg = plane + offset, value = read(reg);
                if (value & kEnable) return reject_display("other-pipe-plane", reg, value, 0);
                remember(reg, value);
            }
        }
        for (uint32_t offset = 0x60800; offset <= 0x62800; offset += 0x1000)
        {
            const uint32_t srd = read(offset), status = read(offset + 0x40);
            if (srd & (3U << 30)) return reject_display("other-pipe-self-refresh", offset, srd & (3U << 30), 0);
            if (status & (7U << 29))
                return reject_display("other-pipe-self-refresh-state", offset + 0x40, status & (7U << 29), 0);
            remember(offset, srd, 3U << 30);
            remember(offset + 0x40, status, 7U << 29);
        }
    }
    remember(primary, control);
    remember(kStride + pipe_offset, stride);
    remember(kPosition + pipe_offset, 0);
    remember(kSize + pipe_offset, size);
    remember(kOffset + pipe_offset, 0);
    remember(kSource + pipe_offset, (desc.width - 1) << 16 | (desc.height - 1));
    remember(kFbc, 0, kEnable);
    remember(kPsr, 0, 3U << 30);
    remember(kPsrState, 0, 7U << 29);
    if (gen95)
    {
        remember(kPsr2, 0, kEnable);
        remember(kPsr2State, 0, kPsr2StateMask);
    }
    remember(scaler, 0, kEnable);
    if (two_scalers) remember(scaler + 0x100, 0, kEnable);
    // Ignore reserved readback bits. Only the documented non-mode features
    // stay fixed; the independent cursor owner validates the mode and buffers.
    remember(kCursor + pipe_offset, cursor, (1U << 26) | (1U << 24) | (1U << 23) | (3U << 14) | (15U << 8));
    remember(kSecondPlane + pipe_offset, second);
    remember(kThirdPlane + pipe_offset, third);

    // A live-address match is possible on a stopped pipe. Observe a vblank
    // before taking over a Gen9.5 secondary pipe, with no display writes.
    if (pipe_offset)
    {
        const G2DStatus active = wait_for_scanout(io, pipe_offset, uint32_t(address), true);
        if (active != G2D_OK)
        {
            write_serial_fmt("gpu skylake display: rejected reason=secondary-pipe-vblank reg=%x status=%d\n",
                             kFrame + pipe_offset, int(active));
            return G2D_UNSUPPORTED;
        }
    }

    auto *entries = static_cast<uint64_t *>(malloc(uint64_t(pages) * sizeof(uint64_t)));
    if (!entries) return G2D_NO_MEMORY;
    for (uint32_t i = 0; i < pages; ++i)
    {
        entries[i] = table[first + i];
        if (!(entries[i] & 1))
        {
            free(entries);
            return reject_display("firmware-ggtt-page-not-present", 0, first + i, 1);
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
    front_          = ~uint32_t(0);
    flip_uncertain_ = false;
    scanout_initialized_[0] = scanout_initialized_[1] = false;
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
    // The independent cursor controller owns Pipe A's watermarks and buffer.
    // The compositor keeps its cursor in the scene on secondary pipes.
    if (result == G2D_OK && !pipe_offset_)
    {
        const G2DStatus cursor = cursor_.configure(io_, arena, desc.width, desc.height);
        write_serial_fmt("gpu skylake cursor: prepare status=%d size=64x64 immutable=8\n", int(cursor));
        // Cursor admission is optional. Its failure never changes the primary
        // rendering policy. A modified cursor must first be restored safely.
        if (cursor != G2D_OK && cursor_.configured())
        {
            const G2DStatus restored = cursor_.stop();
            if (restored != G2D_OK) return restored;
        }
        if (!arena.healthy()) return G2D_DEVICE_LOST;
    }
    if (result == G2D_OK && gen95)
        write_serial_fmt("gpu skylake display: firmware pipe=%c live=%x\n", 'A' + int(pipe_offset_ / kPipeStep),
                         uint32_t(target_.address));
    return result;
}

G2DStatus SkylakeBootDisplay::validate_static() const
{
    if (!configured()) return G2D_UNSUPPORTED;
    for (uint32_t i = 0; i < register_count_; ++i)
    {
        const auto &reg = registers_[i];
        const uint32_t value = io_.read(io_.context, reg.offset);
        if ((value & reg.mask) == reg.value) continue;
        // Only Gen9.5 records these PSR2 registers. A stop retry can observe
        // the same mismatch until the firmware pipe leaves self-refresh.
        if ((reg.offset == kPsr2 || reg.offset == kPsr2State) && !psr2_change_reported_)
        {
            psr2_change_reported_ = true;
            write_serial_fmt("gpu intel gen9.5: scanout rejected reason=psr2-change pipe=%c reg=%x "
                             "value=%08x mask=%08x expected=%08x\n",
                             'A' + int(pipe_offset_ / kPipeStep), reg.offset, value, reg.mask, reg.value);
        }
        return G2D_DEVICE_LOST;
    }
    if (cursor_.configured())
    {
        const G2DStatus result = cursor_.validate();
        if (result != G2D_OK) return result;
    }
    else if (io_.read(io_.context, kCursor + pipe_offset_) & 0x3fU)
        return G2D_DEVICE_LOST;
    for (uint32_t i = 0; i < pages_; ++i)
        if (table_[first_ + i] != entries_[i]) return G2D_DEVICE_LOST;
    return G2D_OK;
}

G2DStatus SkylakeBootDisplay::validate() const
{
    const G2DStatus result = validate_static();
    if (result != G2D_OK || flip_uncertain_) return result == G2D_OK ? G2D_DEVICE_LOST : result;
    const uint64_t expected = front_ < 2 ? scanouts_[front_].address : target_.address;
    return (io_.read(io_.context, kLive + pipe_offset_) & kLiveAddressMask) == expected ? G2D_OK : G2D_DEVICE_LOST;
}

G2DStatus SkylakeBootDisplay::flip_to_scanout(uint32_t index)
{
    if (index >= 2 || !configured()) return G2D_INVALID;
    G2DStatus result = validate();
    if (result != G2D_OK) return result;
    if (front_ == index) return G2D_OK;
    const uint32_t address = uint32_t(scanouts_[index].address);
    io_.write(io_.context, kSurface + pipe_offset_, address);
    result = wait_for_scanout(io_, pipe_offset_, address);
    if (result != G2D_OK)
    {
        flip_uncertain_ = true;
        return result;
    }
    front_ = index;
    return validate();
}

G2DStatus SkylakeBootDisplay::restore_firmware()
{
    G2DStatus result = validate_static();
    if (result != G2D_OK) return result;
    if (front_ == ~uint32_t(0) && !flip_uncertain_) return validate();
    // The scanout pages remain pinned until the address and static display
    // state are confirmed after the flip. Preserve uncertainty on failure so
    // a later stop() can safely retry.
    flip_uncertain_ = true;
    const uint32_t address = uint32_t(target_.address);
    io_.write(io_.context, kSurface + pipe_offset_, address);
    // Observe a fresh vblank on the secondary pipe before releasing either
    // private scanout, even if the firmware address was already live.
    result = wait_for_scanout(io_, pipe_offset_, address, pipe_offset_ != 0);
    if (result != G2D_OK) return result;
    result = validate_static();
    if (result != G2D_OK || (io_.read(io_.context, kLive + pipe_offset_) & kLiveAddressMask) != address)
        return result == G2D_OK ? G2D_DEVICE_LOST : result;
    front_          = ~uint32_t(0);
    flip_uncertain_ = false;
    return G2D_OK;
}

void SkylakeBootDisplay::close_after_stop()
{
    cursor_.close_after_stop();
    free(entries_);
    entries_ = nullptr;
    table_   = nullptr;
    target_  = {};
    scanouts_[0] = scanouts_[1] = {};
    scanout_allocations_[0] = scanout_allocations_[1] = nullptr;
    arena_   = nullptr;
    front_   = ~uint32_t(0);
    flip_uncertain_ = false;
    psr2_change_reported_ = false;
    scanout_initialized_[0] = scanout_initialized_[1] = false;
    first_ = pages_ = pipe_offset_ = register_count_ = 0;
}
} // namespace gpu

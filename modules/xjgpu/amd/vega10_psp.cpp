#include "vega10_psp.h"

#include "vega10_regs.h"

namespace gpu::amd {
namespace {
using namespace vega10;
constexpr uint32_t kReady      = 1U << 31;
constexpr uint32_t kResponse   = kReady | 0xffffU;
constexpr uint32_t kLoadSysdrv = 0x10000, kLoadSos = 0x20000;
constexpr uint32_t kInitKernelRing = 0x20000, kDestroyRings = 0x30000;
constexpr uint32_t kSetupTmr = 5, kLoadIpFw = 6;
constexpr uint32_t kRingFrameWords = 16, kResponseStatus = 864 / 4;
constexpr uint64_t kTimeout = 800000000;

bool valid_payload(VegaPayload firmware, uint64_t capacity)
{
    return firmware.data && firmware.bytes && !(firmware.bytes & 3U) && firmware.bytes <= capacity;
}
} // namespace

VegaStatus VegaPsp::boot_image(VegaPayload image, bool secure_os)
{
    const char *stage  = secure_os ? "psp-sos" : "psp-sysdrv";
    G2DStatus   status = io_.wait(kPspBootCommand, kReady, kReady, kTimeout);
    if (status != G2D_OK) return {stage, status, io_.get(kPspBootCommand)};
    // The loader receives an address in MiB units and reads the signed
    // image from a zero-padded 1 MiB buffer.
    upload_.clear();
    upload_.copy_from(image.data, image.bytes);
    io_.flush_writes();
    io_.set(kPspBootAddress, uint32_t(upload_.address >> 20));
    published_ = true;
    io_.set(kPspBootCommand, secure_os ? kLoadSos : kLoadSysdrv);
    io_.sleep_ns(20000000);
    if (!secure_os)
    {
        status = io_.wait(kPspBootCommand, kReady, kReady, kTimeout);
        return {stage, status, io_.get(kPspBootCommand)};
    }

    const uint64_t start = io_.now_ns();
    do
    {
        const uint32_t alive = io_.get(kPspAlive);
        if (alive == __UINT32_MAX__) return {stage, G2D_DEVICE_LOST, alive};
        if (alive) return {stage, G2D_OK, alive};
        io_.sleep_ns(1000000);
    } while (io_.now_ns() - start < kTimeout);
    return {stage, G2D_TIMED_OUT};
}

VegaStatus VegaPsp::start(const VegaIo &io, VegaVram memory, uint64_t physical, const VegaFirmwareLayout &firmware)
{
    if (published_ || !memory.valid(kVegaTmrBytes) || memory.bytes < kVegaPspBytes ||
        (physical & (kVegaTmrBytes - 1)) || physical >= (uint64_t(1) << 48) ||
        kVegaTmrBytes > (uint64_t(1) << 48) - physical || !valid_payload(firmware.image, 1U << 20) ||
        !valid_payload(firmware.secure_os, 1U << 20))
        return {"psp-memory", G2D_INVALID};
    io_                      = io;
    const uint32_t alive     = io_.get(kPspAlive);
    const uint32_t ring_size = io_.get(kPspRingSize);
    if (ring_size == __UINT32_MAX__ || alive == __UINT32_MAX__) return {"psp-registers", G2D_DEVICE_LOST};
    if (ring_size) return {"psp-existing-ring", G2D_BUSY, ring_size};

    tmr_    = memory.slice(0, kVegaTmrBytes);
    upload_ = memory.slice(kVegaTmrBytes, 1U << 20);
    ring_   = memory.slice(kVegaTmrBytes + (1U << 20), 4096);
    packet_ = memory.slice(kVegaTmrBytes + (1U << 20) + 4096, 4096);
    fence_  = memory.slice(kVegaTmrBytes + (1U << 20) + 8192, 4096);
    if (!alive)
    {
        VegaStatus result = boot_image(firmware.image, false);
        if (result.status != G2D_OK) return result;
        result = boot_image(firmware.secure_os, true);
        if (result.status != G2D_OK) return result;
    }
    const uint32_t control = io_.get(kPspControl);
    if (control == __UINT32_MAX__) return {"psp-control", G2D_DEVICE_LOST};
    if (io_.get(kPspRingSize)) return {"psp-existing-ring", G2D_BUSY};

    ring_.clear();
    fence_.clear();
    io_.flush_writes();
    io_.set(kPspRingLow, uint32_t(ring_.address));
    io_.set(kPspRingHigh, uint32_t(ring_.address >> 32));
    io_.set(kPspRingSize, uint32_t(ring_.bytes));
    published_ = true;
    io_.set(kPspControl, kInitKernelRing);
    io_.sleep_ns(20000000);
    const auto status = io_.wait(kPspControl, kResponse, kReady, kTimeout);
    if (status != G2D_OK) return {"psp-create-ring", status, io_.get(kPspControl)};
    write_pointer_ = io_.get(kPspWritePtr);
    if (write_pointer_ >= ring_.bytes / 4 || (write_pointer_ & (kRingFrameWords - 1)))
        return {"psp-write-pointer", G2D_DEVICE_LOST, write_pointer_};
    active_                     = true;
    const uint32_t   tmr_args[] = {uint32_t(tmr_.address), uint32_t(tmr_.address >> 32), uint32_t(tmr_.bytes), 2,
                                   uint32_t(physical),     uint32_t(physical >> 32)};
    const VegaStatus tmr        = command("psp-setup-tmr", kSetupTmr, tmr_args);
    tmr_ready_                  = tmr.status == G2D_OK;
    return tmr;
}

VegaStatus VegaPsp::command(const char *stage, uint32_t opcode, const uint32_t (&args)[6])
{
    if (!active_ || outstanding_) return {stage, G2D_BUSY};
    if (io_.get(kPspWritePtr) != write_pointer_) return {stage, G2D_DEVICE_LOST};
    packet_.clear();
    // The legacy GPCOM command frame points directly at its response area
    // in the same page. Its RBI-only header fields remain zero.
    packet_.words[2] = opcode;
    for (unsigned i = 0; i < 6; ++i)
        packet_.words[7 + i] = args[i];
    if (++sequence_ == 0) ++sequence_;
    auto *frame = ring_.words + write_pointer_;
    for (unsigned i = 0; i < kRingFrameWords; ++i)
        frame[i] = 0;
    frame[0] = uint32_t(packet_.address);
    frame[1] = uint32_t(packet_.address >> 32);
    frame[3] = uint32_t(fence_.address);
    frame[4] = uint32_t(fence_.address >> 32);
    frame[5] = sequence_;
    io_.flush_writes();
    write_pointer_ = (write_pointer_ + kRingFrameWords) % uint32_t(ring_.bytes / 4);
    outstanding_   = true;
    io_.set(kPspWritePtr, write_pointer_);
    const uint64_t start = io_.now_ns();
    do
    {
        io_.invalidate_reads();
        if (fence_.words[0] == sequence_)
        {
            outstanding_          = false;
            const uint32_t detail = packet_.words[kResponseStatus];
            return {stage, detail ? G2D_DEVICE_LOST : G2D_OK, detail};
        }
        io_.sleep_ns(1000000);
    } while (io_.now_ns() - start < kTimeout);
    return {stage, G2D_TIMED_OUT, fence_.words[0]};
}

VegaStatus VegaPsp::load_sdma(unsigned instance, VegaPayload firmware)
{
    if (instance >= 2) return {"psp-load-sdma", G2D_INVALID};
    return load_engine(instance == 0 ? "psp-load-sdma0" : "psp-load-sdma1", 9 + instance, firmware);
}

VegaStatus VegaPsp::load_mec(const VegaFirmwareLayout &firmware)
{
    if (!valid_payload(firmware.jump_table, upload_.bytes)) return {"psp-load-mec-jump", G2D_INVALID};
    const auto program = load_engine("psp-load-mec", 4, firmware.image);
    if (program.status != G2D_OK) return program;
    return load_engine("psp-load-mec-jump", 5, firmware.jump_table);
}

VegaStatus VegaPsp::load_rlc(VegaPayload firmware)
{
    return load_engine("psp-load-rlc", 8, firmware);
}

VegaStatus VegaPsp::load_engine(const char *stage, uint32_t type, VegaPayload firmware)
{
    if (!tmr_ready_ || outstanding_ || !active_) return {stage, G2D_BUSY};
    if (!valid_payload(firmware, upload_.bytes)) return {stage, G2D_INVALID};
    upload_.copy_from(firmware.data, firmware.bytes);
    const uint32_t args[] = {uint32_t(upload_.address), uint32_t(upload_.address >> 32), firmware.bytes, type, 0, 0};
    const auto     result = command(stage, kLoadIpFw, args);
    if (result.status != G2D_OK) return result;
    const uint64_t addr =
        uint64_t(packet_.words[kResponseStatus + 2]) | (uint64_t(packet_.words[kResponseStatus + 3]) << 32);
    // Firmware replies with the authenticated image address in our TMR.
    if (!tmr_.contains(addr, firmware.bytes)) return {result.stage, G2D_DEVICE_LOST, uint32_t(addr)};
    return result;
}

VegaStatus VegaPsp::park()
{
    if (!active_ || outstanding_) return {"psp-park-ring", G2D_BUSY};
    io_.set(kPspControl, kDestroyRings);
    io_.sleep_ns(20000000);
    const auto status = io_.wait(kPspControl, kResponse, kReady, kTimeout);
    active_           = false;
    if (status == G2D_OK && tmr_ready_) parked_alive_ = io_.get(kPspAlive);
    return {"psp-park-ring", status, io_.get(kPspControl)};
}

bool VegaPsp::firmware_retained() const
{
    // This is a same-boot continuity check for the TMR we already own.
    // Recheck the parked mailbox and require MEC to pass its pixel self-test.
    return parked_alive_ && parked_alive_ != __UINT32_MAX__ && io_.get(kPspAlive) == parked_alive_ &&
           (io_.get(kPspControl) & kResponse) == kReady;
}
} // namespace gpu::amd

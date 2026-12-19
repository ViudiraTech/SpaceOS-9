#include "vega10_mec.h"

#include "vega10_mec_regs.h"
#include "vega10_memory.h"
#include "vega10_pixel_code.h"

namespace gpu::amd {
namespace {
using namespace vega10;
constexpr uint32_t kPage            = 4096;
constexpr uint32_t kRingWords       = kVegaMecRingBytes / sizeof(uint32_t);
constexpr uint32_t kRingMask        = kRingWords - 1;
constexpr uint32_t kPacketAlignment = 256; // DWORDs
constexpr uint32_t kHqdRingState    = 13 | (9U << 8) | (1U << 30) | (1U << 31);
constexpr uint32_t kDoorbellEnable  = 1U << 30;
constexpr uint32_t kDoorbellValue   = kDoorbellEnable | kVegaMecDoorbellOffset;
constexpr uint32_t kFirstQueue      = 1U << 2; // MEC1, pipe 0, queue 0, VMID0.
constexpr uint32_t kHaltBoth        = kMec1Halt | kMec2Halt;
constexpr uint32_t kPointerWord = 2, kReportWord = 1, kFenceWord = 0;
constexpr uint32_t kArgumentStride = sizeof(uint64_t) + sizeof(VegaPixels);
constexpr uint64_t kTimeout        = 200000000;
constexpr uint32_t kUnavailable    = __UINT32_MAX__;
static_assert(kArgumentStride == 64 && kVegaMecBatch * kArgumentStride == 2 * kPage);
static_assert(sizeof(kVegaPixelCode) <= kPage && (kRingWords & kRingMask) == 0);
static_assert(48 + kVegaMecBatch * 29 + kPacketAlignment < kRingWords);

uint32_t lo(uint64_t value)
{
    return uint32_t(value);
}
uint32_t hi(uint64_t value)
{
    return uint32_t(value >> 32);
}

constexpr uint32_t packet(uint32_t opcode, uint32_t payload_words, bool compute = false)
{
    return 0xc0000000U | ((payload_words - 1) << 16) | (opcode << 8) | (compute ? 2U : 0U);
}

class SelectedQueue {
  public:
    explicit SelectedQueue(const VegaIo &io) : io_(io), previous_(io.get(kQueueSelector)) {}
    ~SelectedQueue()
    {
        if (previous_ != kUnavailable) io_.set(kQueueSelector, previous_);
    }
    bool select(uint32_t bank)
    {
        if (previous_ == kUnavailable) return false;
        io_.set(kQueueSelector, bank);
        return (io_.get(kQueueSelector) & 0x7ffU) == bank;
    }

  private:
    const VegaIo &io_;
    uint32_t      previous_;
};

struct Register
{
    uint32_t index, value;
};

void initialize_mqd(VegaVram mqd, const Register *fields, unsigned count)
{
    mqd.clear();
    mqd.words[0]                    = 0xc0310800; // GFX9 MQD header.
    mqd.words[11]                   = 1;          // COMPUTE_PIPELINESTAT_ENABLE.
    constexpr unsigned mask_words[] = {23, 24, 26, 27, 39, 40, 41, 42};
    for (const unsigned i : mask_words)
        mqd.words[i] = kUnavailable;
    mqd.words[32] = 3;
    // v9_mqd is 512 DWORDs. The dynamic CU mask follows the two pointer slots.
    const uint64_t mask = mqd.address + 514 * 4;
    mqd.words[126]      = lo(mask);
    mqd.words[127]      = hi(mask);
    mqd.words[514] = mqd.words[515] = kUnavailable;
    for (unsigned i = 0; i < count; ++i)
        mqd.words[128 + fields[i].index - kMqdLow] = fields[i].value;
}
} // namespace

VegaStatus VegaMec::available(const VegaIo &io)
{
    const uint32_t status     = io.get(kGcStatus);
    const uint32_t schedulers = io.get(kRlcSchedulers);
    const uint32_t poll       = io.get(kPointerPoll);
    if (status == kUnavailable || schedulers == kUnavailable || poll == kUnavailable)
        return {"mec-registers", G2D_DEVICE_LOST};
    if ((status & kGcBusy) || (schedulers & 0x80) || (poll & (1U << 30)))
        return {"mec-existing-owner", G2D_BUSY, status};

    SelectedQueue selected(io);
    for (unsigned mec = 1; mec <= 2; ++mec)
    {
        // Vega10 has four pipes on MEC1 and two on MEC2.
        const unsigned pipes = mec == 1 ? 4 : 2;
        for (unsigned pipe = 0; pipe < pipes; ++pipe)
            for (unsigned queue = 0; queue < 8; ++queue)
            {
                const uint32_t bank = (queue << 8) | (mec << 2) | pipe;
                if (!selected.select(bank)) return {"mec-selector", G2D_DEVICE_LOST, bank};
                const uint32_t active = io.get(kHqdActive);
                if (active == kUnavailable) return {"mec-hqd", G2D_DEVICE_LOST, bank};
                if (active & 3) return {"mec-existing-queue", G2D_BUSY, bank};
            }
    }
    return {"mec-available", G2D_OK};
}

VegaStatus VegaMec::prepare(VegaIo io, VegaMecDoorbell doorbell, VegaVram storage, VegaVram pixels)
{
    if (configured_ || !doorbell.context || !doorbell.ring || !storage.valid(kPage) ||
        storage.bytes != kVegaMecStorageBytes || !pixels.valid(4) ||
        (storage.address < pixels.address + pixels.bytes && pixels.address < storage.address + storage.bytes))
        return {"mec-memory", G2D_INVALID};
    const auto admission = available(io);
    if (admission.status != G2D_OK) return admission;
    io_       = io;
    doorbell_ = doorbell;
    storage_  = storage;
    pixels_   = pixels;
    saved_    = {io.get(kMecControl),       io.get(kRlcControl),         io.get(kRlcClockGating),
                 io.get(kDoorbellAperture), io.get(kDoorbellRangeFirst), io.get(kDoorbellRangeLast),
                 io.get(kPointerPoll),      io.get(kQueueStatus)};
    if (saved_.mec == kUnavailable || saved_.rlc == kUnavailable || saved_.rlc_clock == kUnavailable ||
        saved_.aperture == kUnavailable || saved_.first == kUnavailable || saved_.last == kUnavailable ||
        saved_.poll == kUnavailable || saved_.status == kUnavailable)
        return {"mec-controls", G2D_DEVICE_LOST};
    // From the first control write, park() owns restoration even if startup
    // subsequently fails before the queue storage is published.
    configured_ = true;
    io.set(kMecControl, saved_.mec | kHaltBoth);
    return {"mec-halt", io.wait(kMecControl, kHaltBoth, kHaltBoth, kTimeout), io.get(kMecControl)};
}

VegaStatus VegaMec::start(const VegaIo &io, VegaMecDoorbell doorbell, VegaVram storage, VegaVram pixels, VegaPsp &psp,
                          const VegaFirmwareLayout &mec, VegaPayload rlc)
{
    const auto prepared = prepare(io, doorbell, storage, pixels);
    if (prepared.status != G2D_OK) return prepared;
    firmware_loaded_ = false;
    if (!(saved_.rlc & 1))
    {
        const auto loaded = psp.load_rlc(rlc);
        if (loaded.status != G2D_OK) return loaded;
    }
    const auto loaded = psp.load_mec(mec);
    if (loaded.status != G2D_OK) return loaded;
    firmware_loaded_ = true;
    return activate();
}

VegaStatus VegaMec::restart()
{
    if (!firmware_loaded_ || configured_ || pending_) return {"mec-restart-retirement", G2D_BUSY};
    const auto prepared = prepare(io_, doorbell_, storage_, pixels_);
    if (prepared.status != G2D_OK) return prepared;
    return activate();
}

VegaStatus VegaMec::activate()
{
    const auto &storage = storage_;
    const auto &io      = io_;
    produced_      = 0;
    fence_         = 0;
    ring_          = storage.slice(0, kVegaMecRingBytes);
    const auto mqd = storage.slice(kVegaMecRingBytes, kPage);
    const auto eop = storage.slice(kVegaMecRingBytes + kPage, kPage);
    pointers_      = storage.slice(kVegaMecRingBytes + 2 * kPage, kPage);
    code_          = storage.slice(kVegaMecRingBytes + 3 * kPage, kPage);
    arguments_     = storage.slice(kVegaMecRingBytes + 4 * kPage, 2 * kPage);
    mqd_address_   = mqd.address;
    ring_.clear();
    eop.clear();
    pointers_.clear();
    for (unsigned i = 0; i < sizeof(kVegaPixelCode) / sizeof(kVegaPixelCode[0]); ++i)
        code_.words[i] = kVegaPixelCode[i];
    const uint64_t wptr    = pointers_.address + 4 * kPointerWord;
    const uint64_t rptr    = pointers_.address + 4 * kReportWord;
    const Register queue[] = {
        {kMqdLow,         lo(mqd.address)       },
        {kMqdHigh,        hi(mqd.address)       },
        {kMqdCtrl,        0                     },
        {kHqdBaseLow,     lo(ring_.address >> 8)},
        {kHqdBaseHigh,    hi(ring_.address >> 8)},
        {kHqdControl,     kHqdRingState         },
        {kHqdVmid,        0                     },
        {kHqdPersistent,  0x5300                },
        {kHqdQuantum,     0                     },
        {kHqdReportLow,   lo(rptr)              },
        {kHqdReportHigh,  hi(rptr)              },
        {kHqdPollLow,     lo(wptr)              },
        {kHqdPollHigh,    hi(wptr)              },
        {kHqdIbControl,   3U << 20              },
        {kHqdDequeue,     0                     },
        {kHqdReadPointer, 0                     },
        {kHqdWriteLow,    0                     },
        {kHqdWriteHigh,   0                     },
        {kHqdEopLow,      lo(eop.address >> 8)  },
        {kHqdEopHigh,     hi(eop.address >> 8)  },
        {kHqdEopControl,  9                     },
        {kHqdDoorbell,    kDoorbellValue        },
    };
    initialize_mqd(mqd, queue, sizeof(queue) / sizeof(queue[0]));
    io.flush_writes();

    io.set(kDoorbellRangeFirst, kVegaMecDoorbellOffset);
    io.set(kDoorbellRangeLast, kVegaMecDoorbellOffset + 4);
    io.set(kDoorbellAperture, saved_.aperture | 1U);
    io.set(kPointerPoll, saved_.poll & ~(1U << 31));
    io.set(kQueueStatus, saved_.status | 2U);
    if (!(io.get(kDoorbellAperture) & 1) || !(io.get(kQueueStatus) & 2)) return {"mec-doorbell", G2D_DEVICE_LOST};
    if (!(saved_.rlc & 1))
    {
        io.set(kRlcClockGating, saved_.rlc_clock & ~3U);
        io.set(kRlcControl, saved_.rlc | 1U);
        const auto ready = io.wait(kRlcControl, 1, 1, kTimeout);
        if (ready != G2D_OK) return {"mec-rlc-start", ready};
    }
    {
        SelectedQueue selected(io);
        if (!selected.select(kFirstQueue) || io.get(kHqdActive) != 0) return {"mec-hqd-admission", G2D_DEVICE_LOST};
        for (const auto &field : queue)
            io.set(field.index, field.value);
        io.set(kHqdEopRead, 1U << 31); // Initialize the EOP fetcher.
        hqd_written_ = true;
        io.set(kHqdActive, 1);
        const auto active = io.wait(kHqdActive, 1, 1, kTimeout);
        if (active != G2D_OK || io.get(kMqdLow) != lo(mqd.address) || io.get(kMqdHigh) != hi(mqd.address))
            return {"mec-hqd-activate", active == G2D_OK ? G2D_DEVICE_LOST : active};
    }
    io.set(kMecControl, (saved_.mec | kMec2Halt) & ~kMec1Halt);
    const G2DStatus running = io.wait(kMecControl, kHaltBoth, kMec2Halt, kTimeout);
    active_                 = running == G2D_OK;
    return {"mec-hqd-start", running, io.get(kMecControl)};
}

bool VegaMec::valid(const VegaPixels &job, const VegaOutputBuffer *output) const
{
    const uint32_t row = job.width * 4U;
    if (!job.width || !job.height || job.width > 8192 || job.height > 8192 || (job.target & 3) ||
        (job.target_pitch & 3) || job.target_pitch < row)
        return false;
    const uint64_t target_bytes = uint64_t(job.height - 1) * job.target_pitch + row;
    if (output)
    {
        // Only identical-format device-to-output copies may reach GOP. Draw
        // calls still use the separate resident-surface address space check.
        if (job.operation != G2D_OP_BLIT || job.mode != G2D_COPY_RGBA || job.swap_red_blue ||
            job.threshold || job.copy_shift ||
            job.target < output->address || target_bytes > output->bytes ||
            job.target - output->address > output->bytes - target_bytes)
            return false;
    }
    else if (!pixels_.contains(job.target, target_bytes) || job.swap_red_blue > 1)
        return false;
    if (job.operation == G2D_OP_FILL) return !job.copy_shift;
    if ((job.operation != G2D_OP_BLIT && job.operation != G2D_OP_COMPOSITE) ||
        (job.operation == G2D_OP_BLIT && (job.mode > G2D_COPY_RGB_OPAQUE || job.threshold > 255)) ||
        (job.operation == G2D_OP_COMPOSITE && job.mode > G2D_BLEND_LEGACY_PEEK_RESOLVE) || (job.source & 3) ||
        (job.source_pitch & 3) || job.source_pitch < row)
        return false;
    const uint64_t source_bytes = uint64_t(job.height - 1) * job.source_pitch + row;
    if (!pixels_.contains(job.source, source_bytes)) return false;
    if (job.copy_shift || job.source == job.target) return !output && gpu::nvidia::valid_aliased_copy(job);
    return job.source + source_bytes <= job.target || job.target + target_bytes <= job.source;
}

void VegaMec::put(uint32_t word)
{
    ring_.words[produced_++ & kRingMask] = word;
}

void VegaMec::sh_registers(uint32_t first, const uint32_t *values, uint32_t count)
{
    put(packet(0x76, count + 1, true));
    put(first - 0x2c00);
    for (uint32_t i = 0; i < count; ++i)
        put(values[i]);
}

void VegaMec::acquire_cache()
{
    constexpr uint32_t coherency = (1U << 29) | (1U << 27) | (1U << 23) | (1U << 22) | (1U << 18);
    const uint32_t     words[]   = {packet(0x58, 6), coherency, kUnavailable, 0xffffff, 0, 0, 10};
    for (uint32_t word : words)
        put(word);
}

void VegaMec::release_cache()
{
    if (++fence_ == 0) ++fence_;
    constexpr uint32_t event   = 0x14 | (5U << 8) | (1U << 15) | (1U << 16) | (1U << 17) | (1U << 21);
    const uint32_t     words[] = {packet(0x49, 7),       event,  1U << 29, lo(pointers_.address),
                                  hi(pointers_.address), fence_, 0,        0};
    for (uint32_t word : words)
        put(word);
}

void VegaMec::wait_packet()
{
    const uint32_t words[] = {packet(0x3c, 6), 0x13, lo(pointers_.address), hi(pointers_.address), fence_,
                              kUnavailable,    4};
    for (uint32_t word : words)
        put(word);
}

G2DStatus VegaMec::submit(const VegaPixels *jobs, uint32_t count)
{
    return submit_to(jobs, count, nullptr);
}

G2DStatus VegaMec::submit_scanout(const VegaPixels *copies, uint32_t count, const VegaScanout &output)
{
    constexpr uint64_t limit = uint64_t(1) << 40; // DCE 12 uses 40-bit scanout addresses.
    if (!output.heads || (output.heads & ~0x3fU) || !output.bytes || (output.address & 255U) ||
        output.address >= limit || output.bytes > limit - output.address || count > G2D_MAX_DAMAGE_REGIONS)
        return G2D_INVALID;
    return submit_display_copy(copies, count, {output.address, output.bytes});
}

G2DStatus VegaMec::submit_display_copy(const VegaPixels *copies, uint32_t count, const VegaOutputBuffer &output)
{
    constexpr uint64_t limit = uint64_t(1) << 48;
    if (!output.bytes || (output.address & 3U) || output.address >= limit || output.bytes > limit - output.address ||
        count > G2D_MAX_DAMAGE_REGIONS)
        return G2D_INVALID;
    const uint64_t end = output.address + output.bytes;
    if ((output.address < pixels_.address + pixels_.bytes && pixels_.address < end) ||
        (output.address < ring_.address + kVegaMecStorageBytes && ring_.address < end))
        return G2D_INVALID;
    return submit_to(copies, count, &output);
}

G2DStatus VegaMec::submit_to(const VegaPixels *jobs, uint32_t count, const VegaOutputBuffer *output)
{
    if (!active_) return G2D_DEVICE_LOST;
    if (pending_) return G2D_BUSY;
    if (!jobs || !count || count > kVegaMecBatch) return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!valid(jobs[i], output)) return G2D_INVALID;
    {
        SelectedQueue selected(io_);
        if (!selected.select(kFirstQueue)) return G2D_DEVICE_LOST;
        const uint32_t active = io_.get(kHqdActive);
        if (active == kUnavailable || !(active & 1) || io_.get(kMqdLow) != lo(mqd_address_) ||
            io_.get(kMqdHigh) != hi(mqd_address_))
            return G2D_DEVICE_LOST;
    }
    constexpr uint32_t x = gpu::nvidia::kPixelThreadsX, y = gpu::nvidia::kPixelThreadsY;
    const uint32_t     program[]   = {lo(code_.address >> 8), hi(code_.address >> 8)};
    const uint32_t     resources[] = {kVegaPixelRsrc1, kVegaPixelRsrc2};
    const uint32_t     threads[]   = {0, 0, 0, x, y, 1};
    const uint32_t     masks[]     = {kUnavailable, kUnavailable};
    acquire_cache();
    sh_registers(0x2e04, threads, 6);
    sh_registers(0x2e0c, program, 2);
    sh_registers(0x2e12, resources, 2);
    sh_registers(0x2e16, masks, 2);
    sh_registers(0x2e19, masks, 2);
    for (uint32_t i = 0; i < count; ++i)
    {
        const uint32_t argument_offset = i * kArgumentStride;
        const uint64_t arg             = arguments_.address + argument_offset;
        auto           data            = arguments_.slice(argument_offset, kArgumentStride);
        data.words[0]                  = lo(arg + 8);
        data.words[1]                  = hi(arg + 8);
        data.slice(8, sizeof(VegaPixels)).copy_from(reinterpret_cast<const uint8_t *>(&jobs[i]), sizeof(VegaPixels));
        const uint32_t sgprs[] = {0, 0, 0, 0, lo(arg), hi(arg)};
        sh_registers(0x2e40, sgprs, 6);
        const uint32_t dispatch[] = {packet(0x15, 4, true), (jobs[i].width + x - 1) / x, (jobs[i].height + y - 1) / y,
                                     1, 5};
        for (uint32_t word : dispatch)
            put(word);
        release_cache();
        if (i + 1 < count) wait_packet();
    }
    while (produced_ & (kPacketAlignment - 1))
        put(0xffff1000U);
    pointers_.words[kPointerWord]     = lo(produced_);
    pointers_.words[kPointerWord + 1] = hi(produced_);
    io_.flush_writes();
    pending_ = true;
    doorbell_.ring(doorbell_.context, produced_);
    return G2D_PENDING;
}

G2DStatus VegaMec::poll()
{
    if (!pending_) return G2D_INVALID;
    io_.invalidate_reads();
    if (pointers_.words[kFenceWord] == fence_)
    {
        SelectedQueue selected(io_);
        if (!selected.select(kFirstQueue) || io_.get(kMqdLow) != lo(mqd_address_) ||
            io_.get(kMqdHigh) != hi(mqd_address_))
            return G2D_DEVICE_LOST;
        // RPTR write-back is block-granular. Also observe consumption of
        // the batch's trailing NOPs at the actual queue read pointer.
        const uint32_t consumed = io_.get(kHqdReadPointer);
        if (consumed == kUnavailable) return G2D_DEVICE_LOST;
        if ((consumed & kRingMask) == (produced_ & kRingMask))
        {
            pending_ = false;
            return G2D_OK;
        }
    }
    return io_.get(kGcStatus) == kUnavailable ? G2D_DEVICE_LOST : G2D_PENDING;
}

G2DStatus VegaMec::wait()
{
    if (!pending_) return G2D_INVALID;
    const uint64_t start = io_.now_ns();
    do
    {
        const G2DStatus result = poll();
        if (result != G2D_PENDING) return result;
        io_.sleep_ns(1000000);
    } while (io_.now_ns() - start < kTimeout);
    return G2D_TIMED_OUT;
}

VegaStatus VegaMec::park()
{
    if (!configured_) return {"mec-park", G2D_INVALID};
    if (pending_)
    {
        const auto retired = wait();
        if (retired != G2D_OK) return {"mec-park", retired};
    }
    if (hqd_written_)
    {
        SelectedQueue selected(io_);
        if (!selected.select(kFirstQueue) || io_.get(kMqdLow) != lo(mqd_address_) ||
            io_.get(kMqdHigh) != hi(mqd_address_))
            return {"mec-park-owner", G2D_DEVICE_LOST};
        const uint32_t active = io_.get(kHqdActive);
        if (active == kUnavailable) return {"mec-park-owner", G2D_DEVICE_LOST};
        if (active & 1) io_.set(kHqdDequeue, 1); // DRAIN_PIPE.
        const auto stopped = io_.wait(kHqdActive, 3, 0, kTimeout);
        if (stopped != G2D_OK) return {"mec-park-drain", stopped, io_.get(kHqdActive)};
        io_.set(kHqdDoorbell, 0);
        io_.set(kHqdDequeue, 0);
    }
    io_.set(kDoorbellAperture, saved_.aperture);
    io_.set(kDoorbellRangeFirst, saved_.first);
    io_.set(kDoorbellRangeLast, saved_.last);
    io_.set(kPointerPoll, saved_.poll);
    io_.set(kQueueStatus, saved_.status);
    if (!(saved_.rlc & 1))
    {
        io_.set(kRlcControl, saved_.rlc);
        io_.set(kRlcClockGating, saved_.rlc_clock);
    }
    io_.set(kMecControl, saved_.mec);
    const auto restored = io_.wait(kMecControl, kHaltBoth, saved_.mec & kHaltBoth, kTimeout);
    if (restored != G2D_OK) return {"mec-park-controls", restored, io_.get(kMecControl)};
    active_ = configured_ = hqd_written_ = false;
    return {"mec-park", G2D_OK};
}
} // namespace gpu::amd

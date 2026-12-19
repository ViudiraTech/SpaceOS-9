#include "compute_engine.h"

#include <graphics/accel2d_queue.h>

#include "compute_pixels_ada_binary.h"
#include "compute_pixels_ampere_binary.h"
#include "compute_pixels_binary.h"
#include "compute_pixels_turing_binary.h"
#include "copy_engine.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);
extern "C" void *memset(void *, int, __SIZE_TYPE__);

namespace gpu::nvidia {
namespace {
constexpr uint32_t kComputeSubchannel = 1;
constexpr uint32_t kSetObject = 0, kSharedWindow = 0x2a0, kLocalWindow = 0x7b0;
constexpr uint32_t kQmdAddress = 0x2b4, kScheduleAction = 0x2c0;
constexpr uint32_t kTuringSchedule = 0x2bc;
constexpr uint64_t kSharedVa = 0x729400000000ULL, kLocalVa = 0x729300000000ULL;
constexpr uint64_t kVideoEnd = kGrVideoVa + kCopyMaxVideoBytes;
static_assert(sizeof(kPixelText) <= kPixelBank2Offset - 4096 && sizeof(kPixelBank2) <= 4096);
static_assert(kPixelParameterOffset + sizeof(uint64_t) == kPixelBank0Bytes);
static_assert(kPixelBank0Bytes <= sizeof(PixelSlot::bank0));
static_assert(sizeof(kAdaPixelText) <= kPixelBank2Offset - 4096 && sizeof(kAdaPixelBank2) <= 4096);
static_assert(kAdaPixelParameterOffset + sizeof(uint64_t) == kAdaPixelBank0Bytes);
static_assert(kAdaPixelBank0Bytes <= sizeof(PixelSlot::bank0));
static_assert(sizeof(kAmperePixelText) <= kPixelBank2Offset - 4096 && sizeof(kAmperePixelBank2) <= 4096);
static_assert(kAmperePixelParameterOffset == kAdaPixelParameterOffset && kAmperePixelBank0Bytes == kAdaPixelBank0Bytes);
static_assert(sizeof(kTuringPixelText) <= kPixelBank2Offset - 4096 && sizeof(kTuringPixelBank2) <= 4096);
static_assert(kTuringPixelParameterOffset + sizeof(uint64_t) == kTuringPixelBank0Bytes);
static_assert(kTuringPixelBank0Bytes <= sizeof(PixelSlot::bank0));

constexpr uint32_t method(uint32_t offset, uint32_t count)
{
    return (1U << 29) | (count << 16) | (kComputeSubchannel << 13) | (offset >> 2);
}

bool system_extent(uint64_t address, uint32_t bytes, uint32_t alignment)
{
    return address >= kGrSystemVa && address < kGrVideoVa &&
           !(address & (alignment - 1)) && bytes <= kGrVideoVa - address;
}

uint64_t pixel_bytes(uint32_t pitch, uint32_t width, uint32_t height)
{
    return uint64_t(height - 1) * pitch + width * 4;
}

bool video_extent(uint64_t address, uint64_t bytes)
{
    return address >= kGrVideoVa && address < kVideoEnd && bytes <= kVideoEnd - address;
}

bool overlaps(uint64_t first, uint64_t first_bytes, uint64_t second, uint64_t second_bytes)
{
    return first < second + second_bytes && second < first + first_bytes;
}

bool drawable(uint64_t address, uint64_t bytes, uint32_t pitch, uint32_t width, uint64_t program)
{
    return !((address | pitch) & 3) && pitch >= width * 4 && video_extent(address, bytes) &&
           !overlaps(address, bytes, program, kPixelProgramBytes);
}

bool valid_job(const PixelDispatch &job, uint64_t program)
{
    if (!job.width || !job.height || job.width > 8192 || job.height > 8192 || job.swap_red_blue > 1)
        return false;
    const uint64_t target_bytes = pixel_bytes(job.target_pitch, job.width, job.height);
    if (!drawable(job.target, target_bytes, job.target_pitch, job.width, program))
        return false;
    if (job.operation == G2D_OP_FILL) return !job.mode && !job.swap_red_blue && !job.copy_shift;
    if (job.operation == G2D_OP_BLIT)
    {
        if (job.mode > G2D_COPY_RGB_OPAQUE || job.threshold > 255) return false;
    }
    else if (job.operation != G2D_OP_COMPOSITE || job.mode > G2D_BLEND_LEGACY_PEEK_RESOLVE)
        return false;

    const uint64_t source_bytes = pixel_bytes(job.source_pitch, job.width, job.height);
    if (!drawable(job.source, source_bytes, job.source_pitch, job.width, program))
        return false;
    if (job.copy_shift || job.source == job.target) return valid_aliased_copy(job);
    return !overlaps(job.source, source_bytes, job.target, target_bytes);
}

template <uint32_t bit, uint32_t width>
void field(uint32_t (&qmd)[kPixelQmdWords], uint32_t value)
{
    static_assert(bit / 32 < kPixelQmdWords && bit % 32 + width <= 32);
    qmd[bit / 32] |= value << (bit % 32);
}

template <uint32_t bank>
void constant_bank(uint32_t (&qmd)[kPixelQmdWords], uint64_t address, uint32_t bytes)
{
    field<1344 + bank * 64, 32>(qmd, uint32_t(address >> 6));
    field<1376 + bank * 64, 19>(qmd, uint32_t(address >> 38));
    field<1395 + bank * 64, 13>(qmd, (bytes + 15) >> 4);
    field<1856 + bank * 4, 1>(qmd, 1); // CONSTANT_BUFFER_VALID
    field<1859 + bank * 4, 1>(qmd, 1); // CONSTANT_BUFFER_INVALIDATE
}

void initialize_slot(PixelSlot &slot, uint64_t gpu_address, const PixelDispatch &job, uint32_t parameter_offset)
{
    memset(&slot, 0, sizeof(slot));
    slot.arguments = job;
    const uint64_t arguments = gpu_address + __builtin_offsetof(PixelSlot, arguments);
    memcpy(reinterpret_cast<uint8_t *>(slot.bank0) + parameter_offset, &arguments, sizeof(arguments));
}

void populate_blackwell_slot(PixelSlot &slot, uint64_t gpu_address, uint64_t program, const PixelDispatch &job,
                             uint64_t next, PixelCompletion completion)
{
    initialize_slot(slot, gpu_address, job, kPixelParameterOffset);
    slot.bank0[188] = uint32_t(kSharedVa);
    slot.bank0[189] = uint32_t(kSharedVa >> 32);
    slot.bank0[190] = uint32_t(kLocalVa);
    slot.bank0[191] = uint32_t(kLocalVa >> 32);
    slot.bank0[223] = 0xfffdc0;

    auto &qmd = slot.qmd;
    field<144, 6>(qmd, 63); // QMD_GROUP_ID
    field<151, 3>(qmd, 2);  // QMD_TYPE_GRID_CTA
    field<448, 8>(qmd, 0xa4); // GB20x SASS version for the SM120 program
    field<456, 2>(qmd, 3); // API-visible call limit disabled, indexed sampler
    field<468, 4>(qmd, 5); // QMD major version
    field<472, 6>(qmd, 0x3f); // Invalidate texture, shader and constant caches
    field<624, 2>(qmd, 1); // CWD_MEMBAR_TYPE_L1_SYSMEMBAR before successors
    field<1024, 32>(qmd, uint32_t(program >> 4));
    field<1056, 21>(qmd, uint32_t(program >> 36));
    field<1077, 9>(qmd, (sizeof(kPixelText) + 255) >> 8);
    field<1088, 16>(qmd, kPixelThreadsX);
    field<1104, 16>(qmd, kPixelThreadsY);
    field<1120, 8>(qmd, 1);
    field<1128, 9>(qmd, kPixelRegisters);
    field<1137, 5>(qmd, 1); // One barrier slot reserved by the context
    field<1152, 11>(qmd, 0x400 >> 7); // Driver shared-memory reservation, no user shared memory
    field<1163, 6>(qmd, 9); // 32 KiB minimum SM configuration
    field<1169, 6>(qmd, 0x1a);
    field<1175, 6>(qmd, 9);
    field<1248, 32>(qmd, (job.width + kPixelThreadsX - 1) / kPixelThreadsX);
    field<1280, 16>(qmd, (job.height + kPixelThreadsY - 1) / kPixelThreadsY);
    field<1312, 16>(qmd, 1);
    field<1888, 32>(qmd, uint32_t(program >> 8));
    field<1920, 17>(qmd, uint32_t(program >> 40));
    constant_bank<0>(qmd, gpu_address + __builtin_offsetof(PixelSlot, bank0), kPixelBank0Bytes);
    constant_bank<2>(qmd, program + kPixelBank2Offset, sizeof(kPixelBank2));

    if (next)
    {
        field<336, 1>(qmd, 1); // DEPENDENT_QMD0_ENABLE
        field<337, 3>(qmd, 1); // QMD_SCHEDULE
        field<340, 1>(qmd, 1); // Prefetch successor descriptor
        field<384, 32>(qmd, uint32_t(next >> 8));
    }
    else
    {
        field<288, 1>(qmd, 1); // Release slot 0 enabled
        field<289, 2>(qmd, 1); // One 32-bit word
        field<291, 1>(qmd, 1); // Flush system-visible pixels before release
        field<480, 32>(qmd, uint32_t(completion.address));
        field<512, 25>(qmd, uint32_t(completion.address >> 32));
        field<544, 32>(qmd, completion.value);
    }
}

template <uint32_t bank>
void legacy_constant_bank(uint32_t (&qmd)[kPixelQmdWords], uint64_t address, uint32_t bytes)
{
    field<640 + bank, 1>(qmd, 1);
    field<1024 + bank * 64, 32>(qmd, uint32_t(address));
    field<1056 + bank * 64, 17>(qmd, uint32_t(address >> 32));
    field<1074 + bank * 64, 1>(qmd, 1); // Invalidate the descriptor's bank on each launch.
    field<1075 + bank * 64, 13>(qmd, (bytes + 15) >> 4);
}

void populate_legacy_grid(uint32_t (&qmd)[kPixelQmdWords], uint64_t program, const PixelDispatch &job,
                          uint32_t registers, uint32_t max_shared_configuration)
{
    field<128, 6>(qmd, 63); // QMD_GROUP_ID
    field<134, 1>(qmd, 1); // SM_GLOBAL_CACHING_ENABLE
    field<186, 6>(qmd, 0x3f); // Invalidate texture, shader, instruction and constant caches.
    field<368, 2>(qmd, 1); // CWD_MEMBAR_TYPE_L1_SYSMEMBAR
    field<378, 1>(qmd, 1); // No API-visible call limit for this stackless program.
    field<384, 32>(qmd, (job.width + kPixelThreadsX - 1) / kPixelThreadsX);
    field<416, 16>(qmd, (job.height + kPixelThreadsY - 1) / kPixelThreadsY);
    field<448, 16>(qmd, 1);
    // The program has no shared or local allocation.
    field<562, 6>(qmd, 3);
    field<569, 6>(qmd, max_shared_configuration);
    field<592, 16>(qmd, kPixelThreadsX);
    field<608, 16>(qmd, kPixelThreadsY);
    field<624, 16>(qmd, 1);
    field<648, 9>(qmd, registers);
    field<657, 6>(qmd, 3);
    field<1536, 32>(qmd, uint32_t(program));
    field<1568, 17>(qmd, uint32_t(program >> 32));
}

void populate_turing_slot(PixelSlot &slot, uint64_t gpu_address, uint64_t program, const PixelDispatch &job,
                           uint64_t next, PixelCompletion completion)
{
    initialize_slot(slot, gpu_address, job, kTuringPixelParameterOffset);
    auto &qmd = slot.qmd;
    populate_legacy_grid(qmd, program, job, kTuringPixelRegisters, 17); // 64 KiB shared configuration
    field<576, 4>(qmd, 2); // QMD v2.2
    field<580, 4>(qmd, 2);
    legacy_constant_bank<0>(qmd, gpu_address + __builtin_offsetof(PixelSlot, bank0), kTuringPixelBank0Bytes);
    legacy_constant_bank<2>(qmd, program + kPixelBank2Offset, sizeof(kTuringPixelBank2));

    if (next)
    {
        field<480, 32>(qmd, uint32_t(next >> 8));
        // Dispatch the next grid after completion using its own descriptor.
        field<141, 2>(qmd, 3);
    }
    else
    {
        field<138, 1>(qmd, 1); // SEMAPHORE_RELEASE_ENABLE0
        field<366, 1>(qmd, 1); // RELEASE_MEMBAR_TYPE_FE_SYSMEMBAR before CE readback
        field<736, 32>(qmd, uint32_t(completion.address));
        field<768, 8>(qmd, uint32_t(completion.address >> 32));
        field<799, 1>(qmd, 1); // One 32-bit word
        field<800, 32>(qmd, completion.value);
    }
}

void populate_qmd3_slot(PixelSlot &slot, uint64_t gpu_address, uint64_t program, const PixelDispatch &job,
                         uint64_t next, PixelCompletion completion, bool ampere)
{
    initialize_slot(slot, gpu_address, job, kAdaPixelParameterOffset);
    auto &qmd = slot.qmd;
    populate_legacy_grid(qmd, program, job, ampere ? kAmperePixelRegisters : kAdaPixelRegisters, 25);
    field<580, 4>(qmd, 3); // QMD major version
    legacy_constant_bank<0>(qmd, gpu_address + __builtin_offsetof(PixelSlot, bank0), kAdaPixelBank0Bytes);
    legacy_constant_bank<2>(qmd, program + kPixelBank2Offset, ampere ? sizeof(kAmperePixelBank2) : sizeof(kAdaPixelBank2));

    if (next)
    {
        field<480, 32>(qmd, uint32_t(next >> 8));
        field<512, 1>(qmd, 1); // DEPENDENT_QMD0_ENABLE
        field<513, 3>(qmd, 3); // Invalidate, copy and schedule the successor in order.
    }
    else
    {
        field<768, 32>(qmd, uint32_t(completion.address));
        field<800, 8>(qmd, uint32_t(completion.address >> 32));
        field<819, 1>(qmd, 1); // RELEASE0_MEMBAR_TYPE_FE_SYSMEMBAR
        field<823, 1>(qmd, 1); // RELEASE0_ENABLE
        field<830, 2>(qmd, 1); // One 32-bit word
        field<832, 32>(qmd, completion.value);
    }
}
} // namespace

void initialize_pixel_program(void *storage, GspArchitecture architecture)
{
    memset(storage, 0, kPixelProgramBytes);
    auto *bank2 = static_cast<uint8_t *>(storage) + kPixelBank2Offset;
    switch (architecture)
    {
    case GspArchitecture::Turing:
        memcpy(storage, kTuringPixelText, sizeof(kTuringPixelText));
        memcpy(bank2, kTuringPixelBank2, sizeof(kTuringPixelBank2));
        break;
    case GspArchitecture::Ampere:
        memcpy(storage, kAmperePixelText, sizeof(kAmperePixelText));
        memcpy(bank2, kAmperePixelBank2, sizeof(kAmperePixelBank2));
        break;
    case GspArchitecture::Ada:
        memcpy(storage, kAdaPixelText, sizeof(kAdaPixelText));
        memcpy(bank2, kAdaPixelBank2, sizeof(kAdaPixelBank2));
        break;
    case GspArchitecture::Blackwell:
        memcpy(storage, kPixelText, sizeof(kPixelText));
        memcpy(bank2, kPixelBank2, sizeof(kPixelBank2));
        break;
    }
}

G2DStatus encode_pixel_batch(PixelSlot *slots, uint64_t gpu_slots, uint64_t gpu_program,
                             const PixelDispatch *jobs, uint32_t count, PixelCompletion completion,
                             uint32_t (&push)[kComputePushWords], GspArchitecture architecture)
{
    if (!slots || !jobs || !count || count > G2D_MAX_COMMANDS || !completion.value ||
        !system_extent(gpu_slots, count * sizeof(PixelSlot), alignof(PixelSlot)) ||
        (gpu_program & 255) || !video_extent(gpu_program, kPixelProgramBytes) ||
        !system_extent(completion.address, sizeof(uint32_t), alignof(uint32_t)))
        return G2D_INVALID;
    const uint64_t slots_end = gpu_slots + count * sizeof(PixelSlot);
    if (completion.address >= gpu_slots && completion.address < slots_end)
        return G2D_INVALID;
    for (uint32_t i = 0; i < count; ++i)
        if (!valid_job(jobs[i], gpu_program)) return G2D_UNSUPPORTED;

    const bool turing = architecture == GspArchitecture::Turing;
    const bool blackwell = architecture == GspArchitecture::Blackwell;
    for (uint32_t i = 0; i < count; ++i)
    {
        const uint64_t address = gpu_slots + i * sizeof(PixelSlot);
        const uint64_t next = i + 1 == count ? 0 : address + sizeof(PixelSlot);
        if (turing)
            populate_turing_slot(slots[i], address, gpu_program, jobs[i], next, completion);
        else if (!blackwell)
            populate_qmd3_slot(slots[i], address, gpu_program, jobs[i], next, completion,
                                 architecture == GspArchitecture::Ampere);
        else
            populate_blackwell_slot(slots[i], address, gpu_program, jobs[i], next, completion);
    }
    push[0] = method(kSetObject, 1);
    push[1] = compute_object_class(architecture);
    push[2] = method(kLocalWindow, 2);
    push[3] = uint32_t(kLocalVa >> 32);
    push[4] = uint32_t(kLocalVa);
    push[5] = method(kSharedWindow, 2);
    push[6] = uint32_t(kSharedVa >> 32);
    push[7] = uint32_t(kSharedVa);
    push[8] = method(kQmdAddress, 1);
    push[9] = uint32_t(gpu_slots >> 8);
    push[10] = method(turing ? kTuringSchedule : kScheduleAction, 1);
    push[11] = blackwell ? 9 : 3;
    return G2D_OK;
}
} // namespace gpu::nvidia

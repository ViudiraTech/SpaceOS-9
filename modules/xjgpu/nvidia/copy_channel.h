// Copy-engine channel ownership shared by diagnostics and the G2D renderer.
#pragma once

#include "boot.h"
#include "copy_engine.h"

namespace gpu::nvidia {
inline constexpr uint32_t kCopyStagingBytes = 768 * 1024;

struct CopyStaging
{
    uint64_t gpu_va;
    uint32_t bytes;
    uint8_t *data{};
    const GpuDmaBuffer *chunks{};

    // Callers bound all rows by bytes. These copies split a crossing row at
    // the CPU mapping boundary while the CE uses a single virtual range.
    void write(uint32_t offset, const uint8_t *source, uint32_t length) const;
    void read(uint8_t *target, uint32_t offset, uint32_t length) const;

private:
    uint8_t *span(uint32_t offset, uint32_t &length) const;
};

// One dedicated CE channel and one in-flight GPFIFO entry. The boot worker
// owns it until admission. After registration only the G2D executor uses it.
class CopyChannel
{
public:
    BootResult open(const BootRegisters &io, GspSession &session, uint64_t video_bytes,
                    uint32_t arena_alignment = kPageBytes, CopyPages scanout = {}, uint64_t transfer_bytes = 0);
    BootResult close();
    CopyBatch begin_batch();
    BootResult submit(CopyBatch &batch);
    BootResult submit_and_wait(CopyBatch &batch, bool scanout = false);
    BootResult poll();
    BootResult wait();

    uint8_t *staging() const;
    uint64_t staging_va() const;
    CopyStaging transfer_buffer() const;
    BootResult output_binding() const;
    uint32_t engine() const { return engine_; }
    uint32_t runlist() const { return runlist_; }
    uint64_t video_bytes() const { return video_.bytes; }
    CopyPages video_pages() const { return video_; }
    bool usable() const { return active_ && failure_.status == G2D_OK && session_->can_submit(); }
    bool pending() const { return pending_ != 0; }
    bool published() const { return published_; }

private:
    bool allocate_transfer(uint32_t bytes);
    void release_transfer();
    void release_dma();
    BootResult stop_client();
    BootResult submit(CopyBatch &batch, const uint64_t *started, bool scanout);
    BootResult wait_from(uint64_t started);

    BootRegisters io_{};
    GspSession *session_{};
    GpuDmaBuffer tables_{}, memory_{}, userd_{}, methods_{};
    GpuDmaBuffer transfer_[kMaxCopyTransferChunks]{};
    uint32_t transfer_bytes_{}, transfer_count_{};
    BootResult failure_{"copy-channel", G2D_OK};
    CopyPages video_{};
    uint32_t engine_{}, runlist_{}, token_{}, put_{}, next_{}, pending_{};
    bool active_{}, client_{}, published_{};
};
} // namespace gpu::nvidia

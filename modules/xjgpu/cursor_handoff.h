#pragma once

#include <stdint.h>

namespace gpu {
// Main thread: allow/frame_started/frame_ready/presented.
// Single input thread: separate. Queries may run on either thread.
// No pointer, device lifetime, or framebuffer storage crosses this handoff.
class CursorHandoff
{
  public:
    void allow(bool value) { __atomic_store_n(&allowed_, value, __ATOMIC_RELEASE); }
    bool allowed() const { return __atomic_load_n(&allowed_, __ATOMIC_ACQUIRE); }
    bool has_frame() const { return __atomic_load_n(&has_frame_, __ATOMIC_ACQUIRE); }
    void request_software_retirement() { __atomic_add_fetch(&software_epoch_, 1ULL, __ATOMIC_ACQ_REL); }
    uint64_t software_epoch() const { return __atomic_load_n(&software_epoch_, __ATOMIC_ACQUIRE); }
    void acknowledge_software(uint64_t epoch) { __atomic_store_n(&software_ack_, epoch, __ATOMIC_RELEASE); }
    bool software_retired() const
    {
        const uint64_t epoch = software_epoch();
        return epoch && __atomic_load_n(&software_ack_, __ATOMIC_ACQUIRE) == epoch;
    }

    void separate(bool value)
    {
        // Publish a fresh epoch even when leaving the native plane. An old
        // full-frame completion can never enable a newly admitted cursor.
        __atomic_add_fetch(&epoch_, 1ULL, __ATOMIC_ACQ_REL);
        __atomic_store_n(&separated_, value, __ATOMIC_RELEASE);
    }

    void frame_started()
    {
        frame_epoch_ = __atomic_load_n(&separated_, __ATOMIC_ACQUIRE)
                           ? __atomic_load_n(&epoch_, __ATOMIC_ACQUIRE) : 0;
    }

    void frame_ready(uint64_t generation, bool complete)
    {
        // Separation may occur while a private scene is already rendering.
        // Only a full scene begun after separation proves the old cursor gone.
        if (complete && frame_epoch_ && frame_epoch_ == __atomic_load_n(&epoch_, __ATOMIC_ACQUIRE) &&
            __atomic_load_n(&separated_, __ATOMIC_ACQUIRE) && clear_epoch_ != frame_epoch_)
        {
            clear_generation_ = generation;
            clear_epoch_ = frame_epoch_;
        }
    }

    void presented(uint64_t generation)
    {
        __atomic_store_n(&has_frame_, true, __ATOMIC_RELEASE);
        if (clear_epoch_ && generation >= clear_generation_)
            __atomic_store_n(&visible_epoch_, clear_epoch_, __ATOMIC_RELEASE);
    }

    bool visible() const
    {
        return allowed() && __atomic_load_n(&separated_, __ATOMIC_ACQUIRE) &&
               __atomic_load_n(&visible_epoch_, __ATOMIC_ACQUIRE) == __atomic_load_n(&epoch_, __ATOMIC_ACQUIRE);
    }

  private:
    bool allowed_{}, has_frame_{}, separated_{};
    uint64_t epoch_{}, visible_epoch_{};
    // A visit already in flight when the device retired keeps its old
    // epoch and cannot authorize reuse of the cursor backend.
    uint64_t software_epoch_{}, software_ack_{};
    // Owned exclusively by the display worker.
    uint64_t frame_epoch_{}, clear_epoch_{}, clear_generation_{};
};
} // namespace gpu

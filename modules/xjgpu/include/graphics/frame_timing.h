#pragma once

#include <stdint.h>

namespace gpu {
struct IntelBatchTime
{
    uint64_t generation{}, sequence{}, began_ns{}, accepted_ns{}, first_poll_ns{}, done_ns{};
    uint32_t operations{}, words{}, polls{};
    int32_t status{};
    // Module-private workload/ordering metadata; not a provider/kernel ABI.
    uint64_t core_sequence{}, pixels{};
    uint32_t group{}, groups{};
};

// One device-executor producer, one graphics-worker consumer. Release/acquire
// publishes whole records; a full buffer drops new records without blocking.
class IntelBatchTimes {
  public:
    void push(const IntelBatchTime &sample)
    {
        const uint32_t head = __atomic_load_n(&head_, __ATOMIC_RELAXED);
        const uint32_t next = (head + 1) % kRecords;
        if (next == __atomic_load_n(&tail_, __ATOMIC_ACQUIRE))
        {
            __atomic_add_fetch(&dropped_, 1ULL, __ATOMIC_RELAXED);
            return;
        }
        records_[head] = sample;
        __atomic_store_n(&head_, next, __ATOMIC_RELEASE);
    }

    bool pop(IntelBatchTime &sample)
    {
        const uint32_t tail = __atomic_load_n(&tail_, __ATOMIC_RELAXED);
        if (tail == __atomic_load_n(&head_, __ATOMIC_ACQUIRE)) return false;
        sample = records_[tail];
        __atomic_store_n(&tail_, (tail + 1) % kRecords, __ATOMIC_RELEASE);
        return true;
    }

    uint64_t take_dropped() { return __atomic_exchange_n(&dropped_, 0ULL, __ATOMIC_RELAXED); }

  private:
    static constexpr uint32_t kRecords = 128;
    IntelBatchTime records_[kRecords]{};
    uint32_t head_{}, tail_{};
    uint64_t dropped_{};
};
} // namespace gpu

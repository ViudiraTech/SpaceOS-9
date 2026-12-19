#pragma once

#include <graphics/accel2d.h>

namespace gpu::nvidia {
inline constexpr uint32_t kPageBytes = 4096;
inline constexpr uint32_t kGspQueueBytes = 0x40000;
inline constexpr uint32_t kGspQueueEntries = kGspQueueBytes / kPageBytes - 1;
inline constexpr uint32_t kGspQueueMaxElements = 16;

struct GspRpcResponse
{
    uint32_t function, result, payload_bytes;
    uint32_t sequence{};
    uint32_t private_result{};
    // Host storage, valid until the next receive.
    uint32_t *payload{};
};

class GspQueue
{
public:
    using ReceiveStorage = uint32_t[kGspQueueMaxElements * kPageBytes / sizeof(uint32_t)];

    void initialize(void *commands, void *status, ReceiveStorage &storage);
    // Asynchronous startup messages use zero. Synchronous requests have a
    // separate sequence space from the envelope shared by every queue entry.
    G2DStatus send(uint32_t function, const void *payload, uint32_t bytes, uint32_t *request_sequence = nullptr);
    // Return a checksum-verified copy. PENDING is an empty ring. BUSY means
    // an old record is still at the cursor awaiting a verified successor.
    G2DStatus receive(GspRpcResponse &response);

private:
    G2DStatus receive_once(GspRpcResponse &response);
    uint8_t *commands_{}, *status_{};
    uint32_t *snapshot_{};
    uint32_t tx_sequence_{}, rx_sequence_{}, rpc_sequence_{}, rx_history_{};
};
} // namespace gpu::nvidia

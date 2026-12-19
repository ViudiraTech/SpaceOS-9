#include "gsp_queue.h"

#include <graphics/gpu_platform.h>

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);
extern "C" void *memset(void *, int, __SIZE_TYPE__);

namespace gpu::nvidia {
namespace {
// GSP 570.190 non-confidential RPC layout. Each ring puts its peer's
// read cursor after its own transmit header (MSGQ_FLAGS_SWAP_RX).
struct TxHeader
{
    uint32_t version, size, message_size, count, write, flags, rx_offset, entry_offset;
};

struct RpcHeader
{
    uint32_t version, signature, length, function, result, private_result, sequence, reserved;
};

struct GspPacket
{
    uint8_t auth_tag[16], aad[16];
    uint32_t checksum, sequence, elements, reserved;
    RpcHeader rpc;
};

static_assert(sizeof(TxHeader) == 32 && sizeof(RpcHeader) == 32 &&
              sizeof(GspPacket) == 80 && __builtin_offsetof(GspPacket, rpc) == 48);

constexpr uint32_t kVersion = 3U << 24, kSignature = 0x43505256;
constexpr uint32_t kSwapRx = 1, kResultPending = 0xffffffff;
constexpr uint32_t kReceiveAttempts = 3;
constexpr uint64_t kReceiveRetryNs = 50000;

uint8_t *entry(uint8_t *ring, uint32_t index)
{
    return ring + (index + 1) * kPageBytes;
}

uint32_t *read_cursor(uint8_t *peer)
{
    return reinterpret_cast<uint32_t *>(peer + sizeof(TxHeader));
}

uint32_t advance(uint32_t cursor, uint32_t count)
{
    return (cursor + count) % kGspQueueEntries;
}

uint32_t queued(uint32_t read, uint32_t write)
{
    return advance(write, kGspQueueEntries - read);
}

uint32_t element_count(uint32_t bytes)
{
    return (bytes + kPageBytes - 1) / kPageBytes;
}

uint32_t xor_words(const void *data, uint32_t bytes)
{
    const auto *input = static_cast<const uint8_t *>(data);
    uint32_t result = 0;
    for (uint32_t i = 0; i < bytes; ++i)
        result ^= uint32_t(input[i]) << ((i & 3) * 8);
    return result;
}

uint32_t read_packet(uint8_t *ring, uint32_t index, uint32_t available, GspPacket &packet, void *payload)
{
    constexpr uint32_t prefix = __builtin_offsetof(GspPacket, rpc);
    memcpy(&packet, entry(ring, index), sizeof(packet));
    if (packet.rpc.version != kVersion || packet.rpc.signature != kSignature ||
        packet.rpc.length < sizeof(RpcHeader) || packet.rpc.length > kGspQueueMaxElements * kPageBytes - prefix)
        return 0;
    const uint32_t elements = element_count(prefix + packet.rpc.length);
    if (packet.elements != elements || elements > available) return 0;

    // Validate exactly the header and payload the host will use. The device's
    // DMA can still be filling a slot even after its write cursor is visible.
    const uint32_t payload_bytes = packet.rpc.length - sizeof(RpcHeader);
    uint32_t remaining = payload_bytes;
    auto *output = static_cast<uint8_t *>(payload);
    for (uint32_t i = 0; remaining; ++i)
    {
        const uint32_t offset = i ? 0 : sizeof(GspPacket);
        const uint32_t bytes = remaining < kPageBytes - offset ? remaining : kPageBytes - offset;
        memcpy(output, entry(ring, advance(index, i)) + offset, bytes);
        output += bytes;
        remaining -= bytes;
    }
    const uint32_t checksum = xor_words(&packet, sizeof(packet)) ^ xor_words(payload, payload_bytes);
    return checksum ? 0 : elements;
}
} // namespace

void GspQueue::initialize(void *commands, void *status, ReceiveStorage &storage)
{
    commands_ = static_cast<uint8_t *>(commands);
    status_ = static_cast<uint8_t *>(status);
    snapshot_ = storage;
    tx_sequence_ = rx_sequence_ = rpc_sequence_ = rx_history_ = 0;
    memset(commands_, 0, kGspQueueBytes);
    memset(status_, 0, kGspQueueBytes);
    const TxHeader initial{0, kGspQueueBytes, kPageBytes, kGspQueueEntries, 0, kSwapRx, sizeof(TxHeader), kPageBytes};
    memcpy(commands_, &initial, sizeof(initial));
}

G2DStatus GspQueue::send(uint32_t function, const void *payload, uint32_t bytes, uint32_t *request_sequence)
{
    if (!commands_ || !function || (bytes && !payload) ||
        bytes > kGspQueueMaxElements * kPageBytes - sizeof(GspPacket))
        return G2D_INVALID;
    auto *const header = reinterpret_cast<TxHeader *>(commands_);
    const uint32_t write = __atomic_load_n(&header->write, __ATOMIC_RELAXED);
    const uint32_t read = __atomic_load_n(read_cursor(status_), __ATOMIC_ACQUIRE);
    if (read >= kGspQueueEntries || write >= kGspQueueEntries) return G2D_DEVICE_LOST;
    const uint32_t elements = element_count(sizeof(GspPacket) + bytes);
    if (elements >= kGspQueueEntries - queued(read, write)) return G2D_BUSY;

    GspPacket packet{};
    packet.sequence = tx_sequence_++;
    packet.elements = elements;
    packet.rpc = {kVersion, kSignature, uint32_t(sizeof(RpcHeader)) + bytes, function,
                  kResultPending, kResultPending, request_sequence ? rpc_sequence_++ : 0, 0};
    packet.checksum = xor_words(&packet, sizeof(packet)) ^ xor_words(payload, bytes);

    const auto *input = static_cast<const uint8_t *>(payload);
    for (uint32_t i = 0; i < elements; ++i)
    {
        uint8_t *output = entry(commands_, advance(write, i));
        const uint32_t prefix = i == 0 ? sizeof(packet) : 0;
        const uint32_t copied = bytes < kPageBytes - prefix ? bytes : kPageBytes - prefix;
        if (prefix) memcpy(output, &packet, prefix);
        if (copied)
        {
            memcpy(output + prefix, input, copied);
            input += copied;
            bytes -= copied;
        }
        memset(output + prefix + copied, 0, kPageBytes - prefix - copied);
    }
    __atomic_store_n(&header->write, advance(write, elements), __ATOMIC_RELEASE);
    if (request_sequence) *request_sequence = packet.rpc.sequence;
    return G2D_OK;
}

G2DStatus GspQueue::receive(GspRpcResponse &response)
{
    if (!status_) return G2D_INVALID;
    // The producer's cursor and record DMA can become visible separately.
    // Reacquire the message before declaring a partial or corrupt read fatal.
    for (uint32_t attempt = 0; attempt < kReceiveAttempts; ++attempt)
    {
        __atomic_thread_fence(__ATOMIC_SEQ_CST);
        const auto result = receive_once(response);
        if (result != G2D_DEVICE_LOST) return result;
        if (attempt + 1 < kReceiveAttempts) gpu_sleep_ns(kReceiveRetryNs);
    }
    return G2D_DEVICE_LOST;
}

G2DStatus GspQueue::receive_once(GspRpcResponse &response)
{
    auto *const header = reinterpret_cast<const TxHeader *>(status_);
    const uint32_t write = __atomic_load_n(&header->write, __ATOMIC_ACQUIRE);
    uint32_t *const cursor = read_cursor(commands_);
    uint32_t read = __atomic_load_n(cursor, __ATOMIC_RELAXED);
    if (read >= kGspQueueEntries || write >= kGspQueueEntries) return G2D_DEVICE_LOST;
    if (write == read) return G2D_PENDING;
    if (header->entry_offset != kPageBytes || header->version != 0 || header->size != kGspQueueBytes ||
        header->message_size != kPageBytes || header->count != kGspQueueEntries ||
        header->flags != kSwapRx || header->rx_offset != sizeof(TxHeader))
        return G2D_DEVICE_LOST;

    GspPacket packet;
    uint32_t elements, available = queued(read, write);
    bool replay = false;
    for (;;)
    {
        elements = read_packet(status_, read, available, packet, snapshot_);
        if (!elements) return replay ? G2D_BUSY : G2D_DEVICE_LOST;
        const uint32_t age = rx_sequence_ - packet.sequence;
        if (!age) break;
        if (age > rx_history_) return G2D_DEVICE_LOST;
        // Firmware can repeat a completed record. Leave the shared cursor in
        // place until a complete successor proves this is a duplicate and
        // not the old contents of a slot whose DMA has yet to arrive.
        if (elements == available) return G2D_BUSY;
        replay = true;
        read = advance(read, elements);
        available -= elements;
    }

    const uint32_t payload_bytes = packet.rpc.length - sizeof(RpcHeader);
    response = {packet.rpc.function, packet.rpc.result, payload_bytes, packet.rpc.sequence,
                packet.rpc.private_result, snapshot_};
    ++rx_sequence_;
    if (rx_history_ < kGspQueueEntries) ++rx_history_;
    // Order our DMA reads before letting the device reuse those elements.
    __atomic_store_n(cursor, advance(read, elements), __ATOMIC_RELEASE);
    return G2D_OK;
}
} // namespace gpu::nvidia

// NVIDIA R570 firmware wire layouts shared by the copy and graphics channels.
#pragma once

#include "boot.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu::nvidia {
inline constexpr uint32_t kAllocate = 103, kControl = 76, kSetPageDirectory = 54;
inline constexpr uint32_t kRmBusyRetry = 0x03; // R570 NV_ERR_BUSY_RETRY.
inline constexpr uint32_t kRmNoMemory = 0x51; // R570 NV_ERR_NO_MEMORY.
inline constexpr uint32_t kFifoDevices = 0x20801112, kMethodBufferBytes = 0x20802a08;
inline constexpr uint32_t kBind = 0xa06f0104, kSchedule = 0xa06f0103, kGetSubmitToken = 0xc36f0108;
inline constexpr uint32_t kClassRoot = 0, kClassDevice = 0x80, kClassVas = 0x90f1, kClassVideoMemory = 0x40;
inline constexpr uint32_t kFifoEntries = 32, kChannelsPerUserdPage = 8;
inline constexpr uint32_t kSystemAperture = 1, kVideoAperture = 2;
inline constexpr uint32_t kFifoDevicePageEntries = 32, kFifoMaxDevices = 256;

constexpr uint32_t channel_submit_token(GspArchitecture architecture, uint32_t runlist, uint32_t channel)
{
    return (architecture == GspArchitecture::Blackwell ? 1U << 30 : 0) | (runlist << 16) | channel;
}

struct AllocationHeader
{
    uint32_t client, parent, handle, object_class, status, params_bytes, flags, reserved;
};

struct ControlHeader
{
    uint32_t client, object, command, status, params_bytes, flags;
};

struct RootParams
{
    uint32_t client, pid;
    char name[100];
    uint64_t platform_pid;
};

struct DeviceParams
{
    uint32_t instance, share, target_client, target_device, flags, reserved;
    uint64_t va_size, internal_start, internal_limit;
    uint32_t va_mode, reserved2;
};

struct VasParams
{
    uint32_t index, flags;
    uint64_t size, internal_start, internal_limit;
    uint32_t big_page, reserved;
    uint64_t base;
};

struct VideoAllocation
{
    uint32_t owner, type, flags, width, height, pitch, attr, attr2, format, compression, zcull, reserved;
    uint64_t low, high, size, alignment, offset, limit, address;
    uint32_t ctag, vas, internal_flags, tag, numa_node, reserved2;
};

struct MemoryDescriptor
{
    uint64_t base, bytes;
    uint32_t aperture, cache;
};

struct ChannelParams
{
    uint32_t error, object_buffer;
    uint64_t gpfifo;
    uint32_t entries, flags, context_share, vas, userd_handles[8];
    uint64_t userd_offsets[8];
    uint32_t engine, channel_id, subdevice_mask, ecc;
    MemoryDescriptor instance, userd, ramfc, methods;
    uint32_t physical_group, internal_flags;
    uint8_t optional[120];
};

struct PageDirectory
{
    uint64_t physical;
    uint32_t entries, flags, vas, channel, subdevice, pasid;
};

struct SetPageDirectoryRpc
{
    uint32_t client, device, pasid, reserved;
    PageDirectory params;
};

struct DeviceTable
{
    uint32_t base, count;
    uint8_t more, reserved[3];
    struct Entry
    {
        uint32_t data[16];
        uint8_t dma_info_and_name[36];
    } entries[kFifoDevicePageEntries];
};

struct FifoTopology
{
    struct Route
    {
        uint32_t engine_type, runlist;
        bool host_driven;
    } routes[kFifoMaxDevices];
    uint32_t count{};
};

static_assert(sizeof(AllocationHeader) == 32 && sizeof(ControlHeader) == 24);
static_assert(sizeof(RootParams) == 120 && sizeof(DeviceParams) == 56 && sizeof(VasParams) == 48);
static_assert(sizeof(VideoAllocation) == 128 && __builtin_offsetof(VideoAllocation, offset) == 80);
static_assert(sizeof(ChannelParams) == 368 && __builtin_offsetof(ChannelParams, instance) == 144);
static_assert(__builtin_offsetof(ChannelParams, internal_flags) == 244);
static_assert(sizeof(MemoryDescriptor) == 24 && sizeof(PageDirectory) == 32);
static_assert(sizeof(SetPageDirectoryRpc) == 48 && __builtin_offsetof(SetPageDirectoryRpc, params) == 16);
static_assert(sizeof(DeviceTable) == 3212 && __builtin_offsetof(DeviceTable, entries) == 12);

class GspRm
{
public:
    GspRm(GspSession &session, const BootRegisters &io, uint32_t client)
        : session_(session), io_(io), client_(client) {}

    BootResult allocate(const char *stage, uint32_t parent, uint32_t handle, uint32_t object_class,
                        void *params = nullptr, uint32_t bytes = 0, bool output = false)
    {
        return exchange(stage, kAllocate, AllocationHeader{client_, parent, handle, object_class, 0, bytes, 0, 0},
                        params, output);
    }

    BootResult control(const char *stage, uint32_t client, uint32_t object, uint32_t command,
                       void *params, uint32_t bytes, bool output = false)
    {
        return exchange(stage, kControl, ControlHeader{client, object, command, 0, bytes, 0}, params, output);
    }

    BootResult fifo_topology(const char *stage, FifoTopology &topology)
    {
        topology.count = 0;
        uint32_t count = 0;
        for (uint32_t base = 0; base < kFifoMaxDevices; base += kFifoDevicePageEntries)
        {
            DeviceTable page{};
            page.base = base;
            const BootResult result = control(stage, session_.internal_client, session_.internal_subdevice,
                                              kFifoDevices, &page, sizeof(page), true);
            if (result.status != G2D_OK) return result;
            if (page.count > kFifoDevicePageEntries)
                return {stage, G2D_DEVICE_LOST, page.count, nullptr, true};
            for (uint32_t i = 0; i < page.count; ++i)
            {
                constexpr uint32_t kRmEngineType = 2, kRunlist = 3, kHostDrivenEngine = 12;
                const auto &data = page.entries[i].data;
                topology.routes[count++] = {data[kRmEngineType], data[kRunlist], data[kHostDrivenEngine] != 0};
            }
            if (!page.more)
            {
                // A later page can identify a graphics peer of a copy engine.
                topology.count = count;
                return result;
            }
        }
        return {stage, G2D_UNSUPPORTED, kFifoMaxDevices, nullptr, true};
    }

    BootResult free_client(const char *stage)
    {
        uint32_t params[4]{client_, 0, client_, 0};
        uint32_t received;
        BootResult result = request(stage, kGspRmFree, params, sizeof(params), received);
        if (result.status == G2D_OK)
        {
            if (received < sizeof(params))
            {
                session_.transport_failed = true;
                return {result.stage, G2D_DEVICE_LOST, received};
            }
            if (params[3])
            {
                result.status = G2D_DEVICE_LOST;
                result.detail = params[3];
            }
        }
        // An acknowledged BUSY_RETRY keeps the client live and the RPC stream synchronized.
        if (result.rpc_acknowledged && result.detail == kRmBusyRetry) result.status = G2D_BUSY;
        return result;
    }

    BootResult set_page_directory(const char *stage, uint32_t device, uint32_t vas, uint64_t physical,
                                  uint32_t entries = 2)
    {
        // R570's versioned native RPC carries the PASID in two places.
        constexpr uint32_t no_pasid = 0xffffffffU;
        SetPageDirectoryRpc payload{client_, device, no_pasid, 0,
                                    {physical, entries, (1U << 3) | 1U, vas, 0, 1, no_pasid}};
        uint32_t received;
        return request(stage, kSetPageDirectory, &payload, sizeof(payload), received);
    }

    BootResult request(const char *stage, uint32_t function, void *params, uint32_t bytes, uint32_t &received)
    {
        if (session_.transport_failed)
            return {stage, G2D_DEVICE_LOST, session_.fault_event, nullptr, true};
        if (session_.fault_event && function != kGspRmFree)
            return {"gsp-fault", G2D_DEVICE_LOST, session_.fault_event, nullptr, true};
        BootResult result = gsp_request(session_, io_, function, stage, params, bytes, received);
        if (result.status != G2D_OK && result.rpc_acknowledged && result.detail == kRmNoMemory)
            result.status = G2D_NO_MEMORY;
        return result;
    }

private:
    template <class Header>
    BootResult exchange(const char *stage, uint32_t function, Header header, void *params, bool output)
    {
        uint8_t packet[sizeof(Header) + sizeof(DeviceTable)];
        if (header.params_bytes > sizeof(DeviceTable) || (header.params_bytes && !params))
            return {stage, G2D_INVALID};
        const uint32_t size = sizeof(header) + header.params_bytes;
        memcpy(packet, &header, sizeof(header));
        if (header.params_bytes) memcpy(packet + sizeof(header), params, header.params_bytes);
        uint32_t received;
        BootResult result = request(stage, function, packet, size, received);
        if (result.status != G2D_OK) return result;
        if (received < sizeof(header))
        {
            session_.transport_failed = true;
            return {stage, G2D_DEVICE_LOST, received};
        }
        const uint32_t requested = header.params_bytes;
        memcpy(&header, packet, sizeof(header));
        if (header.status)
        {
            result.status = header.status == kRmNoMemory ? G2D_NO_MEMORY : G2D_DEVICE_LOST;
            result.detail = header.status;
            return result;
        }
        if (output)
        {
            if (received < size || header.params_bytes < requested)
                return {stage, G2D_DEVICE_LOST, received};
            memcpy(params, packet + sizeof(header), requested);
        }
        return result;
    }

    GspSession &session_;
    const BootRegisters &io_;
    uint32_t client_;
};

} // namespace gpu::nvidia

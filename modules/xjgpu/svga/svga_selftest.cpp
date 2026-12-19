#include "vmware_backend.h"

extern "C" void *malloc(__SIZE_TYPE__);
extern "C" void  free(void *);
extern void      write_serial_fmt(const char *, ...);

namespace gpu {
G2DStatus VmwareBackend::self_test()
{
    // A SUBMIT_3D response may succeed despite an opaque shader error. Validate actual pixels
    // before registration, so a broken program never publishes a client's CPU checkpoint.
    G2DSurfaceDesc src_desc{19, 11, 19 * 4, G2D_RGBA8888, G2D_ALPHA_STRAIGHT};
    uint32_t       dst_format = G2D_BGRA8888;
    G2DSurfaceDesc dst_desc{23, 17, 23 * 4, dst_format, G2D_ALPHA_STRAIGHT};
    uint32_t       src_bytes = uint32_t(src_desc.stride_bytes * src_desc.height);
    uint32_t       dst_bytes = uint32_t(dst_desc.stride_bytes * dst_desc.height);
    auto          *storage   = static_cast<uint8_t *>(malloc(src_bytes + dst_bytes * 2));
    if (!storage) return G2D_NO_MEMORY;
    G2DSurfaceView source{src_desc, storage, src_bytes, G2D_ACCESS_READ};
    G2DSurfaceView expected{dst_desc, storage + src_bytes, dst_bytes, G2D_ACCESS_READ_WRITE};
    G2DSurfaceView actual{dst_desc, storage + src_bytes + dst_bytes, dst_bytes, G2D_ACCESS_READ_WRITE};
    const uint8_t  alpha[] = {0, 1, 10, 11, 127, 128, 254, 255};
    for (uint32_t y = 0; y < src_desc.height; ++y)
        for (uint32_t x = 0; x < src_desc.width; ++x)
        {
            uint8_t *p = storage + y * src_desc.stride_bytes + x * 4;
            p[0]       = 255;
            p[1]       = uint8_t(x * 37 + y * 23);
            p[2]       = uint8_t(255 - x * 13);
            p[3]       = alpha[x % 8];
        }
    for (uint32_t y = 0; y < dst_desc.height; ++y)
        for (uint32_t x = 0; x < dst_desc.width; ++x)
        {
            uint8_t *p = static_cast<uint8_t *>(expected.pixels) + y * dst_desc.stride_bytes + x * 4;
            p[0]       = dst_format == G2D_BGRA8888 ? uint8_t(x * 7 + y * 19) : 255;
            p[1]       = uint8_t(255 - x * 17);
            p[2]       = dst_format == G2D_BGRA8888 ? 255 : uint8_t(x * 7 + y * 19);
            p[3]       = alpha[y % 8];
        }
    SvgaGuestSurface *src = nullptr, *dst = nullptr;
    G2DStatus         status = guest_.create(src_desc, &src);
    if (status == G2D_OK) status = guest_.create(dst_desc, &dst);
    if (status == G2D_OK) status = guest_.upload(src, source);
    if (status == G2D_OK) status = guest_.upload(dst, expected);
    G2DDriverOperation operations[9]{};
    uint32_t           count = 0;
    auto append = [&](uint32_t type, uint32_t mode, SvgaGuestSurface *input, G2DRect rect, int32_t x, int32_t y) {
        auto &op = operations[count++];
        op       = {
            sizeof(op), type, mode, dst, input, rect, x, y, {1, 255, 0, 1},
                    10
        };
    };
    append(G2D_OP_FILL, 0, nullptr, {0, 16, 4, 1}, 0, 0);
    append(G2D_OP_BLIT, G2D_COPY_RGBA, src, {1, 0, 1, 11}, 10, 0);
    append(G2D_OP_BLIT, G2D_COPY_RGBA, dst, {0, 16, 8, 1}, 5, 16);
    if (pixels_.ready())
    {
        for (uint32_t mode = 0; mode <= G2D_BLEND_LEGACY_PEEK; ++mode)
            append(G2D_OP_COMPOSITE, mode, src, {0, 0, 9, 5}, 1 + int32_t(mode & 1) * 11, 1 + int32_t(mode >> 1) * 9);
        append(G2D_OP_BLIT, G2D_COPY_ALPHA_TEST, src, {0, 0, 19, 1}, 0, 6);
        append(G2D_OP_BLIT, G2D_COPY_RGB_ZERO_ALPHA, src, {0, 1, 19, 1}, 0, 7);
    }
    const auto verify_operations = [&](uint64_t sequence, bool &mismatch) {
        G2DStatus status = G2D_OK;
        for (uint32_t i = 0; i < count && status == G2D_OK; ++i)
        {
            const auto  &op = operations[i];
            G2DOperation reference{
                op.type,           op.mode,  &expected, op.src ? (op.src == src ? &source : &expected) : nullptr,
                op.rect,           op.dst_x, op.dst_y,  op.color,
                op.alpha_threshold};
            status = g2d_execute(&reference);
        }
        G2DDriverFence ticket{uint64_t(-2), sequence};
        if (status == G2D_OK) status = encode(operations, count, ticket);
        if (status == G2D_PENDING)
        {
            // First program compilation gets a longer deadline than steady-state rendering.
            uint64_t started = gpu_now_ns();
            do
            {
                status = transport_.poll(ticket);
                if (status != G2D_PENDING) break;
                gpu_sleep_ns(100000ULL);
            } while (gpu_now_ns() - started < 5000000000ULL);
            if (status == G2D_PENDING) status = G2D_TIMED_OUT;
        }
        if (status == G2D_OK) status = guest_.download(dst, {0, 0, dst_desc.width, dst_desc.height}, actual);
        if (status == G2D_OK)
            for (uint32_t i = 0; i < dst_bytes; ++i)
                if (static_cast<const uint8_t *>(expected.pixels)[i] != static_cast<const uint8_t *>(actual.pixels)[i])
                {
                    write_serial_fmt("gpu svga: self-test byte=%u actual=%u expected=%u\n", i,
                                     unsigned(static_cast<const uint8_t *>(actual.pixels)[i]),
                                     unsigned(static_cast<const uint8_t *>(expected.pixels)[i]));
                    mismatch = true;
                    status = G2D_DEVICE_LOST;
                    break;
                }
        return status;
    };
    bool mismatch = false;
    if (status == G2D_OK) status = verify_operations(1, mismatch);
    if (status == G2D_OK && pixels_.ready())
    {
        count = 0;
        // Compare the encoded tags on the left, and the resolved RGB and
        // restored alpha on the right of the same private target.
        append(G2D_OP_COMPOSITE, G2D_BLEND_LEGACY_SHEET_MASK, src, {0, 0, 9, 8}, 1, 1);
        append(G2D_OP_COMPOSITE, G2D_BLEND_LEGACY_SHEET_MASK, src, {0, 0, 9, 8}, 12, 1);
        append(G2D_OP_BLIT, G2D_COPY_RGB_OPAQUE, src, {2, 1, 3, 8}, 14, 1);
        append(G2D_OP_COMPOSITE, G2D_BLEND_LEGACY_PEEK_RESOLVE, src, {1, 2, 9, 8}, 12, 1);
        status = verify_operations(2, mismatch);
        peek_mask_checked_ = status == G2D_OK;
        write_serial_fmt("gpu svga: Peek mask self-test status=%d\n", int(status));
        // A completed mismatch only rejects the optional mask path.
        if (mismatch) status = G2D_OK;
    }
    if (status != G2D_OK)
    {
        write_serial_fmt("gpu svga: self-test status=%d\n", int(status));
        stop(); // Failed/partial GPU work must be stopped before backing can be reclaimed.
    }
    guest_.release(src);
    guest_.release(dst);
    free(storage);
    if (status == G2D_OK) write_serial_fmt("gpu svga: exact-pixel self-test status=0\n");
    return status;
}

} // namespace gpu

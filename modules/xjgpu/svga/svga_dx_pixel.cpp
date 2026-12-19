#include "svga_dx_pixel.h"
#include "svga_pixel_program.h"

extern "C" void *memcpy(void *, const void *, __SIZE_TYPE__);

namespace gpu {
namespace {
// Bit-exact integer IEEE-754 float32 conversion (no x87/SSE in kernel mode).
uint32_t float_word_u32(uint32_t value)
{
    if (!value) return 0;
    const uint32_t msb = 31U - uint32_t(__builtin_clz(value));
    uint32_t       exp = 127U + msb;
    uint32_t       mant;
    if (msb <= 23U)
    {
        mant = (value << (23U - msb)) & 0x7fffffU;
    }
    else
    {
        const uint32_t shift = msb - 23U;
        const uint32_t rem   = value & ((1U << shift) - 1U);
        const uint32_t half  = 1U << (shift - 1U);
        uint32_t       q     = value >> shift;
        if (rem > half || (rem == half && (q & 1U)))
        {
            ++q;
            if (q == (1U << 24))
            {
                q >>= 1;
                ++exp;
            }
        }
        mant = q & 0x7fffffU;
    }
    return (exp << 23) | mant;
}
} // namespace

G2DStatus SvgaDxPixel::initialize(SvgaGuest &guest)
{
    if (guest_ || !guest.healthy()) return G2D_INVALID;
    guest_ = &guest;
    // Per-context state tables. Surface view tables are created by SvgaGuest.
    const uint32_t state_types[]{4, 5, 6, 10};
    for (uint32_t type : state_types)
    {
        SvgaMob       *table  = nullptr;
        G2DStatus      status = guest.create_mob(4096, &table);
        const uint32_t command[]{1207, 16, 1, table ? table->id : 0, type, 0};
        if (status == G2D_OK) status = guest.execute(command, sizeof(command) / 4);
        if (status != G2D_OK) return status;
    }
    const uint32_t *programs[]{svga_program::vertex, svga_program::pixel};
    const uint32_t  sizes[]{sizeof(svga_program::vertex), sizeof(svga_program::pixel)};
    for (uint32_t i = 0; i < 2; ++i)
    {
        SvgaMob  *shader = nullptr;
        G2DStatus status = guest.create_mob(sizes[i], &shader);
        if (status != G2D_OK) return status;
        memcpy(shader->memory.data.data, programs[i], sizes[i]);
        __atomic_thread_fence(__ATOMIC_RELEASE);
        const uint32_t command[]{1201, 12, i + 1, i + 1, sizes[i], 1203, 16, 1, i + 1, shader->id, 0};
        status = guest.execute(command, sizeof(command) / 4, true);
        if (status != G2D_OK) return status;
    }
    G2DStatus      status = guest.create_constant_buffer(G2D_MAX_COMMANDS * 256, &constants_);
    G2DSurfaceDesc dummy_desc{1, 1, 4, G2D_RGBA8888, G2D_ALPHA_STRAIGHT};
    if (status == G2D_OK) status = guest.create(dummy_desc, &dummy_);
    if (status == G2D_OK) status = guest.clear(*dummy_, {0, 0, 0, 0});
    if (status != G2D_OK) return status;
    uint32_t  storage[128];
    uint32_t *words = storage;
    *words++        = 1193;
    *words++        = 104;
    *words++        = 1;
    *words++        = 0;
    for (unsigned i = 0; i < 8; ++i)
    {
        *words++ = 0x01010200; // Blending disabled; ONE/ZERO/ADD for valid unused factors.
        *words++ = 0x0f010102; // All four color channels writable.
        *words++ = 0;
    }
    const uint32_t state[]{1195,
                           20,
                           1,
                           0x00080000,
                           0xffff0000,
                           0x08010101,
                           0x08010101,
                           1197,
                           32,
                           1,
                           0x00000103,
                           0,
                           0,
                           0,
                           0x00000101,
                           0x3f800000,
                           0,
                           1162,
                           24,
                           1,
                           0,
                           0,
                           0,
                           0,
                           uint32_t(-1),
                           1163,
                           8,
                           1,
                           0,
                           1164,
                           4,
                           1,
                           1160,
                           4,
                           1,
                           1157,
                           4,
                           uint32_t(-1),
                           1150,
                           8,
                           1,
                           1,
                           1150,
                           8,
                           2,
                           2};
    for (uint32_t word : state)
        *words++ = word;
    status = guest.execute(storage, uint32_t(words - storage), true);
    ready_ = status == G2D_OK;
    return status;
}

G2DStatus SvgaDxPixel::constants(uint32_t index, const G2DDriverOperation &op, uint32_t sx, uint32_t sy, uint32_t dx,
                                 uint32_t dy, bool opaque)
{
    if (!ready_ || index >= G2D_MAX_COMMANDS) return G2D_INVALID;
    auto          *words = static_cast<uint32_t *>(constants_->mob->memory.data.data) + index * 64;
    const uint32_t values[]{uint32_t(int32_t(sx) - int32_t(dx)),
                            uint32_t(int32_t(sy) - int32_t(dy)),
                            0,
                            0,
                            uint32_t(-int32_t(dx)),
                            uint32_t(-int32_t(dy)),
                            0,
                            0,
                            op.type,
                            op.mode,
                            op.alpha_threshold,
                            opaque ? 1U : 0U,
                            op.color.r,
                            op.color.g,
                            op.color.b,
                            op.color.a};
    for (unsigned i = 0; i < 16; ++i)
        words[i] = values[i];
    return G2D_OK;
}

G2DStatus SvgaDxPixel::upload_constants()
{
    if (!ready_) return G2D_INVALID;
    __atomic_thread_fence(__ATOMIC_RELEASE);
    const uint32_t command[]{1102, 4, constants_->id};
    return guest_->execute(command, 3);
}

uint32_t *SvgaDxPixel::draw(uint32_t *words, uint32_t index, SvgaGuestSurface &dst, SvgaGuestSurface &src,
                            SvgaGuestSurface &background, const G2DRect &damage) const
{
    const uint32_t commands[]{1161,
                              8,
                              uint32_t(-1),
                              dst.view,
                              1149,
                              16,
                              0,
                              2,
                              src.view,
                              background.view,
                              1148,
                              20,
                              0,
                              2,
                              constants_->id,
                              index * 256,
                              256,
                              1174,
                              28,
                              0,
                              0,
                              0,
                              float_word_u32(dst.desc.width),
                              float_word_u32(dst.desc.height),
                              0,
                              0x3f800000,
                              1175,
                              20,
                              0,
                              uint32_t(damage.x),
                              uint32_t(damage.y),
                              uint32_t(damage.x) + damage.width,
                              uint32_t(damage.y) + damage.height,
                              1152,
                              8,
                              3,
                              0};
    for (uint32_t word : commands)
        *words++ = word;
    return words;
}

G2DStatus SvgaDxPixel::unbind()
{
    if (!ready_) return G2D_INVALID;
    const uint32_t invalid = uint32_t(-1);
    const uint32_t commands[]{1161,    8,    invalid, invalid, 1149, 16,      0, 2, invalid,
                              invalid, 1148, 20,      0,       2,    invalid, 0, 0};
    return guest_->execute(commands, sizeof(commands) / 4, true);
}

G2DStatus SvgaDxPixel::reset()
{
    ready_ = false;
    if (!guest_) return G2D_OK;
    // SvgaGuest quiesce retires host IDs first; exposed CPU handles remain valid here.
    G2DStatus status = guest_->release(constants_);
    if (status == G2D_OK) constants_ = nullptr;
    if (status == G2D_OK) status = guest_->release(dummy_);
    if (status == G2D_OK) dummy_ = nullptr;
    if (status == G2D_OK) guest_ = nullptr;
    return status;
}
} // namespace gpu

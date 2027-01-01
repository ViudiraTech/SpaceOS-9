/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * modules/xjgpu/spk_xjgpu.cpp
 * SpaceKernel loadable kernel module adapter for XINGJI Studio's XJ380m-gpu
 * bare-metal / hypervisor GPU driver suite:
 *   - VMware SVGA / SVGA3D (DX/GBObjects + SVGA II FIFO fallback)
 *   - Intel Gen9.5 / Skylake (and Gen7.5 Haswell)
 *   - AMD Vega10 (PSP + MEC compute + DCE/GOP scanout)
 *   - NVIDIA Turing / Ampere / Ada / Blackwell (GSP + Falcon + CE + GR)
 */

#include <spk_hal.h>

#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>

#include <efi/fbc.h>
#include <errno.h>
#include <fs/vfs/vfs.h>
#include <krlibc.h>
#include <mm/alloc/alloc.h>
#include <openxj380/socket.h>
#include <proto.hpp>
#include <task/kernel_worker.h>

#include <graphics/accel2d.h>
#include <graphics/accel2d_damage.h>
#include <graphics/accel2d_display.h>
#include <graphics/accel2d_driver3.h>
#include <graphics/gpu_host.h>
#include <graphics/gpu_platform.h>

#include "amd/probe.h"
#include "amd/vega10_backend.h"
#include "intel/intel_backend.h"
#include "intel/intel_gen95.h"
#include "intel/intel_skylake_backend.h"
#include "nvidia/boot.h"
#include "nvidia/compute_pixels.h"
#include "nvidia/copy_backend.h"
#include "nvidia/nouveau_hw.h"
#include "nvidia/probe.h"
#include "svga/vmware_backend.h"
#include "svga/vmware_svga.h"

extern "C" int dlmain(void);

/* ---- Optional weak HAL extensions ------------------------------------------
 * SpaceKernel's module loader (src/module/elf.rs) resolves undefined STB_WEAK
 * symbols to 0 when not yet exported by src/module/api.rs::EXPORTS, and binds
 * them automatically once exported. Storing the pointers in static const
 * volatile slots guarantees R_X86_64_64 relocations (never PC32, which would
 * overflow from high-half kernel VA to 0).
 */
extern "C" {
typedef long (*spk_firmware_read_fn)(const char *path, void *buf, unsigned long max_len);
typedef int (*spk_pci_bdf_fn)(struct spk_pci_device *device, unsigned int *segment,
                              unsigned int *bus, unsigned int *slot, unsigned int *function);

__attribute__((weak)) long spk_firmware_read(const char *path, void *buf, unsigned long max_len);
__attribute__((weak)) int  spk_pci_bdf(struct spk_pci_device *device, unsigned int *segment,
                                       unsigned int *bus, unsigned int *slot,
                                       unsigned int *function);
}

static spk_firmware_read_fn const volatile g_opt_firmware_read = spk_firmware_read;
static spk_pci_bdf_fn const volatile       g_opt_pci_bdf       = spk_pci_bdf;

/* ---- Freestanding C / C++ runtime shims ------------------------------------ */

extern "C" {

void *malloc(size_t size)
{
    return spk_kmalloc(size);
}

void *calloc(size_t count, size_t size)
{
    if (count != 0 && size > (~(size_t)0) / count) return nullptr;
    return spk_kzalloc(count * size);
}

void *realloc(void *ptr, size_t size)
{
    return spk_krealloc(ptr, size);
}

void free(void *ptr)
{
    spk_kfree(ptr);
}

int strcmp(const char *a, const char *b)
{
    while (*a && *a == *b)
    {
        ++a;
        ++b;
    }
    return int(static_cast<unsigned char>(*a)) - int(static_cast<unsigned char>(*b));
}

int strncmp(const char *a, const char *b, size_t n)
{
    for (size_t i = 0; i < n; ++i)
    {
        const unsigned char ca = static_cast<unsigned char>(a[i]);
        const unsigned char cb = static_cast<unsigned char>(b[i]);
        if (ca != cb || ca == 0) return int(ca) - int(cb);
    }
    return 0;
}

size_t strlen(const char *s)
{
    size_t n = 0;
    while (s && s[n])
        ++n;
    return n;
}

size_t strnlen(const char *s, size_t max_len)
{
    size_t n = 0;
    while (s && n < max_len && s[n])
        ++n;
    return n;
}

void __cxa_pure_virtual(void)
{
    spk_pr_err("xjgpu: pure virtual function call\n");
}

} // extern "C"

void *operator new(size_t size)
{
    return spk_kmalloc(size);
}

void *operator new[](size_t size)
{
    return spk_kmalloc(size);
}

void operator delete(void *ptr) noexcept
{
    spk_kfree(ptr);
}

void operator delete(void *ptr, size_t) noexcept
{
    spk_kfree(ptr);
}

void operator delete[](void *ptr) noexcept
{
    spk_kfree(ptr);
}

void operator delete[](void *ptr, size_t) noexcept
{
    spk_kfree(ptr);
}

inline void *operator new(size_t, void *ptr) noexcept
{
    return ptr;
}

/* ---- Freestanding printf formatting & serial/kernel logging ---------------- */

namespace {

struct FmtBuf
{
    char  *out;
    size_t cap;
    size_t len;

    void put(char c)
    {
        if (len + 1 < cap) out[len] = c;
        ++len;
    }

    void puts(const char *s, size_t n)
    {
        for (size_t i = 0; i < n; ++i)
            put(s[i]);
    }
};

void fmt_uint(FmtBuf &buf, uint64_t val, bool negative, unsigned base, bool upper,
              size_t width, bool zero_pad, bool left, bool alt)
{
    static const char lower_hex[] = "0123456789abcdef";
    static const char upper_hex[] = "0123456789ABCDEF";
    const char       *alpha       = upper ? upper_hex : lower_hex;
    char              digits[32];
    size_t            n = 0;

    if (val == 0)
    {
        digits[n++] = '0';
    }
    else
    {
        while (val != 0)
        {
            digits[n++] = alpha[val % base];
            val /= base;
        }
    }

    const size_t sign_len   = negative ? 1 : 0;
    const size_t prefix_len = (alt && base == 16) ? 2 : 0;
    const size_t total      = sign_len + prefix_len + n;
    const size_t pad        = width > total ? width - total : 0;

    if (!left && !zero_pad)
        for (size_t i = 0; i < pad; ++i)
            buf.put(' ');
    if (negative) buf.put('-');
    if (prefix_len)
    {
        buf.put('0');
        buf.put(upper ? 'X' : 'x');
    }
    if (!left && zero_pad)
        for (size_t i = 0; i < pad; ++i)
            buf.put('0');
    while (n > 0)
        buf.put(digits[--n]);
    if (left)
        for (size_t i = 0; i < pad; ++i)
            buf.put(' ');
}

size_t xjgpu_vsnprintf(char *out, size_t cap, const char *fmt, va_list ap)
{
    FmtBuf buf{out, cap, 0};
    if (!fmt)
    {
        if (cap) out[0] = '\0';
        return 0;
    }

    for (const char *p = fmt; *p; ++p)
    {
        if (*p != '%')
        {
            buf.put(*p);
            continue;
        }
        ++p;
        if (*p == '\0')
        {
            buf.put('%');
            break;
        }
        if (*p == '%')
        {
            buf.put('%');
            continue;
        }

        bool left = false, zero_pad = false, alt = false;
        for (;; ++p)
        {
            if (*p == '-') left = true;
            else if (*p == '0') zero_pad = true;
            else if (*p == '#') alt = true;
            else if (*p == '+' || *p == ' ') { /* ignored */ }
            else break;
        }

        size_t width = 0;
        while (*p >= '0' && *p <= '9')
        {
            width = width * 10 + size_t(*p - '0');
            ++p;
        }

        bool   has_prec = false;
        size_t prec     = 0;
        if (*p == '.')
        {
            has_prec = true;
            ++p;
            while (*p >= '0' && *p <= '9')
            {
                prec = prec * 10 + size_t(*p - '0');
                ++p;
            }
        }

        int longs = 0;
        while (*p == 'l')
        {
            ++longs;
            ++p;
        }
        if (*p == 'z' || *p == 't')
        {
            longs = 2;
            ++p;
        }
        while (*p == 'h')
            ++p;

        const char conv = *p;
        if (conv == '\0') break;

        switch (conv)
        {
        case 's': {
            const char *s = va_arg(ap, const char *);
            if (!s) s = "(null)";
            const size_t slen = has_prec ? strnlen(s, prec) : strnlen(s, 512);
            const size_t pad  = width > slen ? width - slen : 0;
            if (!left)
                for (size_t i = 0; i < pad; ++i)
                    buf.put(' ');
            buf.puts(s, slen);
            if (left)
                for (size_t i = 0; i < pad; ++i)
                    buf.put(' ');
            break;
        }
        case 'c': {
            const char   c   = static_cast<char>(va_arg(ap, int));
            const size_t pad = width > 1 ? width - 1 : 0;
            if (!left)
                for (size_t i = 0; i < pad; ++i)
                    buf.put(' ');
            buf.put(c);
            if (left)
                for (size_t i = 0; i < pad; ++i)
                    buf.put(' ');
            break;
        }
        case 'd':
        case 'i': {
            int64_t v = (longs >= 2) ? va_arg(ap, long long)
                      : (longs == 1) ? va_arg(ap, long)
                                     : va_arg(ap, int);
            const bool     neg = v < 0;
            const uint64_t mag = neg ? uint64_t(-(v + 1)) + 1ULL : uint64_t(v);
            fmt_uint(buf, mag, neg, 10, false, width, zero_pad, left, false);
            break;
        }
        case 'u': {
            uint64_t v = (longs >= 2) ? va_arg(ap, unsigned long long)
                       : (longs == 1) ? va_arg(ap, unsigned long)
                                      : va_arg(ap, unsigned int);
            fmt_uint(buf, v, false, 10, false, width, zero_pad, left, false);
            break;
        }
        case 'x':
        case 'X': {
            uint64_t v = (longs >= 2) ? va_arg(ap, unsigned long long)
                       : (longs == 1) ? va_arg(ap, unsigned long)
                                      : va_arg(ap, unsigned int);
            fmt_uint(buf, v, false, 16, conv == 'X', width, zero_pad, left, alt);
            break;
        }
        case 'p': {
            const uintptr_t v = reinterpret_cast<uintptr_t>(va_arg(ap, void *));
            fmt_uint(buf, uint64_t(v), false, 16, false, width, zero_pad, left, true);
            break;
        }
        default:
            buf.put('%');
            buf.put(conv);
            break;
        }
    }

    if (cap > 0) out[buf.len < cap ? buf.len : cap - 1] = '\0';
    return buf.len;
}

void log_vfmt(const char *format, va_list ap)
{
    char line[512];
    xjgpu_vsnprintf(line, sizeof(line), format, ap);
    spk_pr_info(line);
}

} // namespace

void write_serial_fmt(const char *format, ...)
{
    va_list ap;
    va_start(ap, format);
    log_vfmt(format, ap);
    va_end(ap);
}

void write_serial_string(const char *message)
{
    if (message) spk_pr_info(message);
}

/* ---- Standalone FIPS 180-4 SHA-256 / SHA-224 ------------------------------- */

namespace {

inline uint32_t rotr32(uint32_t x, unsigned n)
{
    return (x >> n) | (x << (32U - n));
}

void sha256_compress(uint32_t state[8], const uint8_t block[64])
{
    static const uint32_t k[64] = {
        0x428a2f98U, 0x71374491U, 0xb5c0fbcfU, 0xe9b5dba5U, 0x3956c25bU, 0x59f111f1U, 0x923f82a4U, 0xab1c5ed5U,
        0xd807aa98U, 0x12835b01U, 0x243185beU, 0x550c7dc3U, 0x72be5d74U, 0x80deb1feU, 0x9bdc06a7U, 0xc19bf174U,
        0xe49b69c1U, 0xefbe4786U, 0x0fc19dc6U, 0x240ca1ccU, 0x2de92c6fU, 0x4a7484aaU, 0x5cb0a9dcU, 0x76f988daU,
        0x983e5152U, 0xa831c66dU, 0xb00327c8U, 0xbf597fc7U, 0xc6e00bf3U, 0xd5a79147U, 0x06ca6351U, 0x14292967U,
        0x27b70a85U, 0x2e1b2138U, 0x4d2c6dfcU, 0x53380d13U, 0x650a7354U, 0x766a0abbU, 0x81c2c92eU, 0x92722c85U,
        0xa2bfe8a1U, 0xa81a664bU, 0xc24b8b70U, 0xc76c51a3U, 0xd192e819U, 0xd6990624U, 0xf40e3585U, 0x106aa070U,
        0x19a4c116U, 0x1e376c08U, 0x2748774cU, 0x34b0bcb5U, 0x391c0cb3U, 0x4ed8aa4aU, 0x5b9cca4fU, 0x682e6ff3U,
        0x748f82eeU, 0x78a5636fU, 0x84c87814U, 0x8cc70208U, 0x90befffaU, 0xa4506cebU, 0xbef9a3f7U, 0xc67178f2U,
    };

    uint32_t w[64];
    for (unsigned i = 0; i < 16; ++i)
    {
        w[i] = (uint32_t(block[i * 4 + 0]) << 24) | (uint32_t(block[i * 4 + 1]) << 16) |
               (uint32_t(block[i * 4 + 2]) << 8) | uint32_t(block[i * 4 + 3]);
    }
    for (unsigned i = 16; i < 64; ++i)
    {
        const uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        const uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i]              = w[i - 16] + s0 + w[i - 7] + s1;
    }

    uint32_t a = state[0], b = state[1], c = state[2], d = state[3];
    uint32_t e = state[4], f = state[5], g = state[6], h = state[7];
    for (unsigned i = 0; i < 64; ++i)
    {
        const uint32_t s1    = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        const uint32_t ch    = (e & f) ^ ((~e) & g);
        const uint32_t temp1 = h + s1 + ch + k[i] + w[i];
        const uint32_t s0    = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
        const uint32_t maj   = (a & b) ^ (a & c) ^ (b & c);
        const uint32_t temp2 = s0 + maj;

        h = g;
        g = f;
        f = e;
        e = d + temp1;
        d = c;
        c = b;
        b = a;
        a = temp1 + temp2;
    }

    state[0] += a;
    state[1] += b;
    state[2] += c;
    state[3] += d;
    state[4] += e;
    state[5] += f;
    state[6] += g;
    state[7] += h;
}

int host_sha256(const unsigned char *data, __SIZE_TYPE__ bytes, unsigned char *digest, int sha224)
{
    if (!digest || (bytes > 0 && !data)) return -EINVAL;

    uint32_t state[8];
    if (sha224)
    {
        state[0] = 0xc1059ed8U;
        state[1] = 0x367cd507U;
        state[2] = 0x3070dd17U;
        state[3] = 0xf70e5939U;
        state[4] = 0xffc00b31U;
        state[5] = 0x68581511U;
        state[6] = 0x64f98fa7U;
        state[7] = 0xbefa4fa4U;
    }
    else
    {
        state[0] = 0x6a09e667U;
        state[1] = 0xbb67ae85U;
        state[2] = 0x3c6ef372U;
        state[3] = 0xa54ff53aU;
        state[4] = 0x510e527fU;
        state[5] = 0x9b05688cU;
        state[6] = 0x1f83d9abU;
        state[7] = 0x5be0cd19U;
    }

    size_t offset = 0;
    while (bytes - offset >= 64)
    {
        sha256_compress(state, data + offset);
        offset += 64;
    }

    uint8_t tail[128];
    memset(tail, 0, sizeof(tail));
    const size_t rem = bytes - offset;
    if (rem > 0) memcpy(tail, data + offset, rem);
    tail[rem]             = 0x80;
    const size_t pad_len  = (rem < 56) ? 64 : 128;
    const uint64_t bits   = uint64_t(bytes) * 8ULL;
    for (unsigned i = 0; i < 8; ++i)
        tail[pad_len - 1 - i] = uint8_t(bits >> (i * 8));

    sha256_compress(state, tail);
    if (pad_len == 128) sha256_compress(state, tail + 64);

    const unsigned out_words = sha224 ? 7U : 8U;
    for (unsigned i = 0; i < out_words; ++i)
    {
        digest[i * 4 + 0] = uint8_t(state[i] >> 24);
        digest[i * 4 + 1] = uint8_t(state[i] >> 16);
        digest[i * 4 + 2] = uint8_t(state[i] >> 8);
        digest[i * 4 + 3] = uint8_t(state[i]);
    }
    return 0;
}

} // namespace

/* ---- VFS firmware file loader shim ----------------------------------------- */

extern "C" {

vfs_node_t vfs_open(const char *path)
{
    const spk_firmware_read_fn reader = g_opt_firmware_read;
    if (!reader || !path || !path[0]) return nullptr;

    // Try the requested path first; if it uses OpenXJ380's /system/firmware/
    // prefix and fails, also probe the native firmware directory.
    constexpr char source_prefix[] = "/system/firmware/";
    constexpr char target_prefix[] = "/lib/firmware/";
    constexpr size_t source_len = sizeof(source_prefix) - 1;
    constexpr size_t target_len = sizeof(target_prefix) - 1;
    const char *effective = path;
    char        alt_path[256];
    long        size = reader(effective, nullptr, 0);
    if (size <= 0 && strncmp(path, source_prefix, source_len) == 0)
    {
        const size_t space = sizeof(alt_path) - target_len;
        const size_t tail_len = strnlen(path + source_len, space);
        if (tail_len < space)
        {
            memcpy(alt_path, target_prefix, target_len);
            memcpy(alt_path + target_len, path + source_len, tail_len + 1);
            effective = alt_path;
            size      = reader(effective, nullptr, 0);
        }
    }
    if (size <= 0 || size > (64L * 1024L * 1024L)) return nullptr;

    auto *node = static_cast<vfs_node *>(spk_kzalloc(sizeof(vfs_node)));
    if (!node) return nullptr;
    auto *data = static_cast<uint8_t *>(spk_kmalloc(size_t(size)));
    if (!data)
    {
        spk_kfree(node);
        return nullptr;
    }

    const long got = reader(effective, data, static_cast<unsigned long>(size));
    if (got != size)
    {
        spk_kfree(data);
        spk_kfree(node);
        return nullptr;
    }

    node->type = file_none;
    node->size = uint64_t(size);
    node->data = data;
    return node;
}

size_t vfs_read(vfs_node_t node, void *dst, uint64_t offset, size_t bytes)
{
    if (!node || !node->data || !dst || offset >= node->size) return 0;
    const uint64_t avail = node->size - offset;
    const size_t   take  = bytes < avail ? bytes : size_t(avail);
    if (take > 0) memcpy(dst, node->data + offset, take);
    return take;
}

void vfs_close(vfs_node_t node)
{
    if (!node) return;
    if (node->data) spk_kfree(node->data);
    spk_kfree(node);
}

} // extern "C"

/* ---- Kernel worker thread shim --------------------------------------------- */

namespace {

struct WorkerTrampoline
{
    void (*fn)(void *);
    void *arg;
};

volatile uint32_t g_active_workers = 0;

extern "C" int xjgpu_worker_entry(void *raw)
{
    auto *ctx = static_cast<WorkerTrampoline *>(raw);
    void (*fn)(void *) = ctx->fn;
    void *arg          = ctx->arg;
    spk_kfree(ctx);
    if (fn) fn(arg);
    __atomic_sub_fetch(&g_active_workers, 1U, __ATOMIC_RELEASE);
    return 0;
}

} // namespace

int64_t create_kernel_worker(void *entry, void *arg, const char *name)
{
    if (!entry) return -EINVAL;
    auto *ctx = static_cast<WorkerTrampoline *>(spk_kmalloc(sizeof(WorkerTrampoline)));
    if (!ctx) return -ENOMEM;
    ctx->fn  = reinterpret_cast<void (*)(void *)>(entry);
    ctx->arg = arg;
    __atomic_add_fetch(&g_active_workers, 1U, __ATOMIC_ACQ_REL);
    const long tid = spk_kthread_create(name ? name : "xjgpu", xjgpu_worker_entry, ctx);
    if (tid < 0)
    {
        __atomic_sub_fetch(&g_active_workers, 1U, __ATOMIC_RELEASE);
        spk_kfree(ctx);
        return -ENOMEM;
    }
    return int64_t(tid);
}

/* ---- PCI display device table & MMIO / DMA platform bridge ----------------- */

namespace {

constexpr uint32_t kMaxPciDevices = 16;

struct PciSlot
{
    struct spk_pci_device *handle;
    GpuPciDevice           desc;
};

struct MmioRecord
{
    void         *va;
    unsigned long len;
    MmioRecord   *next;
};

PciSlot       g_pci_slots[kMaxPciDevices];
uint32_t      g_pci_count        = 0;
bool          g_pci_registered   = false;
spk_spinlock  g_mmio_lock        = {0};
MmioRecord   *g_mmio_list        = nullptr;
uint32_t      g_boot_display_rdy = 0;

struct spk_sysfb  g_sysfb{};
FrameBufferConfig g_fbc{};
uint64_t          g_fb_phys    = 0;
bool              g_have_sysfb = false;

void unmap_all_mmio()
{
    spk_spin_lock(&g_mmio_lock);
    MmioRecord *cur = g_mmio_list;
    g_mmio_list     = nullptr;
    spk_spin_unlock(&g_mmio_lock);

    while (cur)
    {
        MmioRecord *next = cur->next;
        spk_iounmap(cur->va, cur->len);
        spk_kfree(cur);
        cur = next;
    }
}

uint64_t probe_bar64_size(struct spk_pci_device *dev, int bar, uint32_t lo_orig, uint32_t hi_orig)
{
    const int lo_off = 0x10 + bar * 4;
    const int hi_off = 0x10 + (bar + 1) * 4;
    spk_pci_write_config_dword(dev, lo_off, 0xffffffffU);
    spk_pci_write_config_dword(dev, hi_off, 0xffffffffU);
    const uint32_t lo_mask = uint32_t(spk_pci_read_config_dword(dev, lo_off));
    const uint32_t hi_mask = uint32_t(spk_pci_read_config_dword(dev, hi_off));
    spk_pci_write_config_dword(dev, lo_off, lo_orig);
    spk_pci_write_config_dword(dev, hi_off, hi_orig);

    const uint64_t mask = (uint64_t(hi_mask) << 32) | uint64_t(lo_mask & ~0xfU);
    if (mask == 0) return 0;
    return (~mask) + 1ULL;
}

} // namespace

extern "C" int xjgpu_pci_probe_cpp(struct spk_pci_device *dev)
{
    if (!dev || g_pci_count >= kMaxPciDevices) return -ENODEV;

    const uint32_t id = uint32_t(spk_pci_read_config_dword(dev, 0x00));
    if (id == 0xffffffffU || id == 0) return -ENODEV;
    const uint16_t vendor = uint16_t(id & 0xffffU);
    const uint16_t device = uint16_t(id >> 16);

    // Leave VirtIO GPU to SpaceKernel's native src/drm/virtio driver.
    if (vendor == 0x1af4U) return -ENODEV;

    // Only claim hardware vendors supported by XJ380m-gpu.
    if (vendor != 0x15adU && vendor != 0x8086U && vendor != 0x1002U && vendor != 0x10deU)
        return -ENODEV;

    const uint32_t class_rev = uint32_t(spk_pci_read_config_dword(dev, 0x08));
    if ((class_rev >> 24) != 0x03U) return -ENODEV;

    spk_pci_enable_device(dev);
    spk_pci_set_master(dev);

    GpuPciDevice desc{};
    desc.vendor     = vendor;
    desc.device     = device;
    desc.revision   = uint8_t(class_rev & 0xffU);
    desc.class_code = class_rev >> 8;
    desc.cookie     = dev;

    const spk_pci_bdf_fn bdf_fn = g_opt_pci_bdf;
    unsigned int seg = 0, bus = 0, slot = g_pci_count, func = 0;
    if (bdf_fn && bdf_fn(dev, &seg, &bus, &slot, &func) == 0)
    {
        desc.segment  = uint16_t(seg);
        desc.bus      = uint8_t(bus);
        desc.slot     = uint8_t(slot);
        desc.function = uint8_t(func);
    }
    else
    {
        desc.segment  = 0;
        desc.bus      = 0;
        desc.slot     = uint8_t(g_pci_count);
        desc.function = 0;
    }

    for (int i = 0; i < 6; ++i)
    {
        const uint32_t lo = uint32_t(spk_pci_read_config_dword(dev, 0x10 + i * 4));
        if (lo == 0 || lo == 0xffffffffU) continue;

        if (lo & 1U)
        {
            // I/O BAR (e.g. VMware SVGA BAR0): bytes may be 0 per gpu_platform.h.
            desc.bars[i].address = uint64_t(lo & ~3U);
            desc.bars[i].bytes   = 0;
            desc.bars[i].memory  = 0;
            continue;
        }

        const bool is64 = ((lo & 6U) == 4U) && (i + 1 < 6);
        uint64_t   addr = spk_pci_resource_start(dev, i);
        uint32_t   hi   = is64 ? uint32_t(spk_pci_read_config_dword(dev, 0x10 + (i + 1) * 4)) : 0;
        if (addr == 0) addr = (uint64_t(hi) << 32) | uint64_t(lo & ~0xfU);

        uint64_t len = spk_pci_resource_len(dev, i);
        if (is64 && len == 0 && addr != 0) len = probe_bar64_size(dev, i, lo, hi);

        desc.bars[i].address = addr;
        desc.bars[i].bytes   = len;
        desc.bars[i].memory  = 1;

        if (is64) ++i; // Next BAR slot holds the upper 32 bits of this 64-bit BAR.
    }

    g_pci_slots[g_pci_count].handle = dev;
    g_pci_slots[g_pci_count].desc   = desc;
    ++g_pci_count;
    return 0;
}

extern "C" void xjgpu_pci_remove_cpp(struct spk_pci_device *dev)
{
    for (uint32_t i = 0; i < g_pci_count; ++i)
    {
        if (g_pci_slots[i].handle == dev)
        {
            g_pci_slots[i].handle      = nullptr;
            g_pci_slots[i].desc.cookie = nullptr;
        }
    }
}

extern "C" {

const void *OpenXJ380Socket_FramebufferConfig(void)
{
    return g_have_sysfb ? static_cast<const void *>(&g_fbc) : nullptr;
}

G2DStatus gpu_pci_device(uint32_t index, GpuPciDevice *device)
{
    if (!device || index >= g_pci_count) return G2D_INVALID;
    *device = g_pci_slots[index].desc;
    return G2D_OK;
}

uint32_t gpu_pci_read32(const GpuPciDevice *device, uint32_t offset)
{
    if (!device || !device->cookie || (offset & 3U) || offset > 0xffcU) return 0xffffffffU;
    auto *dev = static_cast<struct spk_pci_device *>(device->cookie);
    return uint32_t(spk_pci_read_config_dword(dev, int(offset)));
}

void gpu_pci_write32(const GpuPciDevice *device, uint32_t offset, uint32_t value)
{
    if (!device || !device->cookie || (offset & 3U) || offset > 0xffcU) return;
    auto *dev = static_cast<struct spk_pci_device *>(device->cookie);
    spk_pci_write_config_dword(dev, int(offset), value);
}

G2DStatus gpu_mmio_map(const GpuPciDevice *device, uint32_t bar, uint64_t offset, uint64_t bytes,
                       void **mapped)
{
    if (!mapped) return G2D_INVALID;
    *mapped = nullptr;
    if (!device || !device->cookie || bar >= 6 || bytes == 0) return G2D_INVALID;

    const GpuPciBar &b = device->bars[bar];
    if (!b.memory || !b.address || !b.bytes) return G2D_UNSUPPORTED;
    if (offset > b.bytes || bytes > b.bytes - offset) return G2D_INVALID;
    if (b.address > (~0ULL) - offset) return G2D_INVALID;

    void *va = spk_ioremap(b.address + offset, static_cast<unsigned long>(bytes));
    if (!va) return G2D_NO_MEMORY;

    auto *rec = static_cast<MmioRecord *>(spk_kmalloc(sizeof(MmioRecord)));
    if (rec)
    {
        rec->va  = va;
        rec->len = static_cast<unsigned long>(bytes);
        spk_spin_lock(&g_mmio_lock);
        rec->next   = g_mmio_list;
        g_mmio_list = rec;
        spk_spin_unlock(&g_mmio_lock);
    }

    *mapped = va;
    return G2D_OK;
}

G2DStatus gpu_dma_allocate(uint64_t bytes, GpuDmaBuffer *buffer)
{
    if (!buffer) return G2D_INVALID;
    *buffer = {};
    if (bytes == 0 || bytes > (256ULL << 20)) return G2D_INVALID;

    const uint64_t     aligned = (bytes + 4095ULL) & ~4095ULL;
    unsigned long long phys    = 0;
    void              *va      = spk_dma_alloc_coherent(static_cast<unsigned long>(aligned), 4096UL, &phys);
    if (!va || !phys)
    {
        if (va) spk_dma_free_coherent(va, static_cast<unsigned long>(aligned));
        return G2D_NO_MEMORY;
    }

    buffer->physical = uint64_t(phys);
    buffer->bytes    = aligned;
    buffer->data     = va;
    return G2D_OK;
}

void gpu_dma_release(GpuDmaBuffer *buffer)
{
    if (!buffer) return;
    if (buffer->data && buffer->bytes)
        spk_dma_free_coherent(buffer->data, static_cast<unsigned long>(buffer->bytes));
    *buffer = {};
}

uint64_t gpu_now_ns(void)
{
    return uint64_t(spk_uptime_us()) * 1000ULL;
}

void gpu_sleep_ns(uint64_t ns)
{
    if (ns >= 1000000ULL)
    {
        spk_msleep(static_cast<unsigned long>(ns / 1000000ULL));
    }
    else if (ns > 0)
    {
        unsigned long us = static_cast<unsigned long>((ns + 999ULL) / 1000ULL);
        spk_udelay(us ? us : 1UL);
    }
}

uint32_t gpu_boot_display_ready(void)
{
    return __atomic_load_n(&g_boot_display_rdy, __ATOMIC_ACQUIRE);
}

void gpu_boot_display_release(void)
{
    __atomic_store_n(&g_boot_display_rdy, 1U, __ATOMIC_RELEASE);
}

} // extern "C"

/* ---- Bit-exact CPU G2D reference + GpuHostServices callbacks --------------- */

struct G2DSurface
{
    G2DSurfaceDesc desc;
};

namespace {

bool valid_surface_desc(const G2DSurfaceDesc &desc)
{
    if (!desc.width || !desc.height || desc.width > 8192 || desc.height > 8192) return false;
    if (desc.format != G2D_RGBA8888 && desc.format != G2D_BGRA8888) return false;
    if (desc.alpha_mode != G2D_ALPHA_STRAIGHT && desc.alpha_mode != G2D_ALPHA_OPAQUE) return false;
    const uint64_t row_bytes = uint64_t(desc.width) * 4ULL;
    if (desc.stride_bytes < row_bytes) return false;
    if (desc.stride_bytes > (~0ULL) / desc.height) return false;
    return true;
}

G2DStatus host_surface_wrap(G2DSurfaceView *view, const G2DSurfaceDesc *desc, void *pixels,
                            uint64_t bytes, uint32_t access)
{
    if (!view || !desc || !pixels || !valid_surface_desc(*desc)) return G2D_INVALID;
    if (access == 0 || (access & ~G2D_ACCESS_READ_WRITE) != 0) return G2D_INVALID;
    const uint64_t need = uint64_t(desc->height - 1) * desc->stride_bytes + uint64_t(desc->width) * 4ULL;
    if (bytes < need) return G2D_INVALID;
    if (bytes > (~uintptr_t(0)) - reinterpret_cast<uintptr_t>(pixels)) return G2D_INVALID;
    view->desc   = *desc;
    view->pixels = pixels;
    view->bytes  = bytes;
    view->access = access;
    return G2D_OK;
}

G2DStatus host_surface_describe(const G2DSurface *surface, G2DSurfaceDesc *desc)
{
    if (!surface || !desc) return G2D_INVALID;
    *desc = surface->desc;
    return G2D_OK;
}

uint32_t pack_color_word(uint32_t format, G2DColor color)
{
    const uint8_t first = (format == G2D_RGBA8888) ? color.r : color.b;
    const uint8_t third = (format == G2D_RGBA8888) ? color.b : color.r;
    return uint32_t(first) | (uint32_t(color.g) << 8) | (uint32_t(third) << 16) |
           (uint32_t(color.a) << 24);
}

inline uint32_t load_u32_unaligned(const uint8_t *p)
{
    uint32_t v;
    __builtin_memcpy(&v, p, 4);
    return v;
}

inline void store_u32_unaligned(uint8_t *p, uint32_t v)
{
    __builtin_memcpy(p, &v, 4);
}

G2DStatus host_execute(const G2DOperation *op)
{
    if (!op || !op->dst) return G2D_INVALID;
    G2DSurfaceView checked_dst{};
    if (host_surface_wrap(&checked_dst, &op->dst->desc, op->dst->pixels, op->dst->bytes,
                          op->dst->access) != G2D_OK ||
        !(op->dst->access & G2D_ACCESS_WRITE))
        return G2D_INVALID;

    const G2DSurfaceDesc &dst_desc = op->dst->desc;
    auto                 *dst_base = static_cast<uint8_t *>(op->dst->pixels);

    if (op->type == G2D_OP_FILL)
    {
        if (op->mode != 0) return G2D_UNSUPPORTED;
        int64_t x = op->rect.x, y = op->rect.y;
        int64_t w = op->rect.width, h = op->rect.height;
        if (x < 0)
        {
            w += x;
            x  = 0;
        }
        if (y < 0)
        {
            h += y;
            y  = 0;
        }
        if (w > int64_t(dst_desc.width) - x) w = int64_t(dst_desc.width) - x;
        if (h > int64_t(dst_desc.height) - y) h = int64_t(dst_desc.height) - y;
        if (w <= 0 || h <= 0) return G2D_OK;

        const uint32_t fill = pack_color_word(dst_desc.format, op->color);
        for (int64_t row = 0; row < h; ++row)
        {
            uint8_t *dst_row = dst_base + uint64_t(y + row) * dst_desc.stride_bytes + uint64_t(x) * 4ULL;
            for (int64_t col = 0; col < w; ++col)
                store_u32_unaligned(dst_row + uint64_t(col) * 4ULL, fill);
        }
        return G2D_OK;
    }

    if (op->type != G2D_OP_BLIT && op->type != G2D_OP_COMPOSITE) return G2D_UNSUPPORTED;
    if (op->type == G2D_OP_BLIT && op->mode > G2D_COPY_RGB_OPAQUE) return G2D_UNSUPPORTED;
    if (op->type == G2D_OP_COMPOSITE && op->mode > G2D_BLEND_LEGACY_PEEK_RESOLVE) return G2D_UNSUPPORTED;
    if (op->alpha_threshold > 255) return G2D_UNSUPPORTED;
    if (!op->src) return G2D_INVALID;

    G2DSurfaceView checked_src{};
    if (host_surface_wrap(&checked_src, &op->src->desc, op->src->pixels, op->src->bytes,
                          op->src->access) != G2D_OK ||
        !(op->src->access & G2D_ACCESS_READ))
        return G2D_INVALID;

    const G2DSurfaceDesc &src_desc = op->src->desc;
    const auto           *src_base = static_cast<const uint8_t *>(op->src->pixels);

    int64_t sx = op->rect.x, sy = op->rect.y;
    int64_t dx = op->dst_x, dy = op->dst_y;
    int64_t w = op->rect.width, h = op->rect.height;
    if (sx < 0)
    {
        w  += sx;
        dx -= sx;
        sx  = 0;
    }
    if (sy < 0)
    {
        h  += sy;
        dy -= sy;
        sy  = 0;
    }
    if (dx < 0)
    {
        w  += dx;
        sx -= dx;
        dx  = 0;
    }
    if (dy < 0)
    {
        h  += dy;
        sy -= dy;
        dy  = 0;
    }
    if (w > int64_t(dst_desc.width) - dx) w = int64_t(dst_desc.width) - dx;
    if (h > int64_t(dst_desc.height) - dy) h = int64_t(dst_desc.height) - dy;
    if (w > int64_t(src_desc.width) - sx) w = int64_t(src_desc.width) - sx;
    if (h > int64_t(src_desc.height) - sy) h = int64_t(src_desc.height) - sy;
    if (w <= 0 || h <= 0) return G2D_OK;

    gpu::nvidia::PixelDispatch dispatch{};
    dispatch.operation     = op->type;
    dispatch.mode          = op->mode;
    dispatch.threshold     = op->alpha_threshold;
    dispatch.swap_red_blue = (src_desc.format != dst_desc.format) ? 1U : 0U;

    const uintptr_t src_addr = reinterpret_cast<uintptr_t>(src_base + uint64_t(sy) * src_desc.stride_bytes + uint64_t(sx) * 4ULL);
    const uintptr_t dst_addr = reinterpret_cast<uintptr_t>(dst_base + uint64_t(dy) * dst_desc.stride_bytes + uint64_t(dx) * 4ULL);
    const bool      rev_y    = (src_base == dst_base) && (dy > sy || (dy == sy && dst_addr > src_addr));
    const bool      rev_x    = (src_base == dst_base) && (dy == sy) && (dx > sx);

    for (int64_t row_i = 0; row_i < h; ++row_i)
    {
        const int64_t  row     = rev_y ? (h - 1 - row_i) : row_i;
        const uint8_t *src_row = src_base + uint64_t(sy + row) * src_desc.stride_bytes + uint64_t(sx) * 4ULL;
        uint8_t       *dst_row = dst_base + uint64_t(dy + row) * dst_desc.stride_bytes + uint64_t(dx) * 4ULL;
        for (int64_t col_i = 0; col_i < w; ++col_i)
        {
            const int64_t  col = rev_x ? (w - 1 - col_i) : col_i;
            const uint32_t s   = load_u32_unaligned(src_row + uint64_t(col) * 4ULL);
            const uint32_t d   = load_u32_unaligned(dst_row + uint64_t(col) * 4ULL);
            store_u32_unaligned(dst_row + uint64_t(col) * 4ULL, gpu::nvidia::device_pixel(s, d, dispatch));
        }
    }
    return G2D_OK;
}

G2DStatus host_fill_rect(G2DSurfaceView *dst, const G2DRect *rect, G2DColor color)
{
    if (!dst || !rect) return G2D_INVALID;
    G2DOperation op{};
    op.type  = G2D_OP_FILL;
    op.dst   = dst;
    op.rect  = *rect;
    op.color = color;
    return host_execute(&op);
}

/* ---- Registered driver / display state & SpaceKernel DRM bridge ------------ */

enum class ActiveBackendKind : uint32_t
{
    None = 0,
    VmwareDx,
    Vmware2D,
    IntelSkylake,
    IntelHaswell,
    AmdVega10,
    NvidiaGsp,
};

struct XjgpuState
{
    ActiveBackendKind   kind;
    const char         *name;
    uint32_t            mode_width;
    uint32_t            mode_height;
    bool                has_driver;
    void               *driver_ctx;
    G2DDriverOps3       driver_ops;
    bool                has_display;
    bool                has_present_regions;
    void               *display_ctx;
    G2DDisplayRegionOps display_ops;
    void               *scanout_surface;
    G2DSurfaceDesc      scanout_desc;
    bool                scanout_seeded;
    struct spk_display *spk_disp;

    // Heap-allocated backend objects (zero static constructors!).
    gpu::VmwareBackend  *vmware_dx;
    gpu::VmwareSvga     *vmware_2d;
    gpu::SkylakeBackend *intel_skl;
    gpu::HaswellBackend *intel_hsw;
};

XjgpuState g_state{};

G2DStatus host_register_display(void *context, const G2DDisplayOps *ops)
{
    if (!context || !ops || ops->abi_version != G2D_DISPLAY_ABI_VERSION ||
        ops->struct_size < sizeof(G2DDisplayOps) || !ops->present)
        return G2D_INVALID;

    g_state.display_ctx         = context;
    g_state.display_ops         = {};
    g_state.display_ops.display = *ops;
    g_state.has_present_regions = false;
    if (ops->struct_size >= sizeof(G2DDisplayRegionOps))
    {
        const auto *region = reinterpret_cast<const G2DDisplayRegionOps *>(ops);
        if (region->present_regions)
        {
            g_state.display_ops.present_regions = region->present_regions;
            g_state.has_present_regions         = true;
        }
    }
    g_state.has_display = true;
    return G2D_OK;
}

G2DStatus host_register_driver(const G2DDriverDesc *desc, const G2DDriverOps3 *ops, void *context)
{
    if (!desc || !ops || !context || ops->abi_version != G2D_DRIVER_ABI_VERSION_3 ||
        ops->struct_size < sizeof(G2DDriverOps3) || !ops->single.create_surface ||
        !ops->single.release_surface || !ops->single.upload)
        return G2D_INVALID;

    g_state.driver_ctx = context;
    g_state.driver_ops = *ops;
    g_state.has_driver = true;
    if (desc->name) g_state.name = desc->name;

    if (ops->struct_size >= sizeof(G2DDriverDisplayOps3))
    {
        const auto *combined = reinterpret_cast<const G2DDriverDisplayOps3 *>(ops);
        if (combined->display)
        {
            const G2DStatus ds = host_register_display(context, combined->display);
            if (ds != G2D_OK) return ds;
        }
    }
    return G2D_OK;
}

G2DStatus host_register_image_capture(void *, const G2DImageOps *)
{
    return G2D_OK;
}

G2DStatus host_register_render(void *, GfxRenderCallback, const GpuPciDevice *, uint32_t, uint32_t)
{
    return G2D_OK;
}

GraphicsPerfStamp host_perf_begin(GraphicsPerfStage)
{
    return {0, 0};
}

void host_perf_end(GraphicsPerfStage, GraphicsPerfStamp, uint64_t, bool) {}

uint8_t host_cadence_requested()
{
    return 0;
}

void host_cadence_latched(uint8_t, uint64_t) {}

void host_cadence_record(uint64_t, uint64_t, bool, uint8_t) {}

void host_diagnostics(const char *format, va_list args)
{
    log_vfmt(format, args);
}

static const GpuHostServices g_host_services = {
    GpuHostServices::abi_version,
    sizeof(GpuHostServices),
    host_surface_wrap,
    host_surface_describe,
    host_execute,
    host_fill_rect,
    host_register_driver,
    host_register_display,
    host_register_image_capture,
    host_register_render,
    host_perf_begin,
    host_perf_end,
    host_cadence_requested,
    host_cadence_latched,
    host_cadence_record,
    host_diagnostics,
    host_sha256,
};

/* ---- SpaceKernel HAL display callbacks ------------------------------------- */

uint32_t fourcc_to_g2d_format(unsigned int fourcc)
{
    if (fourcc == SPK_FORMAT_XRGB8888 || fourcc == SPK_FORMAT_ARGB8888) return G2D_BGRA8888;
    if (fourcc == SPK_FORMAT_XBGR8888) return G2D_RGBA8888;
    return 0;
}

void release_scanout_surface()
{
    if (g_state.scanout_surface && g_state.has_driver && g_state.driver_ops.single.release_surface)
    {
        g_state.driver_ops.single.release_surface(g_state.driver_ctx, g_state.scanout_surface);
    }
    g_state.scanout_surface = nullptr;
    g_state.scanout_desc    = {};
    g_state.scanout_seeded  = false;
}

} // namespace

extern "C" int xjgpu_disp_check_cpp(void *, unsigned int format)
{
    return fourcc_to_g2d_format(format) ? 0 : -EINVAL;
}

extern "C" void xjgpu_disp_update_cpp(void *, const struct spk_display_fb *fb, const struct spk_rect *src,
                                      const struct spk_rect *clips, unsigned int count)
{
    if (!fb || !fb->pixels || !src) return;
    const uint32_t g2d_fmt = fourcc_to_g2d_format(fb->format);
    if (!g2d_fmt) return;

    const uint32_t mode_w = g_state.mode_width;
    const uint32_t mode_h = g_state.mode_height;
    if (mode_w == 0 || mode_h == 0) return;
    if (src->x1 < 0 || src->y1 < 0) return;
    if (uint64_t(src->x1) + mode_w > fb->width || uint64_t(src->y1) + mode_h > fb->height) return;
    if (fb->pitch < uint64_t(fb->width) * 4ULL) return;

    const uint8_t *origin = static_cast<const uint8_t *>(fb->pixels) +
                            uint64_t(src->y1) * fb->pitch + uint64_t(src->x1) * 4ULL;
    const uint64_t view_bytes = uint64_t(mode_h - 1) * fb->pitch + uint64_t(mode_w) * 4ULL;
    const G2DSurfaceDesc view_desc{mode_w, mode_h, fb->pitch, g2d_fmt, G2D_ALPHA_STRAIGHT};
    G2DSurfaceView       view{};
    if (host_surface_wrap(&view, &view_desc, const_cast<uint8_t *>(origin), view_bytes,
                          G2D_ACCESS_READ) != G2D_OK)
        return;

    G2DDamage damage{};
    for (unsigned int i = 0; i < count; ++i)
    {
        int x = clips[i].x1 - src->x1;
        int y = clips[i].y1 - src->y1;
        int w = clips[i].x2 - clips[i].x1;
        int h = clips[i].y2 - clips[i].y1;
        if (x < 0)
        {
            w += x;
            x  = 0;
        }
        if (y < 0)
        {
            h += y;
            y  = 0;
        }
        if (w <= 0 || h <= 0 || uint32_t(x) >= mode_w || uint32_t(y) >= mode_h) continue;
        if (uint64_t(x) + uint64_t(w) > mode_w) w = int(mode_w) - x;
        if (uint64_t(y) + uint64_t(h) > mode_h) h = int(mode_h) - y;
        if (w > 0 && h > 0) damage.add(G2DRect{x, y, uint32_t(w), uint32_t(h)});
    }
    if (damage.count == 0) damage.add(G2DRect{0, 0, mode_w, mode_h});

    // Path 1: VMware SVGA II 2D/FIFO fallback (no DX3D/GBObjects).
    if (g_state.kind == ActiveBackendKind::Vmware2D && g_state.vmware_2d)
    {
        const G2DRect bounds = damage.bounds();
        g_state.vmware_2d->present_cpu(view, &bounds, nullptr);
        return;
    }

    // Path 2: Full G2D Driver + Display hardware backend.
    if (!g_state.has_driver || !g_state.has_display) return;

    const G2DSurfaceDesc desired{mode_w, mode_h, uint64_t(mode_w) * 4ULL, g2d_fmt, G2D_ALPHA_STRAIGHT};
    if (!g_state.scanout_surface || g_state.scanout_desc.format != desired.format ||
        g_state.scanout_desc.width != desired.width || g_state.scanout_desc.height != desired.height)
    {
        release_scanout_surface();
        void           *surf = nullptr;
        const G2DStatus cs   = g_state.driver_ops.single.create_surface(g_state.driver_ctx, &desired, &surf);
        if (cs != G2D_OK || !surf) return;
        g_state.scanout_surface = surf;
        g_state.scanout_desc    = desired;
        g_state.scanout_seeded  = false;
    }

    G2DStatus up = G2D_OK;
    if (!g_state.scanout_seeded)
    {
        up = g_state.driver_ops.single.upload(g_state.driver_ctx, g_state.scanout_surface, &view);
        if (up != G2D_OK) return;
        damage        = {};
        damage.add(G2DRect{0, 0, mode_w, mode_h});
        g_state.scanout_seeded = true;
    }
    else if (g_state.driver_ops.upload_regions)
    {
        up = g_state.driver_ops.upload_regions(g_state.driver_ctx, g_state.scanout_surface, &view,
                                               damage.regions, damage.count);
    }
    else if (g_state.driver_ops.upload_region && damage.count == 1)
    {
        up = g_state.driver_ops.upload_region(g_state.driver_ctx, g_state.scanout_surface, &view,
                                              &damage.regions[0]);
    }
    else
    {
        up = g_state.driver_ops.single.upload(g_state.driver_ctx, g_state.scanout_surface, &view);
    }
    if (up != G2D_OK)
    {
        g_state.scanout_seeded = false;
        return;
    }

    if (g_state.has_present_regions && g_state.display_ops.present_regions)
    {
        g_state.display_ops.present_regions(g_state.display_ctx, g_state.scanout_surface,
                                            &g_state.scanout_desc, damage.regions, damage.count);
    }
    else if (g_state.display_ops.display.present_damage)
    {
        const G2DRect bounds = damage.bounds();
        g_state.display_ops.display.present_damage(g_state.display_ctx, g_state.scanout_surface,
                                                   &g_state.scanout_desc, &bounds);
    }
    else if (g_state.display_ops.display.present)
    {
        g_state.display_ops.display.present(g_state.display_ctx, g_state.scanout_surface,
                                            &g_state.scanout_desc);
    }
}

namespace {

/* ---- Backend probes (VMware SVGA -> Intel -> AMD Vega10 -> NVIDIA) --------- */

bool probe_vmware()
{
    for (uint32_t i = 0; i < g_pci_count; ++i)
    {
        const GpuPciDevice &pci = g_pci_slots[i].desc;
        if (pci.vendor != 0x15adU || pci.device != 0x0405U) continue;

        const uint32_t req_w = g_have_sysfb ? g_fbc.horizontal_resolution : 0U;
        const uint32_t req_h = g_have_sysfb ? g_fbc.vertical_resolution : 0U;

        // 1. Try full SVGA3D DX / GBObjects hardware backend first.
        auto *dx = static_cast<gpu::VmwareBackend *>(spk_kzalloc(sizeof(gpu::VmwareBackend)));
        if (dx)
        {
            new (dx) gpu::VmwareBackend();
            G2DStatus st = dx->initialize(pci, req_w, req_h);
            if (st != G2D_OK && !g_have_sysfb) st = dx->initialize(pci, 1024, 768);
            if (st == G2D_OK)
            {
                st = dx->install();
                if (st == G2D_OK) st = dx->install_display();
                if (st == G2D_OK)
                {
                    g_state.kind        = ActiveBackendKind::VmwareDx;
                    g_state.name        = "XJ380m-gpu VMware SVGA3D DX";
                    g_state.vmware_dx   = dx;
                    g_state.mode_width  = dx->display_width();
                    g_state.mode_height = dx->display_height();
                    return true;
                }
                dx->stop();
            }
            spk_kfree(dx);
        }

        // 2. Fall back to VMware SVGA II FIFO + VRAM 2D path (e.g. QEMU -vga vmware).
        auto *svga = static_cast<gpu::VmwareSvga *>(spk_kzalloc(sizeof(gpu::VmwareSvga)));
        if (svga)
        {
            new (svga) gpu::VmwareSvga();
            G2DStatus st = svga->start(pci, req_w, req_h);
            if (st != G2D_OK && !g_have_sysfb) st = svga->start(pci, 1024, 768);
            if (st == G2D_OK)
            {
                g_state.kind        = ActiveBackendKind::Vmware2D;
                g_state.name        = "XJ380m-gpu VMware SVGA II";
                g_state.vmware_2d   = svga;
                g_state.mode_width  = svga->width();
                g_state.mode_height = svga->height();
                return true;
            }
            svga->stop();
            spk_kfree(svga);
        }
    }
    return false;
}

bool probe_intel()
{
    if (!g_have_sysfb) return false;

    const G2DSurfaceDesc fb_desc{
        g_fbc.horizontal_resolution,
        g_fbc.vertical_resolution,
        uint64_t(g_fbc.pixels_per_scan_line) * 4ULL,
        g_fbc.pixel_format == kRGBR ? G2D_RGBA8888 : G2D_BGRA8888,
        G2D_ALPHA_STRAIGHT,
    };
    const uint64_t fb_bytes = uint64_t(g_fbc.pixels_per_scan_line) * g_fbc.vertical_resolution * 4ULL;
    G2DSurfaceView fb_view{};
    host_surface_wrap(&fb_view, &fb_desc, g_fbc.frame_buffer, fb_bytes, G2D_ACCESS_WRITE);

    for (uint32_t i = 0; i < g_pci_count; ++i)
    {
        const GpuPciDevice &pci = g_pci_slots[i].desc;
        if (pci.vendor != 0x8086U || (pci.class_code >> 16) != 3U) continue;

        const bool is_gen95 = gpu::intel_gen95(pci) != gpu::IntelGen95::None;
        const bool is_skl   = gpu::SkylakeGpu::supports(pci);
        if (is_gen95 || is_skl)
        {
            auto *skl = static_cast<gpu::SkylakeBackend *>(spk_kzalloc(sizeof(gpu::SkylakeBackend)));
            if (!skl) continue;
            new (skl) gpu::SkylakeBackend();

            gpu::SkylakeFirmwareRange fw{g_fb_phys, fb_bytes};
            G2DStatus                 st = skl->initialize(pci, nullptr, is_gen95, fw);
            if (st == G2D_OK)
            {
                G2DStatus disp_st = skl->configure_display(fb_desc, g_fb_phys);
                if (disp_st != G2D_OK && is_gen95 && fb_view.pixels)
                    disp_st = skl->configure_firmware_display(fb_view, g_fb_phys);

                if (disp_st == G2D_OK)
                {
                    st = skl->install(/*include_display=*/is_gen95);
                    if (st == G2D_OK && !g_state.has_display) st = skl->install_display();
                    if (st == G2D_OK && g_state.has_display)
                    {
                        g_state.kind        = ActiveBackendKind::IntelSkylake;
                        g_state.name        = is_gen95 ? "XJ380m-gpu Intel Gen9.5" : "XJ380m-gpu Intel Skylake";
                        g_state.intel_skl   = skl;
                        g_state.mode_width  = g_fbc.horizontal_resolution;
                        g_state.mode_height = g_fbc.vertical_resolution;
                        return true;
                    }
                }
                skl->stop();
            }
            spk_kfree(skl);
        }
        else if (gpu::HaswellGpu::supports(pci))
        {
            auto *hsw = static_cast<gpu::HaswellBackend *>(spk_kzalloc(sizeof(gpu::HaswellBackend)));
            if (!hsw) continue;
            new (hsw) gpu::HaswellBackend();

            G2DStatus st = hsw->initialize(pci, nullptr);
            if (st == G2D_OK)
            {
                if (hsw->configure_display(fb_desc, g_fb_phys) == G2D_OK &&
                    hsw->install() == G2D_OK && hsw->install_display() == G2D_OK)
                {
                    g_state.kind        = ActiveBackendKind::IntelHaswell;
                    g_state.name        = "XJ380m-gpu Intel Haswell";
                    g_state.intel_hsw   = hsw;
                    g_state.mode_width  = g_fbc.horizontal_resolution;
                    g_state.mode_height = g_fbc.vertical_resolution;
                    return true;
                }
                hsw->stop();
            }
            spk_kfree(hsw);
        }
    }
    return false;
}

bool probe_amd()
{
    if (!g_have_sysfb) return false;

    bool found_vega = false;
    for (uint32_t i = 0; i < g_pci_count; ++i)
    {
        const GpuPciDevice &pci = g_pci_slots[i].desc;
        if (pci.vendor == gpu::amd::kVendor && (pci.class_code >> 16) == 3U &&
            (pci.device == 0x687fU || pci.device == 0x6861U || pci.device == 0x6863U || pci.device == 0x6868U))
        {
            found_vega = true;
            break;
        }
    }
    if (!found_vega) return false;

    if (!gpu::amd::start_vega_probe(g_fbc, g_fb_phys, gpu::amd::VegaMode::Desktop)) return false;

    GpuPciDevice           pci{};
    gpu::amd::VegaBackend *renderer = nullptr;
    const uint64_t         deadline = gpu_now_ns() + 8000000000ULL;
    G2DStatus              st       = G2D_PENDING;
    while (st == G2D_PENDING && gpu_now_ns() < deadline)
    {
        st = gpu::amd::take_vega_renderer(pci, renderer);
        if (st == G2D_PENDING) spk_msleep(10);
    }
    if (st != G2D_OK || !renderer) return false;

    if (renderer->install() == G2D_OK && g_state.has_display)
    {
        g_state.kind        = ActiveBackendKind::AmdVega10;
        g_state.name        = "XJ380m-gpu AMD Vega10";
        g_state.mode_width  = g_fbc.horizontal_resolution;
        g_state.mode_height = g_fbc.vertical_resolution;
        return true;
    }
    renderer->stop();
    return false;
}

bool probe_nvidia()
{
    if (!g_have_sysfb) return false;

    bool found_nv = false;
    for (uint32_t i = 0; i < g_pci_count; ++i)
    {
        const GpuPciDevice &pci = g_pci_slots[i].desc;
        if (gpu::nvidia::supports_turing_pci(pci.vendor, pci.device) ||
            gpu::nvidia::supports_ampere_pci(pci.vendor, pci.device) ||
            gpu::nvidia::supports_ada_pci(pci.vendor, pci.device) ||
            gpu::nvidia::supports_blackwell_pci(pci.vendor, pci.device))
        {
            found_nv = true;
            break;
        }
    }
    if (!found_nv) return false;

    if (!gpu::nvidia::start_nvidia(g_fbc, g_fb_phys, /*render=*/true)) return false;

    gpu::nvidia::ReadyRenderer ready{};
    if (gpu::nvidia::take_renderer(ready) != G2D_OK || !ready.renderer) return false;

    if (ready.renderer->install() == G2D_OK && g_state.has_display)
    {
        g_state.kind        = ActiveBackendKind::NvidiaGsp;
        if (!g_state.name) g_state.name = "XJ380m-gpu NVIDIA GSP";
        g_state.mode_width  = g_fbc.horizontal_resolution;
        g_state.mode_height = g_fbc.vertical_resolution;
        GpuPciDevice              nv_pci{};
        gpu::nvidia::GspSession  *nv_session = nullptr;
        gpu::nvidia::BootRegisters nv_io{};
        if (gpu::nvidia::get_active_gsp(nv_pci, nv_session, nv_io))
        {
            gpu::nvidia::nouveau_hw_register(nv_pci, *nv_session, nv_io,
                                             g_state.mode_width, g_state.mode_height);
        }
        return true;
    }
    ready.renderer->stop();
    return false;
}

void cleanup_all()
{
    if (g_state.spk_disp)
    {
        spk_display_unregister(g_state.spk_disp);
        g_state.spk_disp = nullptr;
    }

    // Drain any background probe worker before tearing down hardware/module.
    const uint64_t wait_deadline = gpu_now_ns() + 2000000000ULL;
    while (__atomic_load_n(&g_active_workers, __ATOMIC_ACQUIRE) != 0 && gpu_now_ns() < wait_deadline)
        spk_msleep(10);

    release_scanout_surface();

    gpu::nvidia::nouveau_hw_unregister();

    if (g_state.has_driver && g_state.driver_ops.single.quiesce)
        g_state.driver_ops.single.quiesce(g_state.driver_ctx);

    if (g_state.vmware_dx)
    {
        spk_kfree(g_state.vmware_dx);
        g_state.vmware_dx = nullptr;
    }
    if (g_state.vmware_2d)
    {
        g_state.vmware_2d->stop();
        spk_kfree(g_state.vmware_2d);
        g_state.vmware_2d = nullptr;
    }
    if (g_state.intel_skl)
    {
        spk_kfree(g_state.intel_skl);
        g_state.intel_skl = nullptr;
    }
    if (g_state.intel_hsw)
    {
        spk_kfree(g_state.intel_hsw);
        g_state.intel_hsw = nullptr;
    }

    g_state.has_driver  = false;
    g_state.has_display = false;
    g_state.kind        = ActiveBackendKind::None;

    if (g_pci_registered)
    {
        xjgpu_hal_unregister_pci();
        g_pci_registered = false;
    }
    g_pci_count = 0;

    unmap_all_mmio();
}

} // namespace

/* ---- Extra C G2D symbol referenced by display_patch.h ---------------------- */

extern "C" G2DStatus g2d_blit(G2DSurfaceView *dst, int32_t dst_x, int32_t dst_y,
                              const G2DSurfaceView *src, const G2DRect *rect,
                              uint32_t mode, uint32_t alpha_threshold)
{
    if (!dst || !src || !rect) return G2D_INVALID;
    G2DOperation op{};
    op.type            = G2D_OP_BLIT;
    op.mode            = mode;
    op.dst             = dst;
    op.src             = src;
    op.rect            = *rect;
    op.dst_x           = dst_x;
    op.dst_y           = dst_y;
    op.alpha_threshold = alpha_threshold;
    return host_execute(&op);
}

/* ---- SpaceKernel module entry points --------------------------------------- */

extern "C" {

int xjgpu_init_cpp(void)
{
    if (spk_hal_version() < 2U) return -ENODEV;

    const int bind_rc = xj380_gpu_bind_host(&g_host_services);
    if (bind_rc != 0)
    {
        spk_printk("xjgpu: xj380_gpu_bind_host failed (%d)\n", bind_rc);
        return bind_rc;
    }

    const int pci_rc = xjgpu_hal_register_pci();
    if (pci_rc != 0)
    {
        spk_printk("xjgpu: spk_pci_driver_register failed (%d)\n", pci_rc);
        return pci_rc;
    }
    g_pci_registered = true;

    dlmain();

    if (g_pci_count == 0)
    {
        cleanup_all();
        return -ENODEV;
    }

    g_have_sysfb = false;
    if (spk_sysfb_get(&g_sysfb) == 0 && g_sysfb.virt && g_sysfb.width && g_sysfb.height &&
        g_sysfb.bpp == 32U && (g_sysfb.pitch & 3U) == 0)
    {
        g_fbc.frame_buffer          = static_cast<uint8_t *>(g_sysfb.virt);
        g_fbc.horizontal_resolution = g_sysfb.width;
        g_fbc.vertical_resolution   = g_sysfb.height;
        g_fbc.pixels_per_scan_line  = g_sysfb.pitch / 4U;
        g_fbc.pixel_format          = (g_sysfb.red_shift == 0) ? kRGBR : kBGRR;
        g_fb_phys                   = g_sysfb.physical;
        g_have_sysfb                = true;
    }

    // Signal that the firmware boot display is ready for takeover (DRM core
    // hands console ownership over cleanly via SPK_DISPLAY_TAKES_CONSOLE).
    gpu_boot_display_release();

    bool active = probe_vmware();
    if (!active) active = probe_intel();
    if (!active) active = probe_amd();
    if (!active) active = probe_nvidia();

    if (!active || g_state.mode_width == 0 || g_state.mode_height == 0)
    {
        spk_pr_info("xjgpu: no supported GPU backend activated; stepping aside\n");
        cleanup_all();
        return -ENODEV;
    }

    const char *desc = g_state.name ? g_state.name : "XJ380m-gpu hardware display";
    g_state.spk_disp = xjgpu_hal_register_display("xjgpu", desc, g_state.mode_width,
                                                  g_state.mode_height, &g_state);
    if (!g_state.spk_disp)
    {
        spk_pr_err("xjgpu: spk_display_register failed\n");
        cleanup_all();
        return -ENODEV;
    }

    spk_printk("xjgpu: active backend '%s' (%ux%u)\n", desc, g_state.mode_width, g_state.mode_height);
    return 0;
}

void xjgpu_exit_cpp(void)
{
    cleanup_all();
    spk_pr_info("xjgpu: unloaded\n");
}

} // extern "C"

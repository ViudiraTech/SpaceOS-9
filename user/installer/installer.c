/* Native SpaceOS setup (SPDX-License-Identifier: Apache-2.0). */
#include <splibc.h>

#define SECTOR 512UL
#define MIB (1024UL * 1024)
#define ESP_START 2048UL
#define GPT_ENTRIES 32UL /* 128 entries of 128 bytes */
#define BLKGETSIZE64 0x80081272UL
#define DRM(n, arg) ioctl(drm, 0xc0006400UL | (sizeof(arg) << 16) | (n), &(arg))

struct payload {
    char magic[8];
    u64 esp_bytes, root_bytes;
    u8 padding[SECTOR - 24];
};
struct disk {
    char name[32], model[64];
    u64 bytes;
    dev_t dev;
    ino_t ino;
};
struct gpt {
    u8 entries[GPT_ENTRIES * SECTOR];
    u8 primary[SECTOR], backup[SECTOR], mbr[SECTOR];
};

static struct payload payload;
static struct disk disks[32];
static int count, selected = -1, source = -1;
static const char *failure;
static int percent;
static u64 copied;
static u8 logo[5 + 80 * 112 * 3];
static u8 buffer[MIB], compressed[MIB];
static u64 source_size;

static int transfer(int fd, void *data, size_t size, u64 offset, int writing) {
    u8 *p = data;
    while (size) {
        ssize_t n = writing ? pwrite(fd, p, size, offset) : pread(fd, p, size, offset);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        p += n;
        size -= n;
        offset += n;
    }
    return 0;
}

static int read_attr(const char *name, const char *attr, char *out, size_t length) {
    char path[128];
    snprintf(path, sizeof(path), "/sys/class/block/%s/%s", name, attr);
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, out, length - 1);
    close(fd);
    if (n <= 0) return -1;
    while (n && (out[n - 1] == '\n' || out[n - 1] == '\r')) n--;
    out[n] = 0;
    for (ssize_t i = 0; i < n; i++)
        if (out[i] < ' ' || out[i] > '~') out[i] = '?';
    return 0;
}

static int eligible(const char *name) {
    char value[64];
    /* USB disks are removable in SpaceKernel, even when the bridge says otherwise. */
    if (strncmp(name, "nvme", 4) && strncmp(name, "sd", 2) &&
        strncmp(name, "hd", 2) && strncmp(name, "vd", 2)) return 0;
    return read_attr(name, "ro", value, sizeof(value)) == 0 && !strcmp(value, "0") &&
           read_attr(name, "removable", value, sizeof(value)) == 0 && !strcmp(value, "0") &&
           read_attr(name, "queue/logical_block_size", value, sizeof(value)) == 0 && !strcmp(value, "512");
}

static int disk_info(int fd, struct disk *d) {
    struct stat st;
    if (fstat(fd, &st) < 0 || (st.st_mode & S_IFMT) != S_IFBLK ||
        ioctl(fd, BLKGETSIZE64, &d->bytes) < 0 ||
        d->bytes < (ESP_START + GPT_ENTRIES + 2) * SECTOR + payload.esp_bytes + payload.root_bytes)
        return -1;
    /* Also refuse this hybrid ISO if exposed as a fixed or virtual disk. */
    u8 pvd[SECTOR];
    if (transfer(fd, pvd, sizeof(pvd), 16 * 2048, 0) < 0 ||
        (!memcmp(pvd + 1, "CD001", 5) && !memcmp(pvd + 40, "SPACEOS_SETUP", 13))) return -1;
    d->dev = st.st_rdev;
    d->ino = st.st_ino;
    return 0;
}

static void scan(void) {
    selected = -1;
    count = 0;
    DIR *dir = opendir("/sys/class/block");
    if (!dir) return;
    for (struct dirent *ent; count < (int)(sizeof(disks) / sizeof(disks[0])) && (ent = readdir(dir));) {
        const char *name = ent->d_name;
        struct disk *d = &disks[count];
        if (strlen(name) >= sizeof(d->name) || !eligible(name)) continue;
        char path[64];
        snprintf(path, sizeof(path), "/dev/%s", name);
        int fd = open(path, O_RDONLY);
        if (fd < 0) continue;
        int ok = disk_info(fd, d);
        close(fd);
        if (ok < 0) continue;
        strcpy(d->name, name);
        if (read_attr(name, "device_model", d->model, sizeof(d->model)) < 0) strcpy(d->model, "Internal drive");
        count++;
    }
    closedir(dir);
}

static void le(u8 *out, u64 value, unsigned n) {
    for (unsigned i = 0; i < n; i++) out[i] = value >> (8 * i);
}

static u32 crc32(const u8 *p, size_t len) {
    static u32 table[256];
    if (!table[1]) {
        for (unsigned i = 0; i < 256; i++) {
            u32 value = i;
            for (int bit = 0; bit < 8; bit++) value = (value >> 1) ^ (0xedb88320u & (0u - (value & 1)));
            table[i] = value;
        }
    }
    u32 crc = ~0u;
    while (len--) crc = (crc >> 8) ^ table[(crc ^ *p++) & 255];
    return ~crc;
}

static void gpt_header(u8 *out, u64 current, u64 other, u64 entries, u64 last,
                       const u8 *guid, u32 entries_crc) {
    memcpy(out, "EFI PART", 8);
    le(out + 8, 0x10000, 4);
    le(out + 12, 92, 4);
    le(out + 24, current, 8);
    le(out + 32, other, 8);
    le(out + 40, 2 + GPT_ENTRIES, 8);
    le(out + 48, last - GPT_ENTRIES - 1, 8);
    memcpy(out + 56, guid, 16);
    le(out + 72, entries, 8);
    le(out + 80, 128, 4);
    le(out + 84, 128, 4);
    le(out + 88, entries_crc, 4);
    le(out + 16, crc32(out, 92), 4);
}

static void gpt_entry(u8 *out, const u8 *type, const u8 *guid, u64 start, u64 length, const char *label) {
    memcpy(out, type, 16);
    memcpy(out + 16, guid, 16);
    le(out + 32, start, 8);
    le(out + 40, start + length - 1, 8);
    for (size_t i = 0; label[i]; i++) out[56 + i * 2] = label[i];
}

static void make_gpt(struct gpt *g, u64 last, const struct payload *p, u8 guid[48]) {
    static const u8 esp[] = {0x28,0x73,0x2a,0xc1,0x1f,0xf8,0xd2,0x11,0xba,0x4b,0x00,0xa0,0xc9,0x3e,0xc9,0x3b};
    static const u8 linux_fs[] = {0xaf,0x3d,0xc6,0x0f,0x83,0x84,0x72,0x47,0x8e,0x79,0x3d,0x69,0xd8,0x47,0x7d,0xe4};
    memset(g, 0, sizeof(*g));
    for (int i = 0; i < 48; i += 16) {
        guid[i + 7] = (guid[i + 7] & 15) | 0x40;
        guid[i + 8] = (guid[i + 8] & 63) | 0x80;
    }
    gpt_entry(g->entries, esp, guid + 16, ESP_START, p->esp_bytes / SECTOR, "SpaceOS EFI");
    gpt_entry(g->entries + 128, linux_fs, guid + 32, ESP_START + p->esp_bytes / SECTOR,
              p->root_bytes / SECTOR, "SpaceOS Root");
    u32 crc = crc32(g->entries, sizeof(g->entries));
    gpt_header(g->primary, 1, last, 2, last, guid, crc);
    gpt_header(g->backup, last, 1, last - GPT_ENTRIES, last, guid, crc);
    g->mbr[447] = 0;
    g->mbr[448] = 2;
    g->mbr[450] = 0xee;
    g->mbr[451] = g->mbr[452] = g->mbr[453] = 0xff;
    le(g->mbr + 454, 1, 4);
    le(g->mbr + 458, last > 0xffffffffUL ? 0xffffffffUL : last, 4);
    g->mbr[510] = 0x55;
    g->mbr[511] = 0xaa;
}

static int drm = -1, tty = -1;
static u32 *pixels, pitch, width, height, fb;
static struct glyph_record {
    u8 lo, hi, style, advance, w, h;
    i8 left, top;
    u8 alpha[40][40];
} font[1536];
static size_t glyph_count;
static int pointer_x = -1, pointer_y = -1;
static int scale, view_w, view_h;

enum {
    SIDEBAR_W = 176, FOOTER_H = 62,
    GUTTER = 24, BUTTON_W = 108, BUTTON_H = 34,
    STEP_Y = 132, STEP_PITCH = 43,
    DISK_Y = 184, DISK_PITCH = 29,
};

static int content_x(void) { return SIDEBAR_W + GUTTER; }
static int content_right(void) { return view_w - GUTTER; }
static int button_y(void) { return view_h - FOOTER_H + (FOOTER_H - BUTTON_H) / 2; }
static int next_x(void) { return content_right() - BUTTON_W; }
static int back_x(void) { return next_x() - BUTTON_W - 8; }
static int disk_rows(void) { return (view_h - FOOTER_H - DISK_Y - 42) / DISK_PITCH; }
static int first_disk(void) { return selected >= disk_rows() ? selected - disk_rows() + 1 : 0; }
static int inside(int x, int y, int w, int h) {
    return pointer_x >= x && pointer_x < x + w && pointer_y >= y && pointer_y < y + h;
}

static void rect(int x, int y, int w, int h, u32 colour) {
    if (!pixels) return;
    int left = x * scale, top = y * scale;
    int right = left + w * scale, bottom = top + h * scale;
    if (left < 0) left = 0;
    if (top < 0) top = 0;
    if (right > (int)width) right = width;
    if (bottom > (int)height) bottom = height;
    for (int row = top; row < bottom; row++)
        for (int col = left; col < right; col++) pixels[(size_t)row * pitch + col] = colour;
}

static int label(int x, int y, int style, const char *value, u32 colour, int limit) {
    int baseline = y + (style == 1 ? 27 : 16);
    while (*value) {
        unsigned c = (u8)*value++;
        if (c >= 0xe0 && c < 0xf0 && value[0] && value[1]) {
            c = ((c & 15) << 12) | (((u8)value[0] & 63) << 6) | ((u8)value[1] & 63);
            value += 2;
        }
        const struct glyph_record *g = NULL;
        for (size_t i = 0; i < glyph_count; i++)
            if (font[i].style == style && (font[i].lo | ((unsigned)font[i].hi << 8)) == c) { g = &font[i]; break; }
        if (!g) continue;
        if (x + g->advance > limit) break;
        if (y < 0) { x += g->advance; continue; }
        for (int row = 0; row < g->h; row++) for (int col = 0; col < g->w; col++) {
            u32 a = g->alpha[row][col];
            int px = (x + g->left + col) * scale;
            int py = (baseline - g->top + row) * scale;
            if (!a || px < 0 || py < 0 || px + scale > (int)width || py + scale > (int)height) continue;
            for (int i = 0; i < scale; i++) for (int j = 0; j < scale; j++) {
                u32 *p = &pixels[(size_t)(py + i) * pitch + px + j], bg = *p, rgb = 0;
                for (int s = 0; s <= 16; s += 8)
                    rgb |= ((((colour >> s) & 255) * a + ((bg >> s) & 255) * (255 - a) + 127) / 255) << s;
                *p = rgb;
            }
        }
        x += g->advance;
    }
    return x;
}

static void text(int x, int y, int style, const char *value, u32 colour) {
    label(x, y, style, value, colour, content_right());
}

static int text_width(const char *value, int style) {
    return label(0, -1, style, value, 0, view_w);
}

/* The fixed-size structs below are the x86_64 DRM legacy modeset UAPI. */
static int modeset(int fd) {
    u32 crtcs[16], connectors[16];
    struct { u64 fbs, crtcs, connectors, encoders; u32 nf, nc, nk, ne, limits[4]; } res = {0};
    drm = fd;
    if (DRM(0xa0, res) < 0 || !res.nc || !res.nk || res.nc > 16 || res.nk > 16) return -1;
    res.crtcs = (u64)crtcs;
    res.connectors = (u64)connectors;
    res.nf = res.ne = 0;
    if (DRM(0xa0, res) < 0 || !res.nc || !res.nk || res.nc > 16 || res.nk > 16) return -1;
    struct { u64 enc, modes, props, vals; u32 nm, np, ne, eid, id, type, type_id, connection, mmw, mmh, subpixel, pad; } conn = {0};
    u8 modes[128][68];
    conn.id = connectors[0];
    if (DRM(0xa7, conn) < 0 || !conn.nm || conn.nm > 128) return -1;
    conn.modes = (u64)modes;
    conn.np = conn.ne = 0;
    if (DRM(0xa7, conn) < 0 || !conn.nm || conn.nm > 128 || conn.connection != 1) return -1;
    width = modes[0][4] + ((u32)modes[0][5] << 8);
    height = modes[0][14] + ((u32)modes[0][15] << 8);
    if (width < 640 || height < 480 || width > 8192 || height > 8192) return -1;
    struct { u32 h, w, bpp, flags, handle, pitch; u64 size; } dumb = {height, width, 32, 0, 0, 0, 0};
    if (DRM(0xb2, dumb) < 0 || dumb.pitch % 4 || dumb.pitch / 4 < width || dumb.size < (u64)dumb.pitch * height)
        return -1;
    struct { u32 id, w, h, pitch, bpp, depth, handle; } framebuffer = {0, width, height, dumb.pitch, 32, 24, dumb.handle};
    struct { u32 handle, pad; u64 offset; } map = {dumb.handle, 0, 0};
    if (DRM(0xae, framebuffer) < 0 || DRM(0xb3, map) < 0) return -1;
    void *ptr = mmap(NULL, dumb.size, PROT_READ | PROT_WRITE, MAP_SHARED, drm, map.offset);
    if (ptr == MAP_FAILED) return -1;
    struct { u64 connectors; u32 count, crtc, fb, x, y, gamma, valid; u8 mode[68]; } set = {
        .connectors = (u64)connectors, .count = 1, .crtc = crtcs[0], .fb = framebuffer.id, .valid = 1,
    };
    memcpy(set.mode, modes[0], sizeof(set.mode));
    if (DRM(0xa2, set) < 0) {
        munmap(ptr, dumb.size);
        return -1;
    }
    pixels = ptr;
    pitch = dumb.pitch / 4;
    fb = framebuffer.id;
    scale = width / 640;
    if ((int)height / 480 < scale) scale = height / 480;
    view_w = (width + scale - 1) / scale;
    view_h = (height + scale - 1) / scale;
    return 0;
}

static void load_module(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd >= 0) {
        if (finit_module(fd, "", 0) < 0) printf("Setup: %s: %s\n", path, strerror(errno));
        close(fd);
    }
}

static void graphics(void) {
    int fd = open("/font.bin", O_RDONLY);
    if (fd < 0) return;
    struct stat st;
    int rc = fstat(fd, &st);
    if (!rc && st.st_size > 0 && (u64)st.st_size <= sizeof(font) && st.st_size % sizeof(font[0]) == 0) {
        glyph_count = st.st_size / sizeof(font[0]);
        rc = transfer(fd, font, st.st_size, 0, 0);
    }
    close(fd);
    if (rc < 0 || !glyph_count) return;
    for (size_t i = 0; i < glyph_count; i++)
        if (font[i].w > 40 || font[i].h > 40) return;
    fd = open("/logo.rgb", O_RDONLY);
    if (fd >= 0) {
        if (transfer(fd, logo, sizeof(logo), 0, 0) < 0) logo[0] = 0;
        close(fd);
    }
    tty = open("/dev/tty1", O_RDWR | O_NOCTTY);
    if (tty < 0 || ioctl(tty, 0x4b3a, (void *)1) < 0) return; /* KD_GRAPHICS */
    for (int i = 0; i < 16; i++) {
        char path[32];
        snprintf(path, sizeof(path), "/dev/dri/card%d", i);
        fd = open(path, O_RDWR);
        if (fd < 0) continue;
        if (!modeset(fd)) return;
        close(fd);
    }
    drm = -1;
    ioctl(tty, 0x4b3a, NULL); /* KD_TEXT */
}

enum { WELCOME, TARGET, REVIEW, WRITING, DONE, FAILED };
static int page;
static unsigned typed;
static const char confirm[] = "ERASE";
static const char *const titles[] = {"安装说明", "选择要分区的磁盘", "将更改写入磁盘？",
                                     "安装基本系统", "安装完成", "安装未完成"};
static const u32 ink = 0x162334, grey = 0x59667a, line = 0xd6dfe8, paper = 0xfafcfe;
static const u32 selection = 0x185977, warning = 0xa02c22, rail = 0x0a1020;

static void disk_size(const struct disk *disk, char out[24]) {
    u64 mib = disk->bytes / MIB;
    if (mib < 1024) snprintf(out, 24, "%lu MiB", mib);
    else snprintf(out, 24, "%lu.%lu GiB", mib / 1024, mib % 1024 * 10 / 1024);
}

static void sidebar(void) {
    rect(0, 0, SIDEBAR_W, view_h, rail);
    int x = 18;
    if (logo[0] == 80 && logo[1] == 112) {
        for (int y = 0; y < 42; y++) for (int i = 0; i < 30; i++) {
            const u8 *src = logo + 5 + ((y * 112 / 42) * 80 + i * 80 / 30) * 3;
            u32 rgb = ((u32)src[0] << 16) | ((u32)src[1] << 8) | src[2];
            rect(x + i, y + 26, 1, 1, rgb);
        }
    }
    text(x + 40, 24, 2, "SpaceOS 9", 0xffffff);
    text(x + 40, 47, 0, "安装程序", 0x9fb5cd);
    rect(x, 96, SIDEBAR_W - 2 * x, 1, 0x29384b);
    static const char *const steps[] = {"安装说明", "选择磁盘", "核对分区", "写入系统", "完成"};
    for (int i = 0; i <= DONE; i++) {
        int y = STEP_Y + i * STEP_PITCH;
        int current = page == i;
        if (current || (page <= REVIEW && i < page && inside(0, y, SIDEBAR_W, STEP_PITCH)))
            rect(0, y, SIDEBAR_W, STEP_PITCH, current ? 0x182e45 : 0x132337);
        if (current) rect(0, y, 3, STEP_PITCH, 0x60d7eb);
        if (i < page && page != FAILED) {
            for (int j = 0; j < 4; j++) rect(x + j, y + 20 + j, 2, 2, 0x60d7eb);
            for (int j = 0; j < 8; j++) rect(x + 4 + j, y + 23 - j, 2, 2, 0x60d7eb);
        }
        text(x + 22, y + 11, current ? 2 : 0, steps[i], current ? 0xffffff : 0xafc1d5);
    }
    text(x, button_y() + 7, 0, "x86_64   /   UEFI", 0x91a5bf);
}

static void button(int x, const char *title, int enabled) {
    int y = button_y();
    int hover = enabled && inside(x, y, BUTTON_W, BUTTON_H);
    int primary = x == next_x();
    u32 color = page == REVIEW ? warning : selection;
    if (primary || hover) rect(x, y, BUTTON_W, BUTTON_H, !enabled ? 0xe4ebf2 :
                               !primary ? 0xe1edf5 : hover ? color + 0x101010 : color);
    text(x + (BUTTON_W - text_width(title, 0)) / 2, y + 7, 0, title,
         !enabled ? grey : primary ? 0xffffff : selection);
}

static void disk_list(int x, int w) {
    int rows = disk_rows(), first = first_disk(), bottom = DISK_Y + rows * DISK_PITCH;
    int capacity = x + w - 108, model = x + (w < 560 ? 144 : 210);
    text(x, 114, 0, "确认写入后，所选磁盘上的原有分区将全部删除。", ink);
    rect(x, DISK_Y - 31, w, bottom - DISK_Y + 32, line);
    rect(x + 1, DISK_Y - 30, w - 2, 29, 0xe7eff5);
    text(x + 10, DISK_Y - 26, 0, "设备", ink);
    text(model, DISK_Y - 26, 0, "型号", ink);
    text(capacity, DISK_Y - 26, 0, "容量", ink);
    rect(x + 1, DISK_Y, w - 2, bottom - DISK_Y, 0xffffff);
    if (!count) {
        text(x + 12, DISK_Y + 13, 2, "没有可用的磁盘。", ink);
        text(x + 12, DISK_Y + 44, 0, "请检查磁盘连接，然后选择“重新检测”。", grey);
        text(x + 12, DISK_Y + 70, 0, "仅列出容量足够、逻辑扇区为 512 字节的内置磁盘。", grey);
    }
    for (int i = first; i < count && i < first + rows; i++) {
        int y = DISK_Y + (i - first) * DISK_PITCH;
        u32 fg = i == selected ? 0xffffff : ink;
        if (i == selected || inside(x, y, w, DISK_PITCH))
            rect(x + 1, y, w - 2, DISK_PITCH, i == selected ? selection : 0xe8eff2);
        char path[40], size[24];
        disk_size(&disks[i], size);
        snprintf(path, sizeof(path), "/dev/%s", disks[i].name);
        label(x + 10, y + 5, 0, path, fg, model - 8);
        label(model, y + 5, 0, disks[i].model, fg, capacity - 8);
        text(capacity, y + 5, 0, size, fg);
    }
    if (count) {
        char status[96];
        snprintf(status, sizeof(status), "共 %d 块磁盘。使用上下方向键选择，按回车继续。", count);
        text(x, bottom + 8, 0, status, grey);
    }
}

static void review(int x, int w) {
    const struct disk *d = &disks[selected];
    char buf[128], size[24], entered[sizeof(confirm)] = {0};
    disk_size(d, size);
    snprintf(buf, sizeof(buf), "/dev/%s   %s", d->name, size);
    text(x, 114, 2, buf, ink);
    text(x, 139, 0, d->model, grey);
    text(x, 174, 2, "此操作将删除该磁盘上的所有分区和数据。", warning);
    text(x, 205, 0, "将创建 GPT 分区表和以下两个分区：", ink);
    rect(x, 232, w, 1, line);
    for (int i = 0; i < 2; i++) {
        int y = 239 + i * 28;
        text(x + 8, y, 0, i ? "根分区  /" : "EFI 系统分区", ink);
        text(x + w / 2, y, 0, i ? "ext4" : "FAT32", ink);
        snprintf(buf, sizeof(buf), "%lu MiB", (i ? payload.root_bytes : payload.esp_bytes) / MIB);
        text(x + w - 102, y, 0, buf, ink);
    }
    rect(x, 294, w, 1, line);
    u64 unused = (d->bytes - payload.root_bytes - payload.esp_bytes - ESP_START * SECTOR - (GPT_ENTRIES + 1) * SECTOR) / MIB;
    snprintf(buf, sizeof(buf), "剩余 %lu MiB 不分配。", unused);
    text(x, 301, 0, buf, grey);
    text(x, 341, 0, "确认清除这块磁盘，请输入 ERASE：", ink);
    memcpy(entered, confirm, typed);
    rect(x, 369, w, 32, selection);
    rect(x + 1, 370, w - 2, 30, 0xffffff);
    int caret = label(x + 8, 375, 0, entered, ink, x + w - 8);
    rect(caret + 1, 376, 1, 18, ink);
}

static void render(void) {
    if (!pixels) {
        printf("\nSpaceOS 9 安装程序：%s\n", titles[page]);
        if (page == TARGET) {
            if (!count) puts("没有可用的磁盘。按 R 重新检测。");
            for (int i = 0; i < count; i++) {
                char size[24];
                disk_size(&disks[i], size);
                printf("%c /dev/%s  %s  %s\n", i == selected ? '>' : ' ', disks[i].name, size, disks[i].model);
            }
            puts("N/P 选择，回车继续，R 重新检测，B 返回。");
        } else if (page == REVIEW) {
            printf("将清除 /dev/%s 的全部数据。输入 ERASE 并按回车确认。(%u/5)\n", disks[selected].name, typed);
        } else if (page == WRITING) printf("%d%%\n", percent);
        else if (page == FAILED) printf("%s\n按回车关机。\n", failure);
        else if (page == DONE) puts("移除安装介质后按回车重新启动。");
        else puts("按回车继续。");
        return;
    }
    int x = content_x(), w = content_right() - x, footer = view_h - FOOTER_H;
    sidebar();
    rect(SIDEBAR_W, 0, view_w - SIDEBAR_W, view_h, paper);
    text(x, 32, 1, titles[page], ink);
    rect(x, 85, w, 1, line);
    const char *action = "继续";
    if (page == WELCOME) {
        text(x, 118, 0, "安装程序将使用整块磁盘安装 SpaceOS 9。", ink);
        text(x, 145, 0, "如果需要保留磁盘上的文件，请先备份。", ink);
        text(x, 201, 2, "安装方式", ink);
        rect(x, 230, w, 1, line);
        text(x, 242, 0, "安装来源", grey);
        text(x + 114, 242, 0, "本地安装介质", ink);
        text(x, 272, 0, "引导方式", grey);
        text(x + 114, 272, 0, "UEFI（Limine）", ink);
        text(x, 302, 0, "分区方式", grey);
        text(x + 114, 302, 0, "自动分区，使用整块磁盘", ink);
        text(x, 358, 0, "下一步选择磁盘。在您确认之前，不会写入磁盘。", ink);
    } else if (page == TARGET) {
        disk_list(x, w);
        button(x, "重新检测 (R)", 1);
    } else if (page == REVIEW) {
        review(x, w);
        action = "清除并安装";
    } else if (page == WRITING) {
        char buf[128];
        u64 total = payload.esp_bytes + payload.root_bytes;
        const char *phase = copied == total ? "正在保存分区表" :
                            copied < payload.esp_bytes ? "正在写入引导分区" : "正在写入根文件系统";
        snprintf(buf, sizeof(buf), "%s：/dev/%s", phase, disks[selected].name);
        text(x, 126, 0, buf, ink);
        rect(x, 165, w, 19, line);
        rect(x + 1, 166, w - 2, 17, 0xffffff);
        rect(x + 1, 166, (w - 2) * percent / 100, 17, selection);
        snprintf(buf, sizeof(buf), "%lu / %lu MiB", copied / MIB, total / MIB);
        text(x, 195, 0, buf, grey);
        snprintf(buf, sizeof(buf), "%d%%", percent);
        text(content_right() - text_width(buf, 0), 195, 0, buf, ink);
        text(x, 248, 0, "请勿关闭计算机或移除安装介质。", ink);
        action = NULL;
    } else if (page == DONE) {
        text(x, 124, 0, "已安装 SpaceOS 9。请移除安装介质，然后重新启动。", ink);
        text(x, 156, 0, "首次启动时，选择默认的安全图形模式即可。", ink);
        action = "重新启动";
    } else {
        text(x, 126, 0, failure, warning);
        action = "关机";
    }
    rect(x, footer, w, 1, line);
    if (page == TARGET || page == REVIEW) button(back_x(), "返回", 1);
    if (action) button(next_x(), action, (page != TARGET || selected >= 0) && (page != REVIEW || typed == 5));
    if (pointer_x >= 0) {
        for (int i = 0; i < 15; i++) {
            int len = i < 11 ? i * 3 / 4 + 1 : 15 - i;
            rect(pointer_x, pointer_y + i, len, 1, 0x151515);
            if (len > 2) rect(pointer_x + 1, pointer_y + i, len - 2, 1, 0xffffff);
        }
    }
    struct { u32 fb, flags, colour, count; u64 clips; } dirty = {fb, 0, 0, 0, 0};
    DRM(0xb1, dirty);
}

static int flush(int fd) {
    return (int)__syscall_ret(__syscall6(74, fd, 0, 0, 0, 0, 0)); /* fsync */
}

/* LZ4 block lengths use extension bytes when the token nibble is 15. */
static int block_length(size_t *in, size_t size, size_t *length) {
    if (*length == 15) {
        unsigned extra;
        do {
            if (*in == size) return -1;
            extra = compressed[(*in)++];
            *length += extra;
        } while (extra == 255);
    }
    return 0;
}

static int decode_block(size_t size, size_t expected) {
    size_t in = 0, out = 0;
    while (in < size) {
        unsigned token = compressed[in++];
        size_t literals = token >> 4, match = token & 15;
        if (block_length(&in, size, &literals) < 0 || literals > size - in || literals > expected - out)
            return -1;
        memcpy(buffer + out, compressed + in, literals);
        in += literals;
        out += literals;
        if (in == size) return out == expected ? 0 : -1;
        if (size - in < 2) return -1;
        unsigned distance = compressed[in] | (unsigned)compressed[in + 1] << 8;
        in += 2;
        if (!distance || distance > out || block_length(&in, size, &match) < 0 || match + 4 > expected - out)
            return -1;
        size_t end = out + match + 4;
        while (out < end) {
            buffer[out] = buffer[out - distance];
            out++;
        }
    }
    return -1;
}

static int read_chunk(u64 *offset, size_t expected) {
    u32 header[2]; /* x86_64 installer: on-media fields are little-endian. */
    if (*offset > source_size || source_size - *offset < SECTOR ||
        transfer(source, header, sizeof(header), *offset, 0) < 0) return -1;
    *offset += SECTOR;
    size_t size = header[0];
    size_t span = (size + SECTOR - 1) / SECTOR * SECTOR;
    if (!size || size > expected || span > source_size - *offset ||
        transfer(source, size == expected ? buffer : compressed, size, *offset, 0) < 0 ||
        (size < expected && decode_block(size, expected) < 0) || crc32(buffer, expected) != header[1])
        return -1;
    *offset += span;
    return 0;
}

static int install(void) {
    const struct disk *chosen = &disks[selected];
    struct disk now = {0};
    char path[64];
    snprintf(path, sizeof(path), "/dev/%s", chosen->name);
    failure = "无法打开所选磁盘，或磁盘已经更换。未写入数据。";
    if (!eligible(chosen->name)) return -1;
    int fd = open(path, O_RDWR);
    if (fd < 0) return -1;
    int rc = -1;
    if (disk_info(fd, &now) < 0 || now.bytes != chosen->bytes || now.dev != chosen->dev || now.ino != chosen->ino) goto end;
    u64 last = now.bytes / SECTOR - 1;
    struct gpt g;
    u8 guid[48];
    failure = "无法生成磁盘标识符。未写入数据。";
    int random = open("/dev/urandom", O_RDONLY);
    if (random < 0) goto end;
    ssize_t n = read(random, guid, sizeof(guid));
    close(random);
    if (n != sizeof(guid)) goto end;
    make_gpt(&g, last, &payload, guid);

    page = WRITING;
    render();
    failure = "写入失败，磁盘上的数据可能不完整。请检查磁盘后重新安装。";
    /* Invalidate both old tables before replacing partitions; publish GPT last. */
    memset(buffer, 0, (2 + GPT_ENTRIES) * SECTOR);
    if (transfer(fd, buffer, (2 + GPT_ENTRIES) * SECTOR, 0, 1) < 0 ||
        transfer(fd, buffer, (1 + GPT_ENTRIES) * SECTOR, (last - GPT_ENTRIES) * SECTOR, 1) < 0 || flush(fd) < 0)
        goto end;
    u64 total = payload.esp_bytes + payload.root_bytes;
    u64 offset = SECTOR;
    for (u64 done = 0; done < total;) {
        u64 remaining = (done < payload.esp_bytes ? payload.esp_bytes : total) - done;
        size_t chunk = remaining > sizeof(buffer) ? sizeof(buffer) : remaining;
        if (read_chunk(&offset, chunk) < 0) goto bad_payload;
        if (transfer(fd, buffer, chunk, ESP_START * SECTOR + done, 1) < 0) goto end;
        done += chunk;
        int next = 95 * done / total;
        copied = done;
        if (next != percent || done == payload.esp_bytes) {
            percent = next;
            render();
        }
    }
    if (offset != source_size) goto bad_payload;
    if (flush(fd) < 0 ||
        transfer(fd, g.entries, sizeof(g.entries), (last - GPT_ENTRIES) * SECTOR, 1) < 0 ||
        transfer(fd, g.backup, SECTOR, last * SECTOR, 1) < 0 ||
        transfer(fd, g.entries, sizeof(g.entries), 2 * SECTOR, 1) < 0 ||
        transfer(fd, g.primary, SECTOR, SECTOR, 1) < 0 ||
        transfer(fd, g.mbr, SECTOR, 0, 1) < 0 || flush(fd) < 0) goto end;
    percent = 100;
    rc = 0;
    goto end;
bad_payload:
    failure = "安装介质读取失败或镜像损坏。请更换安装介质后重试。";
    errno = EIO;
end:
    close(fd);
    return rc;
}

static int valid_payload(void) {
    source = open("/dev/install-image", O_RDONLY);
    if (source < 0 || ioctl(source, BLKGETSIZE64, &source_size) < 0 || source_size <= SECTOR ||
        source_size > 1024 * MIB || transfer(source, &payload, sizeof(payload), 0, 0) < 0 ||
        memcmp(payload.magic, "SPKINST2", 8)) return 0;
    /* Bound the advertised output by the number of possible chunk headers. */
    u64 chunk_limit = (source_size - SECTOR) / (2 * SECTOR);
    return payload.esp_bytes >= 64 * MIB && payload.esp_bytes / MIB <= chunk_limit &&
           payload.root_bytes > 0 && payload.root_bytes / MIB <= chunk_limit &&
           payload.esp_bytes % SECTOR == 0 && payload.root_bytes % SECTOR == 0 &&
           (payload.esp_bytes + MIB - 1) / MIB + (payload.root_bytes + MIB - 1) / MIB <= chunk_limit;
}

struct input_absinfo {
    i32 value, minimum, maximum, fuzz, flat, resolution;
};

static int absolute_pointer(int fd, u16 axis, i32 value, int extent, int *position) {
    struct input_absinfo info;
    /* Linux EVIOCGABS(axis); the units and limits depend on the device. */
    if (extent <= 0 || ioctl(fd, 0x80184540UL + axis, &info) < 0 ||
        info.maximum <= info.minimum) return 0;
    i64 offset = (i64)value - info.minimum;
    i64 span = (i64)info.maximum - info.minimum;
    if (offset < 0) offset = 0;
    if (offset > span) offset = span;
    *position = (int)(offset * (extent - 1) / span);
    return 1;
}

static int next_key(void) {
    static int initialized, serial = -1;
    static struct pollfd fds[65];
    static unsigned next_device;
    if (!initialized) {
        initialized = 1;
        for (unsigned i = 0; i < 65; i++) fds[i].fd = -1;
        serial = open("/dev/ttyS0", O_RDONLY | O_NONBLOCK | O_NOCTTY);
        if (serial >= 0) {
            struct termios t;
            if (ioctl(serial, TCGETS, &t) == 0) {
                t.c_lflag &= ~(ICANON | ECHO | ISIG);
                t.c_cc[6] = 1; /* VMIN */
                t.c_cc[5] = 0; /* VTIME */
                ioctl(serial, TCSETS, &t);
            }
        }
    }
    /* Each evdev open has its own queue. Keep it across redraws and rescan
     * missing nodes so hotplug works without dropping unread key presses. */
    fds[0] = (struct pollfd){.fd = serial, .events = POLLIN};
    for (int i = 0; i < 64; i++) {
        if (fds[i + 1].fd >= 0) continue;
        char path[32];
        snprintf(path, sizeof(path), "/dev/input/event%d", i);
        int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        fds[i + 1] = (struct pollfd){.fd = fd, .events = POLLIN};
    }
    int key = 0, moved = 0;
    unsigned first = next_device;
    if (poll(fds, 65, 800) > 0) {
        for (unsigned step = 0; step < 65 && !key; step++) {
            unsigned i = (first + step) % 65;
            if (fds[i].revents & (POLLERR | POLLHUP | POLLNVAL)) {
                close(fds[i].fd);
                fds[i].fd = -1;
                if (!i) serial = -1;
                continue;
            }
            if (!(fds[i].revents & POLLIN)) continue;
            next_device = (i + 1) % 65;
            if (!i) {
                unsigned char ch;
                if (read(serial, &ch, 1) == 1) key = ch;
                continue;
            }
            struct { i64 sec, usec; u16 type, code; i32 value; } event;
            for (unsigned budget = 0; budget < 64; budget++) {
                if (read(fds[i].fd, &event, sizeof(event)) != sizeof(event)) break;
                if (pixels && event.type == 3 && event.code <= 1) {
                    int extent = event.code == 0 ? view_w : view_h;
                    int position;
                    if (absolute_pointer(fds[i].fd, event.code, event.value, extent, &position)) {
                        if (pointer_x < 0) { pointer_x = view_w / 2; pointer_y = view_h / 2; }
                        if (event.code == 0) pointer_x = position;
                        else pointer_y = position;
                        moved = 1;
                    }
                    continue;
                }
                if (pixels && event.type == 2 && (event.code == 0 || event.code == 1)) {
                    if (pointer_x < 0) { pointer_x = view_w / 2; pointer_y = view_h / 2; }
                    int *v = event.code == 0 ? &pointer_x : &pointer_y;
                    int max = (event.code == 0 ? view_w : view_h) - 1;
                    i64 next = (i64)*v + event.value / scale;
                    *v = next < 0 ? 0 : next > max ? max : (int)next;
                    moved = 1;
                    continue;
                }
                if (page == TARGET && event.type == 2 && event.code == 8 && event.value) {
                    key = event.value > 0 ? 'p' : 'n';
                    break;
                }
                if (event.type != 1 || event.value != 1) continue;
                if (event.code == 272 && pointer_x >= 0) {
                    if (inside(next_x(), button_y(), BUTTON_W, BUTTON_H)) key = '\n';
                    else if (inside(back_x(), button_y(), BUTTON_W, BUTTON_H)) key = 27;
                    else if (page == TARGET && inside(content_x(), button_y(), BUTTON_W, BUTTON_H)) key = 'r';
                    else if (page <= REVIEW && inside(0, STEP_Y, SIDEBAR_W, 3 * STEP_PITCH)) {
                        int step = (pointer_y - STEP_Y) / STEP_PITCH;
                        if (step < page) { page = step; typed = 0; }
                        key = 256;
                    } else if (page == TARGET && inside(content_x(), DISK_Y, content_right() - content_x(),
                                                        disk_rows() * DISK_PITCH)) {
                        int row = (pointer_y - DISK_Y) / DISK_PITCH + first_disk();
                        if (row < count) selected = row;
                        key = 256;
                    }
                    if (key) break;
                }
                switch (event.code) {
                    case 1: key = 27; break;
                    case 14: key = 127; break;
                    case 28: case 96: key = '\n'; break;
                    case 103: case 25: key = 'p'; break;
                    case 108: case 49: key = 'n'; break;
                    case 30: key = 'a'; break;
                    case 18: key = 'e'; break;
                    case 19: key = 'r'; break;
                    case 31: key = 's'; break;
                    case 48: key = 'b'; break;
                }
                if (key) break;
            }
        }
    }
    if (!key && moved) return 256;
    if (key >= 'A' && key <= 'Z') key += 'a' - 'A';
    return key == '\r' ? '\n' : key;
}

#include <init_mounts.h>

int main(void) {
    if (init_mounts()) {
        printf("PID 1: early mount failed (errno %d)\n", errno);
        return 1;
    }
    load_module("/usb.ko");
    load_module("/simplefb.ko");
    graphics();
    printf("SpaceOS native installer: %s\n", pixels ? "graphical" : "text mode");
    if (!valid_payload()) {
        page = FAILED;
        failure = "找不到系统镜像或镜像损坏。请检查安装介质。";
    }
    render();
    for (;;) {
        int key = next_key();
        if (!key) continue;
        if (key == 256) { render(); continue; }
        if (page == WELCOME && key == '\n') { scan(); page = TARGET; }
        else if (page == TARGET) {
            if (key == 27 || key == 'b') page = WELCOME;
            else if (key == 'r') scan();
            else if (key == 'n' && count) selected = (selected + 1) % count;
            else if (key == 'p' && count) selected = selected <= 0 ? count - 1 : selected - 1;
            else if (key == '\n' && selected >= 0) { typed = 0; page = REVIEW; }
        } else if (page == REVIEW) {
            if (key == 27 || key == 'b') page = TARGET;
            else if (key == 127 || key == 8) { if (typed) typed--; }
            else if (typed == sizeof(confirm) - 1 && key == '\n') {
                if (install() == 0) { page = DONE; printf("SPK_INSTALL_OK\n"); }
                else { page = FAILED; printf("Setup: %s (%s)\n", failure, strerror(errno)); }
            } else if (typed < sizeof(confirm) - 1 && key == confirm[typed] + 'a' - 'A') typed++;
            else if (key != '\n') typed = 0;
        } else if ((page == DONE || page == FAILED) && key == '\n') {
            if (reboot(page == DONE ? RB_AUTOBOOT : RB_POWER_OFF) < 0) {
                failure = "无法自动重启或关机，请手动关闭计算机。";
                page = FAILED;
            }
        }
        render();
    }
}

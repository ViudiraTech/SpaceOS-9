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
static u8 buffer[MIB];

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
    u32 crc = ~0u;
    while (len--) {
        crc ^= *p++;
        for (int bit = 0; bit < 8; bit++) crc = (crc >> 1) ^ (0xedb88320u & (0u - (crc & 1)));
    }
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
    HEADER_H = 72, SIDEBAR_W = 172, FOOTER_H = 64,
    GUTTER = 24, BUTTON_W = 117, BUTTON_H = 32,
    STEP_Y = 128, STEP_PITCH = 42, STEP_H = 32,
    DISK_Y = 164, DISK_PITCH = 39, DISK_H = 32, DISK_ROWS = 5,
};

static int content_x(void) { return SIDEBAR_W + GUTTER; }
static int content_right(void) { return view_w - GUTTER; }
static int button_y(void) { return view_h - FOOTER_H + (FOOTER_H - BUTTON_H) / 2; }
static int next_x(void) { return content_right() - BUTTON_W; }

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

static void rounded(int x, int y, int w, int h, int r, u32 color) {
    for (int dy = 0; dy < h; dy++) {
        int edge = dy < r ? r - dy - 1 : dy >= h - r ? dy - (h - r) : 0;
        int inset = 0;
        while ((r - inset) * (r - inset) + edge * edge > r * r) inset++;
        rect(x + inset, y + dy, w - 2 * inset, 1, color);
    }
}

static void text(int x, int y, int style, const char *value, u32 colour) {
    int baseline = y + (style == 1 ? 31 : 16);
    while (*value && x < content_right() - 8) {
        unsigned c = (u8)*value++;
        if (c >= 0xe0 && c < 0xf0 && value[0] && value[1]) {
            c = ((c & 15) << 12) | (((u8)value[0] & 63) << 6) | ((u8)value[1] & 63);
            value += 2;
        }
        const struct glyph_record *g = NULL;
        for (size_t i = 0; i < glyph_count; i++)
            if (font[i].style == style && (font[i].lo | ((unsigned)font[i].hi << 8)) == c) { g = &font[i]; break; }
        if (!g) continue;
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
static const char *const titles[] = {"安装 SpaceOS 9", "选择安装磁盘", "确认写入磁盘",
                                     "正在安装系统", "安装完成", "安装已停止"};

static void disk_size(const struct disk *disk, char out[24]) {
    if (disk->bytes < (1UL << 30)) snprintf(out, 24, "%lu MiB", disk->bytes / MIB);
    else snprintf(out, 24, "%lu GiB", disk->bytes >> 30);
}

static void render(void) {
    const u32 white = 0x162439, muted = 0x536580, blue = 0x2158c4, warning = 0x872e25;
    if (!pixels) {
        printf("\nSpaceOS Setup | %s\n", titles[page]);
        if (page == TARGET) {
            if (!count) printf("No eligible disk. Press R to rescan.\n");
            for (int i = 0; i < count; i++) {
                char size[24];
                disk_size(&disks[i], size);
                printf("%c /dev/%s  %s  %s\n", i == selected ? '>' : ' ', disks[i].name, size, disks[i].model);
            }
            printf("N/P choose, Enter reviews, R rescans, B goes back.\n");
        } else if (page == REVIEW) {
            printf("ALL PARTITIONS ON /dev/%s WILL BE ERASED. Type ERASE then Enter. (%u/5)\n", disks[selected].name, typed);
        } else if (page == WRITING) printf("%d%%\n", percent);
        else if (page == FAILED) printf("%s\nPress Enter to shut down.\n", failure);
        else if (page == DONE) printf("Remove the installation media, then press Enter to reboot.\n");
        else printf("Offline installation. Press Enter to continue.\n");
        return;
    }
    int x = content_x(), w = content_right() - x;
    int footer = view_h - FOOTER_H, buttons = button_y();
    rect(0, 0, view_w, view_h, 0xf7f8fb);
    rect(0, 0, view_w, HEADER_H, 0x17345a);
    rect(0, HEADER_H, SIDEBAR_W, view_h - HEADER_H, 0xedf2f8);
    rect(SIDEBAR_W, HEADER_H, 1, view_h - HEADER_H, 0xd9e0ea);
    rounded(24, 22, 29, 28, 7, 0x316acc);
    text(34, 28, 2, "9", 0xffffff);
    text(65, 17, 2, "SpaceOS 9", 0xffffff);
    text(65, 37, 0, "图形安装程序", 0xd7e6ff);
    char step[32];
    snprintf(step, sizeof(step), "步骤 %d / 5", page >= DONE ? 5 : page + 1);
    text(content_right() - 72, 27, 0, step, 0xe9efff);
    text(24, 96, 2, "安装步骤", muted);
    static const char *const steps[] = {"开始安装", "选择磁盘", "确认分区", "安装系统", "完成安装"};
    int active_step = page == FAILED ? WRITING : page;
    for (int i = 0; i < 5; i++) {
        int y = STEP_Y + i * STEP_PITCH;
        int current = i == active_step;
        if (current) rect(0, y, SIDEBAR_W, STEP_H, 0xd9e8ff);
        rounded(24, y + 5, 23, 22, 6, current ? blue : 0xe0e7f1);
        char number[] = {'1' + i, 0};
        text(31, y + 7, 2, number, current ? 0xffffff : muted);
        text(57, y + 7, 2, steps[i], current ? blue : white);
    }
    text(24, buttons + 6, 2, "离线安装", muted);
    rect(SIDEBAR_W + 1, footer, view_w - SIDEBAR_W - 1, FOOTER_H, 0xf0f3f8);
    rect(SIDEBAR_W + 1, footer, view_w - SIDEBAR_W - 1, 1, 0xd9e0ea);
    text(x, 90, 1, titles[page], white);
    const char *action = "";
    if (page == WELCOME) {
        text(x, 146, 0, "从此介质离线安装，无需连接网络。", muted);
        text(x, 200, 2, "安装基本系统", white);
        text(x, 226, 0, "确认分区变更后，安装系统和引导程序。", muted);
        text(x, 280, 0, "账户、时区等设置将在首次启动后完成。", muted);
        action = "继续";
    } else if (page == TARGET) {
        text(x, 134, 0, "请选择要分区的磁盘。默认不选择任何磁盘。", muted);
        rect(x, DISK_Y, w, DISK_ROWS * DISK_PITCH, 0xffffff);
        rect(x, DISK_Y, w, 1, 0xdbe3ee);
        if (!count) text(x + 12, DISK_Y + 14, 0, "未找到可用磁盘。按 R 重新扫描。", warning);
        int first = selected >= DISK_ROWS ? selected - DISK_ROWS + 1 : 0;
        for (int i = first; i < count && i < first + DISK_ROWS; i++) {
            int y = DISK_Y + (i - first) * DISK_PITCH;
            char line[67], size[24];
            disk_size(&disks[i], size);
            snprintf(line, sizeof(line), "%c /dev/%s  %s  %.22s", i == selected ? '>' : ' ', disks[i].name, size, disks[i].model);
            rect(x, y + 1, w, DISK_H, i == selected ? 0xdbeaff : 0xffffff);
            text(x + 12, y + 7, 0, line, white);
        }
        action = "继续";
    } else if (page == REVIEW) {
        char line[67], size[24], entered[sizeof(confirm)] = {0};
        disk_size(&disks[selected], size);
        snprintf(line, sizeof(line), "/dev/%s  |  %s  |  %.20s", disks[selected].name, size, disks[selected].model);
        text(x, 146, 0, line, white);
        rect(x, 178, 3, 70, 0xa93729);
        text(x + 12, 190, 2, "所选磁盘上的全部分区和文件都将丢失。", warning);
        text(x + 12, 216, 0, "安装程序将创建 EFI 和 ext4 分区。", warning);
        memcpy(entered, confirm, typed);
        snprintf(line, sizeof(line), "输入 ERASE 以确认：%s", entered);
        rect(x, 268, w, 42, 0xd9e4f7);
        rect(x + 1, 269, w - 2, 40, 0xffffff);
        text(x + 12, 278, 0, line, typed == 5 ? blue : white);
        action = "清除并安装";
    } else if (page == WRITING) {
        text(x, 156, 0, "请保持电源接通，不要移除安装介质。", muted);
        rect(x, 208, w, 12, 0xdbe3ee);
        rect(x, 208, w * percent / 100, 12, blue);
        char line[32];
        snprintf(line, sizeof(line), "%d%%", percent);
        text(x, 234, 0, line, white);
    } else if (page == DONE) {
        text(x, 156, 2, "首次启动默认使用安全图形模式。", blue);
        text(x, 195, 0, "重启前请拔出安装介质。", muted);
        text(x, 222, 0, "首次启动向导将引导你完成账户和时区设置。", muted);
        action = "重新启动";
    } else {
        text(x, 156, 0, "请检查安装介质或磁盘后重试。", warning);
        text(x, 195, 0, "无法继续安装，详细错误见串口日志。", muted);
        action = "关机";
    }
    if (page == TARGET || page == REVIEW) {
        rounded(x, buttons, 90, BUTTON_H, 5, 0xe5eaf2);
        text(x + 28, buttons + 6, 2, "返回", white);
    }
    if (page == TARGET) text(x + 106, buttons + 6, 0, "R 重新扫描", muted);
    if (*action) {
        int active = (page != TARGET || selected >= 0) && (page != REVIEW || typed == 5);
        rounded(next_x(), buttons, BUTTON_W, BUTTON_H, 5, active ? (page == REVIEW ? 0xa93729 : blue) : 0xe5eaf2);
        text(next_x() + 20, buttons + 6, 2, action, active ? 0xffffff : muted);
    }
    if (pointer_x >= 0) {
        rect(pointer_x, pointer_y, 2, 11, white);
        rect(pointer_x, pointer_y, 8, 2, white);
        rect(pointer_x + 2, pointer_y + 2, 4, 4, 0xffffff);
    }
    struct { u32 fb, flags, colour, count; u64 clips; } dirty = {fb, 0, 0, 0, 0};
    DRM(0xb1, dirty);
}

static int flush(int fd) {
    return (int)__syscall_ret(__syscall6(74, fd, 0, 0, 0, 0, 0)); /* fsync */
}

static int install(void) {
    const struct disk *chosen = &disks[selected];
    struct disk now = {0};
    char path[64];
    snprintf(path, sizeof(path), "/dev/%s", chosen->name);
    failure = "The selected drive changed or cannot be opened.";
    if (!eligible(chosen->name)) return -1;
    int fd = open(path, O_RDWR);
    if (fd < 0) return -1;
    int rc = -1;
    if (disk_info(fd, &now) < 0 || now.bytes != chosen->bytes || now.dev != chosen->dev || now.ino != chosen->ino) goto end;
    u64 last = now.bytes / SECTOR - 1;
    struct gpt g;
    u8 guid[48];
    failure = "Could not obtain a disk identifier. No data written.";
    int random = open("/dev/urandom", O_RDONLY);
    if (random < 0) goto end;
    ssize_t n = read(random, guid, sizeof(guid));
    close(random);
    if (n != sizeof(guid)) goto end;
    make_gpt(&g, last, &payload, guid);

    page = WRITING;
    render();
    failure = "A disk write failed. The drive may be incomplete.";
    /* Invalidate both old tables before replacing partitions; publish GPT last. */
    memset(buffer, 0, (2 + GPT_ENTRIES) * SECTOR);
    if (transfer(fd, buffer, (2 + GPT_ENTRIES) * SECTOR, 0, 1) < 0 ||
        transfer(fd, buffer, (1 + GPT_ENTRIES) * SECTOR, (last - GPT_ENTRIES) * SECTOR, 1) < 0 || flush(fd) < 0)
        goto end;
    u64 total = payload.esp_bytes + payload.root_bytes;
    for (u64 done = 0; done < total;) {
        size_t chunk = total - done > sizeof(buffer) ? sizeof(buffer) : total - done;
        if (transfer(source, buffer, chunk, SECTOR + done, 0) < 0 ||
            transfer(fd, buffer, chunk, ESP_START * SECTOR + done, 1) < 0) goto end;
        done += chunk;
        int next = 95 * done / total;
        if (next / 5 != percent / 5) {
            percent = next;
            render();
        }
    }
    if (flush(fd) < 0 ||
        transfer(fd, g.entries, sizeof(g.entries), (last - GPT_ENTRIES) * SECTOR, 1) < 0 ||
        transfer(fd, g.backup, SECTOR, last * SECTOR, 1) < 0 ||
        transfer(fd, g.entries, sizeof(g.entries), 2 * SECTOR, 1) < 0 ||
        transfer(fd, g.primary, SECTOR, SECTOR, 1) < 0 ||
        transfer(fd, g.mbr, SECTOR, 0, 1) < 0 || flush(fd) < 0) goto end;
    percent = 100;
    rc = 0;
end:
    close(fd);
    return rc;
}

static int valid_payload(void) {
    source = open("/dev/install-image", O_RDONLY);
    u64 size = 0;
    if (source < 0 || ioctl(source, BLKGETSIZE64, &size) < 0 || size <= SECTOR ||
        transfer(source, &payload, sizeof(payload), 0, 0) < 0 || memcmp(payload.magic, "SPKINST1", 8)) return 0;
    return payload.esp_bytes >= 64 * MIB && payload.esp_bytes <= size - SECTOR &&
           payload.esp_bytes % SECTOR == 0 && payload.root_bytes % SECTOR == 0 &&
           payload.root_bytes > 0 && payload.root_bytes == size - SECTOR - payload.esp_bytes;
}

static int next_key(void) {
    static int initialized, serial = -1;
    if (!initialized) {
        initialized = 1;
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
    /* Rescan devices periodically so keyboards attached after boot work too. */
    struct pollfd fds[65];
    unsigned n = 0;
    if (serial >= 0) fds[n++] = (struct pollfd){.fd = serial, .events = POLLIN};
    for (int i = 0; i < 64; i++) {
        char path[32];
        snprintf(path, sizeof(path), "/dev/input/event%d", i);
        int fd = open(path, O_RDONLY | O_NONBLOCK);
        if (fd >= 0) fds[n++] = (struct pollfd){.fd = fd, .events = POLLIN};
    }
    int key = 0;
    if (poll(fds, n, 800) > 0) {
        for (unsigned i = 0; i < n && !key; i++) {
            if (!(fds[i].revents & POLLIN)) continue;
            if (fds[i].fd == serial) {
                unsigned char ch;
                if (read(serial, &ch, 1) == 1) key = ch;
                continue;
            }
            struct { i64 sec, usec; u16 type, code; i32 value; } event;
            while (read(fds[i].fd, &event, sizeof(event)) == sizeof(event)) {
                if (pixels && event.type == 2 && (event.code == 0 || event.code == 1)) {
                    if (pointer_x < 0) { pointer_x = view_w / 2; pointer_y = view_h / 2; }
                    int *v = event.code == 0 ? &pointer_x : &pointer_y;
                    int max = (event.code == 0 ? view_w : view_h) - 1;
                    i64 next = (i64)*v + event.value / scale;
                    *v = next < 0 ? 0 : next > max ? max : (int)next;
                    key = 256;
                    continue;
                }
                if (event.type != 1 || event.value != 1) continue;
                if (event.code == 272 && pointer_x >= 0) {
                    if (pointer_y >= button_y() && pointer_y < button_y() + BUTTON_H) {
                        if (pointer_x >= next_x() && pointer_x < content_right()) key = '\n';
                        if (pointer_x >= content_x() && pointer_x < content_x() + 90) key = 27;
                    } else if (page <= REVIEW && pointer_x < SIDEBAR_W &&
                               pointer_y >= STEP_Y && pointer_y < STEP_Y + 3 * STEP_PITCH &&
                               (pointer_y - STEP_Y) % STEP_PITCH < STEP_H) {
                        int step = (pointer_y - STEP_Y) / STEP_PITCH;
                        if (step < page) { page = step; typed = 0; }
                        key = 256;
                    } else if (page == TARGET && pointer_x >= content_x() && pointer_x < content_right() &&
                               pointer_y > DISK_Y && pointer_y < DISK_Y + DISK_ROWS * DISK_PITCH &&
                               (pointer_y - DISK_Y) % DISK_PITCH <= DISK_H) {
                        int first = selected >= DISK_ROWS ? selected - DISK_ROWS + 1 : 0;
                        int row = (pointer_y - DISK_Y) / DISK_PITCH + first;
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
    for (unsigned i = 0; i < n; i++) if (fds[i].fd != serial) close(fds[i].fd);
    if (key >= 'A' && key <= 'Z') key += 'a' - 'A';
    return key == '\r' ? '\n' : key;
}

int main(void) {
    load_module("/usb.ko");
    load_module("/simplefb.ko");
    graphics();
    printf("SpaceOS native installer: %s\n", pixels ? "graphical" : "text mode");
    if (!valid_payload()) {
        page = FAILED;
        failure = "The installation payload is missing or invalid.";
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
                failure = "Automatic restart failed. Turn off the computer manually.";
                page = FAILED;
            }
        }
        render();
    }
}

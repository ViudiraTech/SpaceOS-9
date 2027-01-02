/*
 *
 *       modules/include/spk/module.h
 *       Stable C ABI header for SpaceKernel loadable modules
 *
 *       2026/11/6 By JiTianyu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#ifndef SPK_MODULE_H
#define SPK_MODULE_H

#ifdef __cplusplus
extern "C" {
#endif

#define SPK_MODULE_MAGIC 0x4D4B5053u /* "SPKM" little endian */
#define SPK_MODULE_ABI_VERSION 2u

/*
 * The build system must pass -DSPK_VERMAGIC="\"<release> <arch> SMP\"".
 * A module built outside the tree with a mismatched string is rejected with
 * ENOEXEC by finit_module/init_module.
 */
#ifndef SPK_VERMAGIC
#define SPK_VERMAGIC "6.0-spk unknown SMP"
#endif

struct spk_module {
    unsigned int magic;
    unsigned int abi_version;
    const char *name;
    const char *version;
    const char *license;
    const char *vermagic;
    int (*init)(void);
    void (*exit)(void);
};

/* Logging. spk_printk follows C printf conversions (%s %c %d %i %u %x %X %p
 * %%), including width and zero padding. spk_pr_* take a plain string. */
void spk_printk(const char *format, ...);
void spk_pr_info(const char *message);
void spk_pr_warn(const char *message);
void spk_pr_err(const char *message);

/* Kernel heap. Pointers are 16-byte aligned and must be released with
 * spk_kfree() or spk_krealloc(). */
void *spk_kmalloc(unsigned long size);
void *spk_kzalloc(unsigned long size);
void *spk_krealloc(void *pointer, unsigned long size);
void spk_kfree(void *pointer);

/* Time. spk_msleep() sleeps in process context and busy-waits early in boot. */
unsigned long long spk_uptime_us(void);
unsigned long long spk_uptime_ms(void);
void spk_msleep(unsigned long milliseconds);
void spk_udelay(unsigned long microseconds);

/* Identity of the kernel and of the module currently running init/exit. */
const char *spk_kernel_version(void);
const char *spk_module_name(void);
unsigned int spk_getpid(void);
unsigned int spk_get_cpu(void);

/* Every C freestanding compiler may emit these; the kernel exports them. */
void *memcpy(void *destination, const void *source, unsigned long count);
void *memmove(void *destination, const void *source, unsigned long count);
void *memset(void *destination, int value, unsigned long count);
int memcmp(const void *left, const void *right, unsigned long count);

/* ---- PCI ---------------------------------------------------------------
 * Device IDs are matched against vendor/device and optionally class/class_mask.
 * The id table is terminated by an entry whose vendor and device are both 0.
 */
struct spk_pci_device;

/* Matches any value in a vendor/device/subsystem field (Linux PCI_ANY_ID). */
#define SPK_PCI_ANY_ID 0xffffffffu

struct spk_pci_device_id {
    unsigned int vendor;
    unsigned int device;
    unsigned int subvendor;
    unsigned int subdevice;
    unsigned int class;
    unsigned int class_mask;
    unsigned long driver_data;
};

struct spk_pci_driver {
    const char *name;
    const struct spk_pci_device_id *id_table;
    int (*probe)(struct spk_pci_device *device);
    void (*remove)(struct spk_pci_device *device);
};

int spk_pci_driver_register(const struct spk_pci_driver *driver);
void spk_pci_driver_unregister(const struct spk_pci_driver *driver);
int spk_pci_read_config_byte(struct spk_pci_device *device, int offset);
int spk_pci_read_config_word(struct spk_pci_device *device, int offset);
int spk_pci_read_config_dword(struct spk_pci_device *device, int offset);
int spk_pci_write_config_byte(struct spk_pci_device *device, int offset, unsigned int value);
int spk_pci_write_config_word(struct spk_pci_device *device, int offset, unsigned int value);
int spk_pci_write_config_dword(struct spk_pci_device *device, int offset, unsigned int value);
int spk_pci_enable_device(struct spk_pci_device *device);
void spk_pci_set_master(struct spk_pci_device *device);
unsigned long long spk_pci_resource_start(struct spk_pci_device *device, int bar);
unsigned long spk_pci_resource_len(struct spk_pci_device *device, int bar);
int spk_pci_irq_line(struct spk_pci_device *device);

/* Message-signalled interrupts. The kernel allocates a vector, programmes the
 * capability (MSI) or the MSI-X table, and releases everything on disable.
 * Returns 0, or a negative errno. The handler runs in interrupt context. */
int spk_pci_enable_msi(struct spk_pci_device *device,
                       void (*handler)(int irq, void *data), void *data,
                       unsigned int *message_address, unsigned int *message_data);
void spk_pci_disable_msi(struct spk_pci_device *device);
int spk_pci_enable_msix(struct spk_pci_device *device, unsigned int vectors,
                        void (*handler)(int irq, void *data), void *data);
void spk_pci_disable_msix(struct spk_pci_device *device);
int spk_request_irq(struct spk_pci_device *device,
                    void (*handler)(int irq, void *data), void *data);
void spk_free_irq(struct spk_pci_device *device);

/* ---- DMA and MMIO ------------------------------------------------------
 * Coherent memory is zeroed, page backed and at least `align`-byte aligned.
 * Streaming mappings require a physically contiguous, already mapped range.
 */
void *spk_dma_alloc_coherent(unsigned long size, unsigned long align,
                             unsigned long long *dma_address);
void spk_dma_free_coherent(void *address, unsigned long size);
unsigned long long spk_dma_map_single(void *address, unsigned long length);
void spk_dma_unmap_single(unsigned long long dma_address, unsigned long length);
void *spk_ioremap(unsigned long long physical, unsigned long length);
void spk_iounmap(void *address, unsigned long length);
unsigned int spk_readl(const volatile void *address);
void spk_writel(unsigned int value, volatile void *address);
unsigned short spk_readw(const volatile void *address);
void spk_writew(unsigned short value, volatile void *address);
unsigned char spk_readb(const volatile void *address);
/* ISA port I/O (x86 only; other architectures return 0 / ignore writes). */
unsigned char spk_inb(unsigned short port);
unsigned short spk_inw(unsigned short port);
unsigned int spk_inl(unsigned short port);
void spk_outb(unsigned short port, unsigned char value);
void spk_outw(unsigned short port, unsigned short value);
void spk_outl(unsigned short port, unsigned int value);
/* Legacy ISA IRQ routing (x86 only). */
int spk_request_isa_irq(unsigned int irq, void (*handler)(int irq, void *data), void *data);
void spk_free_isa_irq(unsigned int irq);
void spk_writeb(unsigned char value, volatile void *address);
void spk_mb(void);

/* ---- Synchronisation and deferred work --------------------------------- */
typedef struct {
    volatile unsigned int locked;
} spk_spinlock;

void spk_spin_lock(spk_spinlock *lock);
void spk_spin_unlock(spk_spinlock *lock);
unsigned long spk_spin_lock_irqsave(spk_spinlock *lock);
void spk_spin_unlock_irqrestore(spk_spinlock *lock, unsigned long flags);

/* Callback timers run in process context on the kernel timer thread and may
 * sleep. spk_timer_del() returns 1 when pending work was removed. */
unsigned long long spk_timer_add(unsigned long long delay_us,
                                 void (*callback)(void *data), void *data);
int spk_timer_del(unsigned long long id);
int spk_work_schedule(void (*callback)(void *data), void *data);

/* Create a kernel thread running fn(arg). Returns its tid, or -1. */
long spk_kthread_create(const char *name, int (*fn)(void *), void *arg);

/* ---- Network buffers and devices --------------------------------------- */
struct spk_skb;
struct spk_netdev;
struct spk_napi;

struct spk_net_ops {
    int (*open)(struct spk_netdev *device);
    int (*stop)(struct spk_netdev *device);
    /* Return 0 when the callee consumed the skb, 1 when the queue is busy
     * (the caller retains ownership after calling spk_netif_stop_queue). */
    int (*start_xmit)(struct spk_netdev *device, struct spk_skb *skb);
    void (*set_rx_mode)(struct spk_netdev *device);
    int (*set_mac_address)(struct spk_netdev *device, const unsigned char *address);
    int (*change_mtu)(struct spk_netdev *device, unsigned int mtu);
    void (*tx_timeout)(struct spk_netdev *device);
};

struct spk_netdev *spk_netdev_alloc(const char *name, const unsigned char *address,
                                    unsigned int address_len, void *priv,
                                    const struct spk_net_ops *ops);
int spk_netdev_register(struct spk_netdev *device);
void spk_netdev_unregister(struct spk_netdev *device);
void spk_netdev_free(struct spk_netdev *device);
void *spk_netdev_priv(struct spk_netdev *device);
unsigned int spk_netdev_ifindex(struct spk_netdev *device);
unsigned int spk_netdev_mtu(struct spk_netdev *device);
unsigned int spk_netdev_get_flags(struct spk_netdev *device);
int spk_netdev_name(struct spk_netdev *device, char *buffer, unsigned int length);
int spk_netdev_get_address(struct spk_netdev *device, unsigned char *buffer,
                           unsigned int length);

struct spk_skb *spk_skb_alloc(unsigned int headroom, unsigned int capacity);
unsigned char *spk_skb_put(struct spk_skb *skb, unsigned int length);
unsigned char *spk_skb_push(struct spk_skb *skb, unsigned int length);
unsigned char *spk_skb_pull(struct spk_skb *skb, unsigned int length);
void spk_skb_reserve(struct spk_skb *skb, unsigned int length);
void spk_skb_trim(struct spk_skb *skb, unsigned int length);
unsigned int spk_skb_len(const struct spk_skb *skb);
unsigned char *spk_skb_data(const struct spk_skb *skb);
void spk_skb_set_protocol(struct spk_skb *skb, unsigned short protocol);
void spk_skb_free(struct spk_skb *skb);
unsigned short spk_eth_type_trans(struct spk_skb *skb, struct spk_netdev *device);

struct spk_napi *spk_napi_add(struct spk_netdev *device,
                              int (*poll)(struct spk_napi *, int budget),
                              int weight);
void spk_napi_del(struct spk_netdev *device, struct spk_napi *napi);
void spk_napi_schedule(struct spk_napi *napi);
void spk_napi_complete(struct spk_napi *napi);
void spk_napi_enable(struct spk_napi *napi);
void spk_napi_disable(struct spk_napi *napi);

void spk_netif_rx(struct spk_netdev *device, struct spk_skb *skb);
void spk_netif_carrier_on(struct spk_netdev *device);
void spk_netif_carrier_off(struct spk_netdev *device);
void spk_netif_stop_queue(struct spk_netdev *device);
void spk_netif_wake_queue(struct spk_netdev *device);

/* ==== Hardware abstraction layer (HAL) ===================================
 * Everything below is grouped by device class. A driver touches the kernel
 * only through these calls; see docs/HAL.md. SPK_HAL_VERSION grows when
 * calls are added and is never decremented, so a module can check
 * spk_hal_version() >= the version it was written against.
 */
#define SPK_HAL_VERSION 2u
unsigned int spk_hal_version(void);

/* ---- HAL sync: completions and sleeping mutexes ------------------------
 * spk_complete() may be called from any context, including interrupt
 * handlers. Waiting and mutexes are for process context only.
 * spk_wait_for_completion_timeout() returns 1 when completed, 0 on timeout;
 * each spk_complete() satisfies exactly one wait. */
struct spk_completion;
struct spk_completion *spk_completion_alloc(void);
void spk_completion_free(struct spk_completion *completion);
void spk_completion_reinit(struct spk_completion *completion);
void spk_complete(struct spk_completion *completion);
int spk_wait_for_completion_timeout(struct spk_completion *completion,
                                    unsigned long timeout_ms);

struct spk_mutex;
struct spk_mutex *spk_mutex_alloc(void);
void spk_mutex_free(struct spk_mutex *mutex);
void spk_mutex_lock(struct spk_mutex *mutex);
void spk_mutex_unlock(struct spk_mutex *mutex);

/* ---- HAL input class (Linux input/evdev event codes) -------------------
 * Allocate, declare capabilities, register; then report events followed by
 * spk_input_sync(). Reporting is allowed from interrupt context.
 * spk_input_unregister() revokes open evdev clients and frees the device. */
#define SPK_EV_SYN 0x00u
#define SPK_EV_KEY 0x01u
#define SPK_EV_REL 0x02u
#define SPK_EV_ABS 0x03u
#define SPK_EV_MSC 0x04u
#define SPK_EV_LED 0x11u
#define SPK_BUS_USB 0x03u

struct spk_input_dev;
struct spk_input_dev *spk_input_alloc(const char *name, const char *phys,
                                      unsigned short bustype, unsigned short vendor,
                                      unsigned short product);
int spk_input_set_capability(struct spk_input_dev *device, unsigned int type,
                             unsigned int code);
int spk_input_set_abs(struct spk_input_dev *device, unsigned int code, int minimum,
                      int maximum);
int spk_input_register(struct spk_input_dev *device);
void spk_input_event(struct spk_input_dev *device, unsigned int type, unsigned int code,
                     int value);
void spk_input_sync(struct spk_input_dev *device);
void spk_input_unregister(struct spk_input_dev *device);
void spk_input_free(struct spk_input_dev *device); /* never-registered devices */

/* ---- HAL block class ---------------------------------------------------
 * The kernel names the disk (<prefix><letter>, e.g. "sdb"), scans its
 * MBR/GPT partitions and publishes /dev and sysfs nodes. Callbacks run in
 * process context, may sleep, and return 0 or a negative errno.
 * spk_blkdev_unregister() fails further I/O with ENODEV and removes the
 * nodes; it waits for callbacks in flight to return. */
struct spk_blkdev_ops {
    int (*read)(void *priv, unsigned long long lba, unsigned int count, void *buffer);
    int (*write)(void *priv, unsigned long long lba, unsigned int count,
                 const void *buffer);
    int (*flush)(void *priv);
};

struct spk_blkdev;
struct spk_blkdev *spk_blkdev_register(const char *prefix, const char *model,
                                       const char *serial, unsigned int block_size,
                                       unsigned long long blocks, int removable,
                                       int read_only, const struct spk_blkdev_ops *ops,
                                       void *priv);
int spk_blkdev_name(struct spk_blkdev *device, char *buffer, unsigned int length);
void spk_blkdev_unregister(struct spk_blkdev *device);

/* ---- HAL display class (HAL >= 2) -----------------------------------------
 * spk_sysfb_get() describes the framebuffer the bootloader/firmware set up;
 * it returns -EBUSY while a native GPU driver owns the display and -ENODEV
 * without one. `virt` is the kernel mapping the text console also uses.
 *
 * spk_display_register() creates /dev/dri/cardN with one pipe of the given
 * fixed mode. The DRM core implements the full userspace ABI (atomic and
 * legacy KMS, dumb buffers, mmap, damage clips, simulated vblank events) and
 * calls back in process context, serialized:
 *   check(format)   optional, reject a framebuffer format
 *   enable/disable  pipe on/off
 *   update(fb, src, clips, count)  present `clips` (framebuffer pixel
 *                   coordinates, inside `src`) of `fb`; screen position of a
 *                   pixel is (x - src->x1, y - src->y1)
 *   lastclose       the last DRM client closed
 */
struct spk_sysfb {
    unsigned long long physical;
    void *virt;
    unsigned long long size;
    unsigned int width, height, pitch, bpp;
    unsigned char red_size, red_shift, green_size, green_shift, blue_size, blue_shift;
    unsigned char reserved[2];
};
int spk_sysfb_get(struct spk_sysfb *info);

struct spk_display_mode {
    unsigned int width, height, refresh_hz, width_mm, height_mm;
};
struct spk_rect {
    int x1, y1, x2, y2; /* half-open */
};
struct spk_display_fb {
    const void *pixels; /* pixel (0, 0) */
    unsigned int pitch, format, width, height;
};
struct spk_display_ops {
    int (*check)(void *priv, unsigned int format);
    int (*enable)(void *priv);
    void (*disable)(void *priv);
    void (*update)(void *priv, const struct spk_display_fb *fb, const struct spk_rect *src,
                   const struct spk_rect *clips, unsigned int count);
    void (*lastclose)(void *priv);
};
#define SPK_DISPLAY_PREFER_SHADOW 1
#define SPK_DISPLAY_TAKES_CONSOLE 2
/* Backed by the firmware framebuffer returned by spk_sysfb_get(). */
#define SPK_DISPLAY_USES_SYSFB 4

struct spk_display;
struct spk_display *spk_display_register(const char *name, const char *description,
                                         const struct spk_display_mode *mode,
                                         const unsigned int *formats, unsigned int count,
                                         int flags, const struct spk_display_ops *ops,
                                         void *priv);
void spk_display_unregister(struct spk_display *display);

/* DRM fourcc codes (drm_fourcc.h). */
#define SPK_FOURCC(a, b, c, d) \
    ((unsigned int)(a) | (unsigned int)(b) << 8 | (unsigned int)(c) << 16 | (unsigned int)(d) << 24)
#define SPK_FORMAT_XRGB8888 SPK_FOURCC('X', 'R', '2', '4')
#define SPK_FORMAT_ARGB8888 SPK_FOURCC('A', 'R', '2', '4')
#define SPK_FORMAT_XBGR8888 SPK_FOURCC('X', 'B', '2', '4')
#define SPK_FORMAT_RGB565 SPK_FOURCC('R', 'G', '1', '6')
#define SPK_FORMAT_RGB888 SPK_FOURCC('R', 'G', '2', '4')
#define SPK_FORMAT_BGR888 SPK_FOURCC('B', 'G', '2', '4')
#define SPK_FORMAT_XRGB2101010 SPK_FOURCC('X', 'R', '3', '0')

/* ---- Nouveau DRM GPU backend bridge (Stage 3) ----------------------------- */
struct spk_nouveau_zcull_info {
    unsigned int width_align_pixels;
    unsigned int height_align_pixels;
    unsigned int pixel_squares_by_aliquots;
    unsigned int aliquot_total;
    unsigned int zcull_region_byte_multiplier;
    unsigned int zcull_region_header_size;
    unsigned int zcull_subregion_header_size;
    unsigned int subregion_count;
    unsigned int subregion_width_align_pixels;
    unsigned int subregion_height_align_pixels;
    unsigned int ctxsw_size;
    unsigned int ctxsw_align;
};

struct spk_nouveau_info {
    const char *name;
    const char *pci_address;
    unsigned int pci_vendor;
    unsigned int pci_device;
    unsigned int chipset_id;
    unsigned long long fb_size;
    unsigned long long vram_bar_size;
    unsigned long long agp_size;
    unsigned int graph_units;
    unsigned int exec_push_max;
    unsigned int va_bits;
    unsigned int class_3d;
    unsigned int class_compute;
    unsigned int class_copy;
    int has_vma_tilemode;
    struct spk_nouveau_zcull_info zcull;
};

struct spk_nouveau_exec_push {
    unsigned long long va;
    unsigned int va_len;
    unsigned int flags;
};

struct spk_nouveau_ops {
    unsigned long long (*vram_used)(void *priv_data);
    unsigned long long (*ptimer_ns)(void *priv_data);
    int (*vram_alloc)(void *priv_data, unsigned long long size, unsigned long long align,
                      unsigned long long *offset_out, unsigned long long *bar1_phys_out,
                      int *has_bar1_out);
    void (*vram_free)(void *priv_data, unsigned long long offset);
    int (*vm_create)(void *priv_data, unsigned long long kernel_addr,
                     unsigned long long kernel_size, unsigned long long *hw_vas_out);
    void (*vm_destroy)(void *priv_data, unsigned long long hw_vas);
    int (*vm_map)(void *priv_data, unsigned long long hw_vas, unsigned long long va,
                  unsigned long long phys, unsigned long long size, int is_vram,
                  unsigned int tile_flags);
    int (*vm_map_sparse)(void *priv_data, unsigned long long hw_vas, unsigned long long va,
                         unsigned long long size);
    int (*vm_unmap)(void *priv_data, unsigned long long hw_vas, unsigned long long va,
                    unsigned long long size);
    int (*vm_tlb_flush)(void *priv_data, unsigned long long hw_vas);
    int (*channel_alloc)(void *priv_data, unsigned long long hw_vas, unsigned int engine,
                         unsigned long long *hw_chan_out);
    void (*channel_free)(void *priv_data, unsigned long long hw_chan);
    int (*channel_exec)(void *priv_data, unsigned long long hw_chan,
                        const struct spk_nouveau_exec_push *pushes, unsigned int count,
                        unsigned long long *fence_id_out);
    int (*fence_status)(void *priv_data, unsigned long long hw_chan, unsigned long long fence_id);
    int (*fence_wait)(void *priv_data, unsigned long long hw_chan, unsigned long long fence_id);
    void (*kick)(void *priv_data);
};

void *spk_nouveau_register(const struct spk_nouveau_info *info,
                           const struct spk_nouveau_ops *ops, void *priv_data,
                           unsigned int width, unsigned int height);
void spk_nouveau_unregister(void *handle);

/*
 * Place exactly one metadata record in .spk_module. The loader reads it after
 * relocations and before calling init.
 */
#define SPK_MODULE(_name, _version, _license, _initfn, _exitfn)                 \
    static const struct spk_module spk_module_metadata                          \
        __attribute__((used, section(".spk_module"), aligned(8))) = {          \
            SPK_MODULE_MAGIC,                                                  \
            SPK_MODULE_ABI_VERSION,                                            \
            (_name),                                                           \
            (_version),                                                        \
            (_license),                                                        \
            SPK_VERMAGIC,                                                      \
            (_initfn),                                                         \
            (_exitfn)                                                          \
    }

#endif /* SPK_MODULE_H */

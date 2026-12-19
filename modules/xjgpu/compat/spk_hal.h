/* SPDX-License-Identifier: Apache-2.0 */
/* C++20-safe declarations for the SpaceKernel module HAL symbols used by xjgpu.
 * The C translation unit spk_hal_c.c includes <spk/module.h> directly and owns
 * struct spk_module (.spk_module), struct spk_pci_driver, and struct spk_display_ops.
 */
#pragma once

#ifdef __cplusplus
extern "C" {
#endif

struct spk_pci_device;
struct spk_display;

typedef struct {
    volatile unsigned int locked;
} spk_spinlock;

struct spk_sysfb {
    unsigned long long physical;
    void              *virt;
    unsigned long long size;
    unsigned int       width, height, pitch, bpp;
    unsigned char      red_size, red_shift, green_size, green_shift, blue_size, blue_shift;
    unsigned char      reserved[2];
};

struct spk_rect {
    int x1, y1, x2, y2;
};

struct spk_display_fb {
    const void  *pixels;
    unsigned int pitch, format, width, height;
};

#define SPK_FOURCC(a, b, c, d)                                                                     \
    ((unsigned int)(a) | (unsigned int)(b) << 8 | (unsigned int)(c) << 16 | (unsigned int)(d) << 24)
#define SPK_FORMAT_XRGB8888 SPK_FOURCC('X', 'R', '2', '4')
#define SPK_FORMAT_ARGB8888 SPK_FOURCC('A', 'R', '2', '4')
#define SPK_FORMAT_XBGR8888 SPK_FOURCC('X', 'B', '2', '4')

/* Kernel exports from src/module/api.rs */
void               spk_printk(const char *format, ...);
void               spk_pr_info(const char *message);
void               spk_pr_warn(const char *message);
void               spk_pr_err(const char *message);
void              *spk_kmalloc(unsigned long size);
void              *spk_kzalloc(unsigned long size);
void              *spk_krealloc(void *pointer, unsigned long size);
void               spk_kfree(void *pointer);
unsigned long long spk_uptime_us(void);
void               spk_msleep(unsigned long milliseconds);
void               spk_udelay(unsigned long microseconds);
unsigned int       spk_hal_version(void);

int                spk_pci_read_config_dword(struct spk_pci_device *device, int offset);
int                spk_pci_write_config_dword(struct spk_pci_device *device, int offset, unsigned int value);
int                spk_pci_enable_device(struct spk_pci_device *device);
void               spk_pci_set_master(struct spk_pci_device *device);
unsigned long long spk_pci_resource_start(struct spk_pci_device *device, int bar);
unsigned long      spk_pci_resource_len(struct spk_pci_device *device, int bar);

void *spk_dma_alloc_coherent(unsigned long size, unsigned long align, unsigned long long *dma_address);
void  spk_dma_free_coherent(void *address, unsigned long size);
void *spk_ioremap(unsigned long long physical, unsigned long length);
void  spk_iounmap(void *address, unsigned long length);

void spk_spin_lock(spk_spinlock *lock);
void spk_spin_unlock(spk_spinlock *lock);
long spk_kthread_create(const char *name, int (*fn)(void *), void *arg);

int  spk_sysfb_get(struct spk_sysfb *info);
void spk_display_unregister(struct spk_display *display);

/* Bridge helpers implemented in pure C in spk_hal_c.c */
int                 xjgpu_hal_register_pci(void);
void                xjgpu_hal_unregister_pci(void);
struct spk_display *xjgpu_hal_register_display(const char *name, const char *desc,
                                               unsigned int width, unsigned int height, void *priv);

/* Linux-ABI nouveau DRM bridge structs (mirrors modules/include/spk/module.h). */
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

#ifdef __cplusplus
}
#endif

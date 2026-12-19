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

#ifdef __cplusplus
}
#endif

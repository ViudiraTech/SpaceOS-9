/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * modules/xjgpu/spk_hal_c.c
 * Pure C module metadata & HAL struct bridge against <spk/module.h>.
 * Kept in C because <spk/module.h> uses the C++ keyword `class` in
 * `struct spk_pci_device_id` and leaves `extern "C" {` open.
 */

#include <spk/module.h>

extern int  xjgpu_init_cpp(void);
extern void xjgpu_exit_cpp(void);
extern int  xjgpu_pci_probe_cpp(struct spk_pci_device *dev);
extern void xjgpu_pci_remove_cpp(struct spk_pci_device *dev);
extern int  xjgpu_disp_check_cpp(void *priv, unsigned int format);
extern void xjgpu_disp_update_cpp(void *priv, const struct spk_display_fb *fb,
                                  const struct spk_rect *src, const struct spk_rect *clips,
                                  unsigned int count);

static const struct spk_pci_device_id xjgpu_pci_ids[] = {
    {
        .vendor      = SPK_PCI_ANY_ID,
        .device      = SPK_PCI_ANY_ID,
        .subvendor   = SPK_PCI_ANY_ID,
        .subdevice   = SPK_PCI_ANY_ID,
        .class       = 0x030000u,
        .class_mask  = 0xff0000u,
        .driver_data = 0,
    },
    {0, 0, 0, 0, 0, 0, 0},
};

static const struct spk_pci_driver xjgpu_pci_driver = {
    .name     = "xjgpu",
    .id_table = xjgpu_pci_ids,
    .probe    = xjgpu_pci_probe_cpp,
    .remove   = xjgpu_pci_remove_cpp,
};

static int xjgpu_disp_enable(void *priv)
{
    (void)priv;
    return 0;
}

static void xjgpu_disp_disable(void *priv)
{
    (void)priv;
}

static void xjgpu_disp_lastclose(void *priv)
{
    (void)priv;
}

static const struct spk_display_ops xjgpu_display_ops = {
    .check     = xjgpu_disp_check_cpp,
    .enable    = xjgpu_disp_enable,
    .disable   = xjgpu_disp_disable,
    .update    = xjgpu_disp_update_cpp,
    .lastclose = xjgpu_disp_lastclose,
};

int xjgpu_hal_register_pci(void)
{
    return spk_pci_driver_register(&xjgpu_pci_driver);
}

void xjgpu_hal_unregister_pci(void)
{
    spk_pci_driver_unregister(&xjgpu_pci_driver);
}

struct spk_display *xjgpu_hal_register_display(const char *name, const char *desc,
                                               unsigned int width, unsigned int height, void *priv)
{
    static const unsigned int formats[] = {
        SPK_FORMAT_XRGB8888,
        SPK_FORMAT_ARGB8888,
        SPK_FORMAT_XBGR8888,
    };
    struct spk_display_mode mode = {
        .width      = width,
        .height     = height,
        .refresh_hz = 60,
        .width_mm   = width * 254u / 960u,
        .height_mm  = height * 254u / 960u,
    };
    return spk_display_register(name, desc, &mode, formats, 3u,
                                SPK_DISPLAY_PREFER_SHADOW | SPK_DISPLAY_TAKES_CONSOLE,
                                &xjgpu_display_ops, priv);
}

SPK_MODULE("xjgpu", "1.0", "Apache-2.0", xjgpu_init_cpp, xjgpu_exit_cpp);

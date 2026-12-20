/*
 *
 *       tools/nouveau_abi_probe.c
 *       Print Linux nouveau_drm.h ioctl numbers, sizes and directions
 *       (UAPI of the Linux release pinned by LINUX_UAPI_VERSION)
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#include <drm/nouveau_drm.h>
#include <stdio.h>
#include <stddef.h>

#define EMIT(name) \
    printf("0x%02lx => Some((%zu, %u)), // " #name "\n", \
           (unsigned long)_IOC_NR(name), (size_t)_IOC_SIZE(name), (unsigned)_IOC_DIR(name))

int main(void) {
    EMIT(DRM_IOCTL_NOUVEAU_GETPARAM);
    EMIT(DRM_IOCTL_NOUVEAU_CHANNEL_ALLOC);
    EMIT(DRM_IOCTL_NOUVEAU_CHANNEL_FREE);
    EMIT(DRM_IOCTL_NOUVEAU_SVM_INIT);
    EMIT(DRM_IOCTL_NOUVEAU_SVM_BIND);
    EMIT(DRM_IOCTL_NOUVEAU_VM_INIT);
    EMIT(DRM_IOCTL_NOUVEAU_VM_BIND);
    EMIT(DRM_IOCTL_NOUVEAU_EXEC);
    EMIT(DRM_IOCTL_NOUVEAU_GET_ZCULL_INFO);
    EMIT(DRM_IOCTL_NOUVEAU_GEM_NEW);
    EMIT(DRM_IOCTL_NOUVEAU_GEM_PUSHBUF);
    EMIT(DRM_IOCTL_NOUVEAU_GEM_CPU_PREP);
    EMIT(DRM_IOCTL_NOUVEAU_GEM_CPU_FINI);
    EMIT(DRM_IOCTL_NOUVEAU_GEM_INFO);
    return 0;
}

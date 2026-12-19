/* SPDX-License-Identifier: Apache-2.0 */
#pragma once

#include <stddef.h>
#include <stdint.h>

enum {
    file_none = 0,
    file_dir  = 1,
};

struct vfs_node {
    uint32_t type;
    uint64_t size;
    uint8_t *data;
};

typedef struct vfs_node *vfs_node_t;

#ifdef __cplusplus
extern "C" {
#endif

vfs_node_t vfs_open(const char *path);
size_t     vfs_read(vfs_node_t node, void *dst, uint64_t offset, size_t bytes);
void       vfs_close(vfs_node_t node);

#ifdef __cplusplus
}
#endif

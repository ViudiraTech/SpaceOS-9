/* SPDX-License-Identifier: Apache-2.0 */
#pragma once

#include <stdint.h>

int64_t create_kernel_worker(void *entry, void *arg, const char *name);

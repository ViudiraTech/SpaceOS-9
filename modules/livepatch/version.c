/* Example patch for the versioned, stateless UTS slot. SPDX-License-Identifier: Apache-2.0 */
#include "spk/module.h"

#ifndef SPK_PATCH_BUILD
#error Define SPK_PATCH_BUILD to the unpatched target's exact uname -v output
#endif

unsigned long spk_patch_uts_version_v1(const char *base, unsigned long size,
                                       char *result, unsigned long capacity)
{
    const char suffix[] = " LP1";
    if (size > capacity || sizeof(suffix) - 1 > capacity - size) return 0;
    for (unsigned long i = 0; i < size; i++) result[i] = base[i];
    for (unsigned long i = 0; i < sizeof(suffix) - 1; i++) result[size + i] = suffix[i];
    return size + sizeof(suffix) - 1;
}

static int patch_init(void) { return 0; }
SPK_MODULE("spk_livepatch", SPK_PATCH_BUILD, "Apache-2.0", patch_init, 0);

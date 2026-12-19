#pragma once

#include "intel_compute.h"

namespace gpu {
// Gen9 GT2 (8086:1916) state builder. This is not an engine owner. The caller
// must own an idle RCS and pin the private GGTT state/surface allocations through
// completion. PPGTT and the Resource Streamer are disabled. MOCS table index 1
// must be configured UC in both GAM and L3; L3 must have a valid URB allocation.
// Skylake GT2 uses its established 168-thread configuration. Gen9.5 supplies
// the thread limit decoded from the actual device fuses.
//
// Each dispatch owns an immutable 4 KiB page. Up to sixteen consecutive pages
// share one SBA/VFE setup; the 16-bit binding-table pointer bounds each group
// to 64 KiB. Page zero establishes the group, and later pages must immediately
// follow it in the same ordered RCS submission with the same pinned storage.
// Validation is atomic: rejection changes neither the page, commands nor count.
G2DStatus intel_skylake_compute(const IntelComputeStorage &storage, const IntelPixelDispatch &dispatch,
                                uint32_t *commands, uint32_t capacity, uint32_t *count, uint32_t page_index = 0,
                                uint32_t max_threads = 168);

// Twelve DWords: a separate stalling write drain precedes the Gen9 six-DWord
// PIPE_CONTROL post-sync QWord write, as required in GPGPU mode. The owner still
// waits for context retirement before reusing context/ring/state memory.
G2DStatus intel_skylake_render_fence(uint64_t address, uint64_t value, uint32_t *commands, uint32_t capacity);
} // namespace gpu

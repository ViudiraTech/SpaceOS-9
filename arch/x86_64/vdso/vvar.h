/*
 *       arch/x86_64/vdso/vvar.h
 *       Shared ABI between the kernel timekeeper and the x86_64 vDSO
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

#ifndef SPACEKERNEL_VDSO_VVAR_H
#define SPACEKERNEL_VDSO_VVAR_H

#include <stddef.h>
#include <stdint.h>

#define VDSO_FLAG_ACTIVE     (1u << 0)
#define VDSO_FLAG_RDTSCP     (1u << 1)
#define VDSO_FLAG_NTP_ACTIVE (1u << 2)

/*
 * Cache-line aligned seqlock-protected clocksource parameters mapped
 * read-only into every process at [vvar] = [vdso] - PAGE_SIZE.
 * Must match `crate::user::vdso::VdsoData` byte-for-byte.
 */
struct vdso_data {
    uint32_t seq;              /* +0: even = consistent, odd = write in progress */
    uint32_t flags;            /* +4: VDSO_FLAG_* */
    int32_t  tai_offset_sec;   /* +8: CLOCK_TAI - CLOCK_REALTIME in seconds */
    uint32_t _pad;             /* +12 */
    uint64_t cycle_last;       /* +16: TSC origin corresponding to monotonic 0 */
    uint64_t mult;             /* +24: clocksource multiplier */
    uint64_t shift;            /* +32: clocksource right shift (0..126) */
    uint64_t realtime_base_ns; /* +40: Unix epoch ns at monotonic 0 */
    uint64_t coarse_mono_ns;   /* +48: tick-updated CLOCK_MONOTONIC_COARSE */
    uint64_t coarse_real_ns;   /* +56: tick-updated CLOCK_REALTIME_COARSE */
} __attribute__((aligned(64)));

_Static_assert(sizeof(struct vdso_data) == 64, "vdso_data must be 64 bytes");
_Static_assert(offsetof(struct vdso_data, seq) == 0, "seq offset");
_Static_assert(offsetof(struct vdso_data, flags) == 4, "flags offset");
_Static_assert(offsetof(struct vdso_data, tai_offset_sec) == 8, "tai_offset_sec offset");
_Static_assert(offsetof(struct vdso_data, cycle_last) == 16, "cycle_last offset");
_Static_assert(offsetof(struct vdso_data, mult) == 24, "mult offset");
_Static_assert(offsetof(struct vdso_data, shift) == 32, "shift offset");
_Static_assert(offsetof(struct vdso_data, realtime_base_ns) == 40, "realtime_base_ns offset");
_Static_assert(offsetof(struct vdso_data, coarse_mono_ns) == 48, "coarse_mono_ns offset");
_Static_assert(offsetof(struct vdso_data, coarse_real_ns) == 56, "coarse_real_ns offset");

/* Defined by vdso.lds at -PAGE_SIZE relative to the vDSO ELF load base. */
extern const struct vdso_data _vdso_data __attribute__((visibility("hidden")));

#endif /* SPACEKERNEL_VDSO_VVAR_H */

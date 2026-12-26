/*
 *       arch/x86_64/vdso/vclock_gettime.c
 *       Freestanding Linux-ABI x86_64 vDSO timekeeping and getcpu routines
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

#include "vvar.h"

#define CLOCK_REALTIME           0
#define CLOCK_MONOTONIC          1
#define CLOCK_MONOTONIC_RAW      4
#define CLOCK_REALTIME_COARSE    5
#define CLOCK_MONOTONIC_COARSE   6
#define CLOCK_BOOTTIME           7
#define CLOCK_TAI                11

#define SYS_GETTIMEOFDAY         96L
#define SYS_TIME                 201L
#define SYS_CLOCK_GETTIME        228L
#define SYS_CLOCK_GETRES         229L
#define SYS_GETCPU               309L

#define NSEC_PER_SEC             1000000000ULL
#define NSEC_PER_MSEC            1000000ULL
#define NSEC_PER_USEC            1000ULL

struct vdso_timespec {
    int64_t tv_sec;
    int64_t tv_nsec;
};

struct vdso_timeval {
    int64_t tv_sec;
    int64_t tv_usec;
};

static __inline __attribute__((always_inline)) long vdso_syscall2(long nr, long a0, long a1) {
    long ret;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(nr), "D"(a0), "S"(a1)
                     : "rcx", "r11", "memory");
    return ret;
}

static __inline __attribute__((always_inline)) long vdso_syscall1(long nr, long a0) {
    long ret;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(nr), "D"(a0)
                     : "rcx", "r11", "memory");
    return ret;
}

static __inline __attribute__((always_inline)) long vdso_syscall3(long nr, long a0, long a1, long a2) {
    long ret;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(nr), "D"(a0), "S"(a1), "d"(a2)
                     : "rcx", "r11", "memory");
    return ret;
}

static __inline __attribute__((always_inline)) uint32_t vdso_read_begin(const struct vdso_data *vd) {
    uint32_t seq;
    for (;;) {
        seq = __atomic_load_n(&vd->seq, __ATOMIC_ACQUIRE);
        if ((seq & 1u) == 0u) {
            return seq;
        }
        __asm__ volatile("pause" ::: "memory");
    }
}

static __inline __attribute__((always_inline)) int vdso_read_retry(const struct vdso_data *vd, uint32_t start) {
    __asm__ volatile("lfence" ::: "memory");
    return __atomic_load_n(&vd->seq, __ATOMIC_RELAXED) != start;
}

static __inline __attribute__((always_inline)) uint64_t vdso_rdtsc(uint32_t flags) {
    uint32_t lo, hi;
    if (flags & VDSO_FLAG_RDTSCP) {
        uint32_t aux;
        __asm__ volatile("rdtscp" : "=a"(lo), "=d"(hi), "=c"(aux) :: "memory");
    } else {
        __asm__ volatile("lfence; rdtsc" : "=a"(lo), "=d"(hi) :: "memory");
    }
    return ((uint64_t)hi << 32) | lo;
}

static __inline __attribute__((always_inline)) uint64_t vdso_scale(uint64_t delta, uint64_t mult, uint64_t shift) {
    unsigned __int128 prod = (unsigned __int128)delta * (unsigned __int128)mult;
    return (uint64_t)(prod >> shift);
}

static __inline __attribute__((always_inline)) int read_hires_ns(int clk_id, uint64_t *out_ns) {
    const struct vdso_data *vd = &_vdso_data;
    uint32_t seq;
    uint32_t flags;
    int32_t tai_off;
    uint64_t cycle_last, mult, shift, real_base, tsc;

    do {
        seq = vdso_read_begin(vd);
        flags = vd->flags;
        if ((flags & VDSO_FLAG_ACTIVE) == 0u || (flags & VDSO_FLAG_NTP_ACTIVE) != 0u) {
            return -1;
        }
        tai_off = vd->tai_offset_sec;
        cycle_last = vd->cycle_last;
        mult = vd->mult;
        shift = vd->shift;
        real_base = vd->realtime_base_ns;
        tsc = vdso_rdtsc(flags);
    } while (vdso_read_retry(vd, seq));

    uint64_t ns = vdso_scale(tsc - cycle_last, mult, shift);
    if (clk_id == CLOCK_REALTIME) {
        ns += real_base;
    } else if (clk_id == CLOCK_TAI) {
        int64_t adjusted = (int64_t)real_base + (int64_t)tai_off * (int64_t)NSEC_PER_SEC;
        ns = (uint64_t)((int64_t)ns + adjusted);
    }
    *out_ns = ns;
    return 0;
}

static __inline __attribute__((always_inline)) int read_coarse_ns(int clk_id, uint64_t *out_ns) {
    const struct vdso_data *vd = &_vdso_data;
    uint32_t seq;
    uint32_t flags;
    uint64_t ns;

    do {
        seq = vdso_read_begin(vd);
        flags = vd->flags;
        if ((flags & VDSO_FLAG_ACTIVE) == 0u || (flags & VDSO_FLAG_NTP_ACTIVE) != 0u) {
            return -1;
        }
        ns = (clk_id == CLOCK_REALTIME_COARSE) ? vd->coarse_real_ns : vd->coarse_mono_ns;
    } while (vdso_read_retry(vd, seq));

    *out_ns = ns;
    return 0;
}

int __vdso_clock_gettime(int clk_id, struct vdso_timespec *tp) {
    if (tp == NULL) {
        return (int)vdso_syscall2(SYS_CLOCK_GETTIME, (long)clk_id, (long)tp);
    }

    uint64_t ns;
    int rc;
    switch (clk_id) {
    case CLOCK_REALTIME:
    case CLOCK_MONOTONIC:
    case CLOCK_MONOTONIC_RAW:
    case CLOCK_BOOTTIME:
    case CLOCK_TAI:
        rc = read_hires_ns(clk_id, &ns);
        break;
    case CLOCK_REALTIME_COARSE:
    case CLOCK_MONOTONIC_COARSE:
        rc = read_coarse_ns(clk_id, &ns);
        break;
    default:
        return (int)vdso_syscall2(SYS_CLOCK_GETTIME, (long)clk_id, (long)tp);
    }

    if (rc != 0) {
        return (int)vdso_syscall2(SYS_CLOCK_GETTIME, (long)clk_id, (long)tp);
    }

    tp->tv_sec = (int64_t)(ns / NSEC_PER_SEC);
    tp->tv_nsec = (int64_t)(ns % NSEC_PER_SEC);
    return 0;
}

int __vdso_clock_getres(int clk_id, struct vdso_timespec *res) {
    int64_t nsec;
    switch (clk_id) {
    case CLOCK_REALTIME:
    case CLOCK_MONOTONIC:
    case CLOCK_MONOTONIC_RAW:
    case CLOCK_BOOTTIME:
    case CLOCK_TAI:
        nsec = 1;
        break;
    case CLOCK_REALTIME_COARSE:
    case CLOCK_MONOTONIC_COARSE:
        nsec = (int64_t)NSEC_PER_MSEC;
        break;
    default:
        return (int)vdso_syscall2(SYS_CLOCK_GETRES, (long)clk_id, (long)res);
    }

    if (res != NULL) {
        res->tv_sec = 0;
        res->tv_nsec = nsec;
    }
    return 0;
}

int __vdso_gettimeofday(struct vdso_timeval *tv, void *tz) {
    if (tz != NULL) {
        return (int)vdso_syscall2(SYS_GETTIMEOFDAY, (long)tv, (long)tz);
    }
    if (tv == NULL) {
        return 0;
    }

    uint64_t ns;
    if (read_hires_ns(CLOCK_REALTIME, &ns) != 0) {
        return (int)vdso_syscall2(SYS_GETTIMEOFDAY, (long)tv, (long)tz);
    }

    tv->tv_sec = (int64_t)(ns / NSEC_PER_SEC);
    tv->tv_usec = (int64_t)((ns % NSEC_PER_SEC) / NSEC_PER_USEC);
    return 0;
}

int64_t __vdso_time(int64_t *tloc) {
    uint64_t ns;
    if (read_coarse_ns(CLOCK_REALTIME_COARSE, &ns) != 0) {
        return vdso_syscall1(SYS_TIME, (long)tloc);
    }

    int64_t sec = (int64_t)(ns / NSEC_PER_SEC);
    if (tloc != NULL) {
        *tloc = sec;
    }
    return sec;
}

long __vdso_getcpu(unsigned *cpu, unsigned *node, void *tcache) {
    (void)tcache;
    const struct vdso_data *vd = &_vdso_data;
    if ((__atomic_load_n(&vd->flags, __ATOMIC_RELAXED) & VDSO_FLAG_RDTSCP) == 0u) {
        return vdso_syscall3(SYS_GETCPU, (long)cpu, (long)node, (long)tcache);
    }

    uint32_t lo, hi, aux;
    __asm__ volatile("rdtscp" : "=a"(lo), "=d"(hi), "=c"(aux) :: "memory");
    (void)lo;
    (void)hi;
    if (cpu != NULL) {
        *cpu = aux;
    }
    if (node != NULL) {
        *node = 0;
    }
    return 0;
}

int clock_gettime(int clk_id, struct vdso_timespec *tp)
    __attribute__((weak, alias("__vdso_clock_gettime")));
int clock_getres(int clk_id, struct vdso_timespec *res)
    __attribute__((weak, alias("__vdso_clock_getres")));
int gettimeofday(struct vdso_timeval *tv, void *tz)
    __attribute__((weak, alias("__vdso_gettimeofday")));
int64_t time(int64_t *tloc)
    __attribute__((weak, alias("__vdso_time")));
long getcpu(unsigned *cpu, unsigned *node, void *tcache)
    __attribute__((weak, alias("__vdso_getcpu")));

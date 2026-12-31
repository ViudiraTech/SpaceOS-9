// Linux ABI scheduler probe. Can run as a normal process or as PID 1 in
// the disposable ext4 QEMU image. All reported samples use CLOCK_MONOTONIC.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <linux/sched/types.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SAMPLES 240
static uint64_t samples[SAMPLES];

static void check(int ok, const char *what) {
    if (!ok) {
        fprintf(stderr, "FAIL %s errno=%d\n", what, errno);
        exit(1);
    }
}

static uint64_t now(void) {
    struct timespec ts;
    check(!clock_gettime(CLOCK_MONOTONIC, &ts), "clock_gettime");
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static int compare(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static void report(const char *name) {
    qsort(samples, SAMPLES, sizeof(*samples), compare);
    printf("%s n=%d p50_ns=%lu p95_ns=%lu p99_ns=%lu max_ns=%lu\n",
           name, SAMPLES, samples[SAMPLES/2], samples[SAMPLES*95/100],
           samples[SAMPLES*99/100], samples[SAMPLES-1]);
}

static void attributes(void) {
    struct sched_attr attr = {0};
    long rc = syscall(SYS_sched_getattr, 0, &attr, sizeof(attr), 0);
    if (rc < 0 && errno == ENOSYS) {
        puts("sched_getattr unavailable");
        return;
    }
    check(!rc && attr.size >= 48, "getattr");
    printf("base_slice_ns=%llu\n", (unsigned long long)attr.sched_runtime);
    struct sched_attr saved = attr;
    attr.sched_runtime = 250000;
    check(!syscall(SYS_sched_setattr, 0, &attr, 0), "setattr");
    attr.sched_runtime = 0;
    check(!syscall(SYS_sched_getattr, 0, &attr, 48, 0) &&
          attr.size == 48 && attr.sched_runtime == 250000, "slice roundtrip");
    struct {
        struct sched_attr attr;
        uint64_t extra;
    } extended = { .extra = UINT64_MAX };
    check(!syscall(SYS_sched_getattr, 0, &extended, sizeof(extended), 0) &&
          extended.attr.size == sizeof(attr) && !extended.extra, "getattr extension");
    extended.attr.size = sizeof(extended);
    extended.extra = 1;
    check(syscall(SYS_sched_setattr, 0, &extended, 0) == -1 && errno == E2BIG &&
          extended.attr.size == sizeof(attr), "setattr unsupported extension");
    attr.size = 47;
    check(syscall(SYS_sched_setattr, 0, &attr, 0) == -1 && errno == E2BIG &&
          attr.size == sizeof(attr), "setattr size");
    check(!syscall(SYS_sched_setattr, 0, &saved, 0), "restore attributes");
    puts("SCHED_ATTR_OK");
}

static void stat_line(void) {
    FILE *f = fopen("/proc/self/schedstat", "r");
    if (!f) { puts("schedstat unavailable"); return; }
    unsigned long runtime, delay, slices;
    check(fscanf(f, "%lu %lu %lu", &runtime, &delay, &slices) == 3, "schedstat");
    printf("runtime_ns=%lu run_delay_ns=%lu switches=%lu\n", runtime, delay, slices);
    fclose(f);
}

static void wait_turn(int *word, int turn) {
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) != turn) {
        long r = syscall(SYS_futex, word, FUTEX_WAIT, 1-turn, NULL, NULL, 0);
        check(!r || errno == EAGAIN || errno == EINTR, "futex wait");
    }
}

static void handoff(int *word, int turn) {
    __atomic_store_n(word, turn, __ATOMIC_RELEASE);
    check(syscall(SYS_futex, word, FUTEX_WAKE, 1, NULL, NULL, 0) >= 0, "futex wake");
}

static void deadlines(const char *name) {
    // Measure timer lateness against absolute presentation times. This does
    // not measure decoding, compositing, scanout or actual dropped frames.
    uint64_t epoch = now();
    for (int i = 0; i < SAMPLES; i++) {
        uint64_t target = epoch + (i+1) * 1000000000ULL / 60;
        struct timespec ts = {target / 1000000000, target % 1000000000};
        int r;
        do {
            r = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &ts, NULL);
        } while (r == EINTR);
        check(!r, "absolute sleep");
        uint64_t end = now();
        check(end >= target, "early wakeup");
        samples[i] = end - target;
    }
    report(name);
}

int main(void) {
    int init = getpid() == 1;
    if (init) {
        int tty = open("/dev/ttyS0", O_RDWR);
        dup2(tty, 1);
        dup2(tty, 2);
        mount("proc", "/proc", "proc", 0, NULL);
    }
    setbuf(stdout, NULL);
    attributes();
    stat_line();
    int *word = mmap(NULL, 4096, PROT_READ|PROT_WRITE, MAP_SHARED|MAP_ANONYMOUS, -1, 0);
    check(word != MAP_FAILED, "shared word");
    pid_t child = fork();
    check(child >= 0, "fork");
    if (!child) {
        for (int i = 0; i < SAMPLES; i++) {
            wait_turn(word, 1);
            handoff(word, 0);
        }
        _exit(0);
    }
    for (int i = 0; i < SAMPLES; i++) {
        uint64_t start = now();
        handoff(word, 1);
        wait_turn(word, 0);
        samples[i] = now() - start;
    }
    int status;
    check(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status), "child");
    report("futex_roundtrip");
    for (int i = 0; i < SAMPLES; i++) {
        uint64_t start = now();
        struct timespec req = {0, 250000};
        while (nanosleep(&req, &req) != 0) check(errno == EINTR, "sleep");
        samples[i] = now() - start;
    }
    report("sleep_250us");
    deadlines("60hz_timer_lateness");
    // Keep two other runnable processes on the CPUs for the second run.
    pid_t workers[2];
    for (int i = 0; i < 2; i++) {
        workers[i] = fork();
        check(workers[i] >= 0, "worker fork");
        if (!workers[i]) {
            uint64_t limit = now() + 30000000000ULL;
            __atomic_store_n(&word[i+1], 1, __ATOMIC_RELEASE);
            for (;;) {
                for (int n = 0; n < 100000; n++)
                    if (__atomic_load_n(word, __ATOMIC_ACQUIRE)) _exit(0);
                if (now() > limit) _exit(2);
            }
        }
        while (!__atomic_load_n(&word[i+1], __ATOMIC_ACQUIRE)) {
            struct timespec req = {0, 1000000};
            nanosleep(&req, NULL);
        }
    }
    deadlines("60hz_timer_lateness_2_busy");
    __atomic_store_n(word, 1, __ATOMIC_RELEASE);
    for (int i = 0; i < 2; i++)
        check(waitpid(workers[i], &status, 0) == workers[i] &&
              WIFEXITED(status) && !WEXITSTATUS(status), "worker completion");
    stat_line();
    if (init) {
        FILE *trace = fopen("/proc/sched_trace", "r");
        if (trace) {
            char line[256], event[64];
            unsigned long us, cpu, tid, arg;
            check(fgets(line, sizeof(line), trace) && line[0] == '#', "trace header");
            if (fgets(line, sizeof(line), trace)) {
                check(sscanf(line, "%lu %lu %63s %lu %lu", &us, &cpu, event, &tid, &arg)
                      == 5, "trace event");
                printf("trace sample %s", line);
            }
            fclose(trace);
        }
    }
    puts("SCHED_PROBE_OK");
    if (init) reboot(RB_POWER_OFF);
    return 0;
}

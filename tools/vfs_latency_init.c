/* Static Linux ABI PID 1 for the isolated VFS/latency test image. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      printf("FAIL line %d %s errno=%d\n", __LINE__, #x, errno);               \
      _exit(1);                                                                \
    }                                                                          \
  } while (0)
static long us(void) {
  struct timespec t;
  CHECK(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
  return t.tv_sec * 1000000L + t.tv_nsec / 1000;
}
static char *read_text(const char *path) {
  static char buf[8192];
  int fd = open(path, O_RDONLY);
  CHECK(fd >= 0);
  int n = read(fd, buf, sizeof(buf) - 1);
  CHECK(n > 0);
  buf[n] = 0;
  close(fd);
  return buf;
}
static int isolate_workers;
static int realtime_probe;
static void set_control(const char *path, const char *value);
static void worker(int mode, long *control, int index) {
  if (isolate_workers)
    set_control("/bench/bg/cgroup.procs", "0");
  char buf[65536] = {1};
  int fd = -1;
  if (mode == 3) {
    fd = open("/load", O_CREAT | O_RDWR | O_TRUNC, 0600);
    CHECK(fd >= 0);
  }
  __atomic_add_fetch(control + 5, 1, __ATOMIC_RELEASE);
  while (!__atomic_load_n(control, __ATOMIC_ACQUIRE))
    sched_yield();
  long work = 0;
  while (us() < __atomic_load_n(control, __ATOMIC_ACQUIRE)) {
    if (mode == 1) {
      for (volatile int i = 0; i < 20000; i++) {
      }
    } else if (mode == 2) {
      size_t size = 4 * 1024 * 1024;
      volatile char *p = mmap(NULL, size, PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
      CHECK(p != MAP_FAILED);
      for (size_t i = 0; i < size; i += 4096)
        p[i] = 1;
      CHECK(!munmap((void *)p, size));
    } else {
      CHECK(pwrite(fd, buf, sizeof(buf), work % 32 * sizeof(buf)) ==
            sizeof(buf));
      CHECK(!fsync(fd));
    }
    work++;
  }
  control[1 + index] = work;
  _exit(work == 0);
}
static int compare(const void *a, const void *b) {
  return (*(const long *)a > *(const long *)b) -
         (*(const long *)a < *(const long *)b);
}
static long delay_ns(void) {
  unsigned long run, delay;
  CHECK(sscanf(read_text("/proc/self/schedstat"), "%lu %lu", &run, &delay) ==
        2);
  return delay;
}
static long wake_ns(void) {
  const char *line =
      strstr(read_text("/proc/self/sched"), "wakeup_to_run_sum_ns");
  CHECK(line);
  return strtol(strchr(line, ':') + 1, NULL, 10);
}
struct timers {
  long n, late, dispatch, schedule;
};
static struct timers read_timers(void) {
  struct timers t;
  char *start = strstr(read_text("/proc/self/sched"), "timer_activations");
  CHECK(start &&
        sscanf(start,
               "timer_activations : %ld timer_late_sum_us : %ld "
               "timer_dispatch_sum_us : %ld timer_schedule_sum_us : %ld",
               &t.n, &t.late, &t.dispatch, &t.schedule) == 4);
  return t;
}
static void sample(int mode) {
  printf("BEGIN mode=%d\n", mode);
  struct timers before_timer = read_timers();
  long *control = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(control != MAP_FAILED);
  int count = mode == 4 ? 4 : mode == 0 ? 0 : mode == 1 ? 3 : 1;
  pid_t kids[4];
  for (int i = 0; i < count; i++) {
    kids[i] = fork();
    CHECK(kids[i] >= 0);
    if (!kids[i])
      worker(mode == 4 ? (i < 2 ? 1 : i) : mode, control, i);
  }
  while (__atomic_load_n(control + 5, __ATOMIC_ACQUIRE) != count)
    sched_yield();
  struct sched_param param = {.sched_priority = 20};
  if (realtime_probe)
    CHECK(!sched_setscheduler(0, SCHED_FIFO, &param));
  enum { N = 400, PERIOD = 5000 };
  long jitter[N], missed = 0;
  long wake_before = wake_ns();
  long before = delay_ns();
  long target = us();
  __atomic_store_n(control, target + N * PERIOD, __ATOMIC_RELEASE);
  for (int i = 0; i < N; i++) {
    target += PERIOD;
    struct timespec ts = {target / 1000000, target % 1000000 * 1000};
    int rc;
    do {
      rc = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &ts, NULL);
    } while (rc == EINTR);
    CHECK(!rc);
    jitter[i] = us() - target;
    if (jitter[i] >= PERIOD)
      missed++;
  }
  struct timers end_timer = read_timers();
  long wait = delay_ns() - before;
  long wake = wake_ns() - wake_before;
  if (realtime_probe) {
    param.sched_priority = 0;
    CHECK(!sched_setscheduler(0, SCHED_OTHER, &param));
  }
  qsort(jitter, N, sizeof(long), compare);
  printf("LAT mode=%d n=%d p50=%ld p95=%ld p99=%ld max=%ld missed=%ld "
         "runqueue_us=%ld wake_us=%ld activations=%ld late_us=%ld "
         "dispatch_us=%ld schedule_us=%ld\n",
         mode, N, jitter[199], jitter[379], jitter[395], jitter[N - 1], missed,
         wait / 1000, wake / 1000, end_timer.n - before_timer.n,
         end_timer.late - before_timer.late,
         end_timer.dispatch - before_timer.dispatch,
         end_timer.schedule - before_timer.schedule);
  for (int i = 0; i < count; i++) {
    int status;
    CHECK(waitpid(kids[i], &status, 0) == kids[i] && status == 0);
    printf("WORK mode=%d pid=%d batches=%ld\n",
           mode == 4 ? (i < 2 ? 1 : i) : mode, kids[i], control[1 + i]);
  }
  munmap(control, 4096);
}
static void propagation(void) {
  CHECK(!mount("tmpfs", "/mnt", "tmpfs", 0, NULL));
  CHECK(!mkdir("/mnt/sub", 0755));
  CHECK(!mount(NULL, "/mnt", NULL, MS_SHARED, NULL));
  CHECK(strstr(read_text("/proc/self/mountinfo"), " shared:"));
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    CHECK(!unshare(CLONE_NEWNS));
    CHECK(!mount("tmpfs", "/mnt/sub", "tmpfs", 0, NULL));
    CHECK(!mkdir("/mnt/sub/from_child", 0755));
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  CHECK(!access("/mnt/sub/from_child", F_OK));
  CHECK(!mount("tmpfs", "/mnt/sub", "tmpfs", 0, NULL));
  CHECK(access("/mnt/sub/from_child", F_OK) < 0);
  CHECK(!umount("/mnt/sub"));
  CHECK(!access("/mnt/sub/from_child", F_OK));
  CHECK(!umount("/mnt/sub"));
  CHECK(!mount(NULL, "/mnt", NULL, MS_SLAVE, NULL));
  CHECK(!strstr(read_text("/proc/self/mountinfo"), " master:"));
  CHECK(!mount(NULL, "/mnt", NULL, MS_UNBINDABLE, NULL));
  CHECK(mount("/mnt", "/tmp", NULL, MS_BIND, NULL) < 0 && errno == EINVAL);
  CHECK(!mount(NULL, "/mnt", NULL, MS_PRIVATE | MS_REC, NULL));
  CHECK(!umount("/mnt"));
  puts("PROPAGATION_PASS");
}
static long number(const char *path) {
  return strtol(read_text(path), NULL, 10);
}
static void put(const char *path, long n) {
  char text[32];
  int size = snprintf(text, sizeof text, "%ld\n", n);
  int fd = open(path, O_WRONLY);
  CHECK(fd >= 0);
  CHECK(write(fd, text, size) == size);
  close(fd);
  CHECK(number(path) == n);
}
static long memkb(const char *key) {
  char *line = strstr(read_text("/proc/meminfo"), key);
  CHECK(line);
  return strtol(strchr(line, ':') + 1, NULL, 10);
}
static void resources(void) {
  const char *mode = "/proc/sys/vm/overcommit_memory",
             *kb = "/proc/sys/vm/overcommit_kbytes",
             *ratio = "/proc/sys/vm/overcommit_ratio";
  long oldmode = number(mode), oldkb = number(kb), oldratio = number(ratio);
  const int flags = MAP_ANONYMOUS | MAP_PRIVATE;
  long start = memkb("Committed_AS");
  char *p = mmap(NULL, 12288, PROT_READ, flags, -1, 0);
  CHECK(p != MAP_FAILED);
  CHECK(!mprotect(p + 4096, 4096, PROT_READ | PROT_WRITE));
  CHECK(memkb("Committed_AS") == start + 4);
  CHECK(!munmap(p, 12288));
  CHECK(memkb("Committed_AS") == start);
  p = mmap(NULL, 4096, PROT_WRITE, flags, -1, 0);
  CHECK(p != MAP_FAILED);
  p = mremap(p, 4096, 8192, MREMAP_MAYMOVE);
  CHECK(p != MAP_FAILED);
  CHECK(memkb("Committed_AS") == start + 8);
  CHECK(!munmap(p, 8192));
  p = mmap(NULL, 8192, PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(p != MAP_FAILED);
  CHECK(memkb("Committed_AS") == start + 8);
  CHECK(!munmap(p, 8192));
  CHECK(memkb("Committed_AS") == start);
  put(kb, 4);
  CHECK(number(ratio) == 0);
  put(mode, 2);
  long deny = memkb("CommitLimit") * 1024 + 4096;
  CHECK(mmap(NULL, deny, PROT_WRITE, flags | MAP_NORESERVE, -1, 0) ==
            MAP_FAILED &&
        errno == ENOMEM);
  CHECK(memkb("Committed_AS") == start);
  put(mode, 1);
  p = mmap(NULL, deny, PROT_WRITE, flags | MAP_NORESERVE, -1, 0);
  CHECK(p != MAP_FAILED);
  CHECK(memkb("Committed_AS") == start);
  CHECK(!munmap(p, deny));
  if (oldkb)
    put(kb, oldkb);
  else
    put(ratio, oldratio);
  put(mode, oldmode);
  struct rlimit lim, low;
  CHECK(!getrlimit(RLIMIT_AS, &lim));
  low = lim;
  low.rlim_cur = 4096;
  CHECK(!setrlimit(RLIMIT_AS, &low));
  CHECK(mmap(NULL, 4096, PROT_READ, flags, -1, 0) == MAP_FAILED &&
        errno == ENOMEM);
  CHECK(!setrlimit(RLIMIT_AS, &lim));
  CHECK(!getrlimit(RLIMIT_DATA, &lim));
  low = lim;
  low.rlim_cur = 4096;
  CHECK(!setrlimit(RLIMIT_DATA, &low));
  CHECK(mmap(NULL, 8192, PROT_WRITE, flags, -1, 0) == MAP_FAILED &&
        errno == ENOMEM);
  CHECK(!setrlimit(RLIMIT_DATA, &lim));
  CHECK(memkb("Committed_AS") == start);
  puts("VM_PASS");
  const char *instances = "/proc/sys/fs/inotify/max_user_instances";
  const char *watches = "/proc/sys/fs/inotify/max_user_watches";
  long oi = number(instances), ow = number(watches);
  put(instances, 1);
  put(watches, 1);
  int fd = inotify_init1(IN_NONBLOCK);
  CHECK(fd >= 0);
  CHECK(inotify_init1(0) == -1 && errno == EMFILE);
  int wd = inotify_add_watch(fd, "/tmp", IN_CREATE);
  CHECK(wd >= 0);
  CHECK(inotify_add_watch(fd, "/mnt", IN_CREATE) == -1 && errno == ENOSPC);
  CHECK(!inotify_rm_watch(fd, wd));
  CHECK(inotify_add_watch(fd, "/mnt", IN_CREATE) >= 0);
  CHECK(!close(fd));
  fd = inotify_init1(0);
  CHECK(fd >= 0);
  CHECK(!close(fd));
  put(instances, oi);
  put(watches, ow);
  puts("INOTIFY_PASS");
  const char *threads = "/proc/sys/kernel/threads-max";
  long old = number(threads);
  put(threads, 20);
  int n = 0, st;
  for (; n <= 20; n++) {
    pid_t c = fork();
    if (c == 0)
      _exit(0);
    if (c < 0) {
      CHECK(errno == EAGAIN);
      break;
    }
  }
  CHECK(n < 20);
  printf("THREAD_LIMIT children=%d\n", n);
  for (int i = 0; i < n; i++)
    CHECK(wait(&st) > 0 && st == 0);
  put(threads, old);
  pid_t c = fork();
  CHECK(c >= 0);
  if (!c) {
    struct rlimit l = {1, 1};
    CHECK(!setrlimit(RLIMIT_NPROC, &l));
    CHECK(!setuid(1001));
    CHECK(fork() == -1 && errno == EAGAIN);
    _exit(0);
  }
  CHECK(waitpid(c, &st, 0) == c && st == 0);
  puts("THREAD_PASS");
}
static void pid_wrap(void) {
  const char *path = "/proc/sys/kernel/pid_max";
  long old = number(path);
  put(path, 301);
  int st;
  for (int i = 0; i <= 300; i++) {
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child)
      _exit(0);
    if (child == 300) {
      CHECK(fork() == -1 && errno == EAGAIN);
      CHECK(waitpid(child, &st, 0) == child && st == 0);
      child = fork();
      if (!child)
        _exit(0);
      CHECK(child == 300);
      CHECK(waitpid(child, &st, 0) == child && st == 0);
      put(path, old);
      puts("PID_WRAP_PASS");
      return;
    }
    CHECK(waitpid(child, &st, 0) == child && st == 0);
  }
  CHECK(0);
}
static void set_control(const char *path, const char *value) {
  int fd = open(path, O_WRONLY);
  CHECK(fd >= 0);
  CHECK(write(fd, value, strlen(value)) == (ssize_t)strlen(value));
  close(fd);
}
static void pin(void) {
  cpu_set_t set;
  CPU_ZERO(&set);
  CPU_SET(0, &set);
  CHECK(!sched_setaffinity(0, sizeof(set), &set));
}
static void reap(pid_t p) {
  int st;
  CHECK(waitpid(p, &st, 0) == p && st == 0);
}
static long field(const char *path, const char *key) {
  char *s = strstr(read_text(path), key);
  CHECK(s);
  return strtol(s + strlen(key), NULL, 10);
}
static long pressure_total(const char *path, int full) {
  char *text = read_text(path);
  const char *line = strstr(text, full ? "full avg10=" : "some avg10=");
  CHECK(line && strstr(line, " avg60=") && strstr(line, " avg300="));
  const char *total = strstr(line, " total=");
  CHECK(total);
  return strtol(total + 7, NULL, 10);
}
static void group_test(void) {
  pin();
  CHECK(!mkdir("/cg", 0755));
  CHECK(!mount("none", "/cg", "cgroup2", 0, NULL));
  set_control("/cg/cgroup.subtree_control", "+cpu");
  CHECK(!mkdir("/cg/a", 0755) && !mkdir("/cg/b", 0755));
  long initial = pressure_total("/proc/pressure/cpu", 0);
  CHECK(pressure_total("/proc/pressure/cpu", 1) == 0);
  CHECK(pressure_total("/proc/pressure/io", 0) >= 0);
  CHECK(pressure_total("/proc/pressure/memory", 0) >= 0);
  set_control("/cg/a/cpu.weight", "100");
  set_control("/cg/b/cpu.weight", "300");
  volatile long *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                               MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(shared != MAP_FAILED);
  pid_t p[3];
  for (int i = 0; i < 3; i++) {
    p[i] = fork();
    CHECK(p[i] >= 0);
    if (!p[i]) {
      set_control(i == 0 ? "/cg/b/cgroup.procs" : "/cg/a/cgroup.procs", "0");
      shared[i + 1] = 1;
      while (!shared[0])
        sched_yield();
      while (us() < shared[0]) {
      }
      _exit(0);
    }
  }
  while (!(shared[1] && shared[2] && shared[3]))
    sched_yield();
  shared[0] = us() + 1200000;
  for (int i = 0; i < 3; i++)
    reap(p[i]);
  long a = field("/cg/a/cpu.stat", "usage_usec");
  long b = field("/cg/b/cpu.stat", "usage_usec");
  printf("GROUP_WEIGHT a=%ld b=%ld\n", a, b);
  CHECK(a > 0 && b > 2 * a && b < 4 * a);
  CHECK(field("/cg/a/cpu.stat", "wait_usec") > 0);
  set_control("/cg/a/cgroup.subtree_control", "+cpu");
  CHECK(!mkdir("/cg/a/child", 0755));
  set_control("/cg/a/cpu.max", "20000 100000");
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    set_control("/cg/a/child/cgroup.procs", "0");
    long end = us() + 1000000;
    // An uncontested yield must still consume the parent's CPU budget.
    while (us() < end)
      CHECK(!sched_yield());
    _exit(0);
  }
  reap(child);
  long delta = field("/cg/a/cpu.stat", "usage_usec") - a;
  long periods = field("/cg/a/cpu.stat", "nr_throttled");
  printf("GROUP_QUOTA usage=%ld throttles=%ld\n", delta, periods);
  CHECK(delta > 120000 && delta < 320000 && periods >= 7);
  long some = pressure_total("/cg/a/cpu.pressure", 0);
  long full = pressure_total("/cg/a/cpu.pressure", 1);
  long global = pressure_total("/proc/pressure/cpu", 0) - initial;
  printf("PSI cpu_some=%ld group_some=%ld group_full=%ld\n", global, some,
         full);
  CHECK(global > 0 && some >= full && full > 0);
  // This group has now been contending for more than one PSI period.
  const char *cpu = read_text("/cg/a/cpu.pressure");
  CHECK(!strncmp(cpu, "some avg10=", 11) && strtod(cpu + 11, NULL) > 0);
  CHECK(pressure_total("/cg/a/child/cpu.pressure", 1) > 0);
  // Move a runnable thread, then let it exit from the new group.
  shared[0] = 0;
  shared[1] = 0;
  child = fork();
  CHECK(child >= 0);
  if (!child) {
    shared[1] = 1;
    while (!shared[0])
      sched_yield();
    CHECK(strstr(read_text("/proc/self/cgroup"), "/b"));
    _exit(0);
  }
  while (!shared[1])
    sched_yield();
  char pid[32];
  snprintf(pid, sizeof(pid), "%d", child);
  set_control("/cg/b/cgroup.procs", pid);
  shared[0] = 1;
  reap(child);
  puts("GROUP_PASS");
}
static void rt_test(void) {
  pin();
  struct sched_param param = {.sched_priority = 100};
  CHECK(sched_setscheduler(0, SCHED_FIFO, &param) == -1 && errno == EINVAL);
  param.sched_priority = 21;
  CHECK(!sched_setscheduler(0, SCHED_FIFO | SCHED_RESET_ON_FORK, &param));
  param.sched_priority = 0;
  CHECK(!sched_getparam(0, &param) && param.sched_priority == 21);
  struct timespec interval;
  CHECK(!sched_rr_get_interval(0, &interval) && !interval.tv_sec &&
        !interval.tv_nsec);
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    CHECK(sched_getscheduler(0) == SCHED_OTHER);
    struct rlimit lim = {10, 10};
    CHECK(!setrlimit(RLIMIT_RTPRIO, &lim));
    CHECK(!setuid(1000));
    CHECK(sched_setscheduler(0, SCHED_FIFO, &param) == -1 && errno == EPERM);
    param.sched_priority = 10;
    CHECK(!sched_setscheduler(0, SCHED_FIFO, &param));
    _exit(0);
  }
  reap(child);
  struct {
    uint32_t size, policy;
    uint64_t flags;
    int32_t nice;
    uint32_t priority;
    uint64_t runtime, deadline, period;
  } attr = {.size = 48, .policy = SCHED_RR, .priority = 21};
  CHECK(!syscall(SYS_sched_setattr, 0, &attr, 0));
  memset(&attr, 0, sizeof(attr));
  CHECK(!syscall(SYS_sched_getattr, 0, &attr, sizeof(attr), 0));
  CHECK(attr.policy == SCHED_RR && attr.priority == 21 && !attr.flags);
  param.sched_priority = 22;
  CHECK(!sched_setparam(0, &param));
  CHECK(!sched_rr_get_interval(0, &interval) && !interval.tv_sec &&
        interval.tv_nsec == 100000000);
  volatile long *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                               MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(shared != MAP_FAILED);
  // Equal-priority FIFO keeps its place until it blocks or yields.
  CHECK(!sched_setscheduler(0, SCHED_FIFO, &param));
  child = fork();
  CHECK(child >= 0);
  if (!child) {
    shared[6] = 1;
    _exit(0);
  }
  long until = us() + 30000;
  while (us() < until) {
  }
  CHECK(!shared[6]);
  // Move the second queued task to a higher priority. It must preempt
  // both the current FIFO task and its older peer, without losing the peer.
  pid_t high = fork();
  CHECK(high >= 0);
  if (!high) {
    shared[7] = 1;
    _exit(0);
  }
  struct sched_param boosted = {.sched_priority = 80};
  CHECK(!sched_setparam(high, &boosted));
  long limit = us() + 100000;
  while (!shared[7] && us() < limit) {
  }
  CHECK(shared[7] && !shared[6]);
  CHECK(!sched_yield());
  CHECK(shared[6]);
  reap(high);
  reap(child);
  CHECK(!sched_setscheduler(0, SCHED_RR, &param));
  long start = us();
  child = fork();
  CHECK(child >= 0);
  if (!child) {
    CHECK(sched_getscheduler(0) == SCHED_RR);
    CHECK(!sched_getparam(0, &param) && param.sched_priority == 22);
    shared[0] = us();
    while (us() < start + 450000)
      shared[1]++;
    _exit(0);
  }
  while (us() < start + 450000)
    shared[2]++;
  reap(child);
  printf("RR first=%ld child=%ld parent=%ld\n", shared[0] - start, shared[1],
         shared[2]);
  CHECK(shared[1] && shared[2] && shared[0] - start < 350000);
  param.sched_priority = 0;
  CHECK(!sched_setscheduler(0, SCHED_OTHER, &param));
  const char *period = "/proc/sys/kernel/sched_rt_period_us";
  const char *runtime = "/proc/sys/kernel/sched_rt_runtime_us";
  CHECK(atoi(read_text(period)) == 1000000 &&
        atoi(read_text(runtime)) == 950000);
  int defaults =
      strstr(read_text("/proc/cmdline"), "test.rt_default=1") != NULL;
  if (!defaults) {
    // Make budget exhaustion observable even with substantial IRQ time in TCG.
    set_control(runtime, "50000");
    set_control(period, "100000");
    int fd = open(runtime, O_WRONLY);
    CHECK(fd >= 0);
    CHECK(write(fd, "100001", 6) == -1 && errno == EINVAL);
    close(fd);
    CHECK(atoi(read_text(period)) == 100000 &&
          atoi(read_text(runtime)) == 50000);
  }
  child = fork();
  CHECK(child >= 0);
  if (!child) {
    param.sched_priority = 20;
    CHECK(!sched_setscheduler(0, SCHED_FIFO, &param));
    struct timespec before, after;
    CHECK(!clock_gettime(CLOCK_THREAD_CPUTIME_ID, &before));
    shared[3] = us();
    while (us() < shared[3] + 2100000) {
    }
    CHECK(!clock_gettime(CLOCK_THREAD_CPUTIME_ID, &after));
    shared[5] = (after.tv_sec - before.tv_sec) * 1000000 +
                (after.tv_nsec - before.tv_nsec) / 1000;
    shared[4] = 1;
    _exit(0);
  }
  while (!shared[3])
    sched_yield();
  long first = us() - shared[3], done = shared[4];
  reap(child);
  printf("FIFO cpu=%ld first_normal=%ld done=%ld\n", shared[5], first, done);
  CHECK(!done);
  if (!defaults) {
    CHECK(shared[5] > 700000 && shared[5] < 1300000 && first < 350000);
    set_control(period, "1000000");
    set_control(runtime, "950000");
  }
  puts("RT_PASS");
}
int main(void) {
  if (getpid() != 1)
    return 1;
  setbuf(stdout, NULL);
  printf("BOOT dev=%d proc=%d sys=%d\n", !access("/dev/console", F_OK),
         !access("/proc/self", F_OK), !access("/sys/devices", F_OK));
  CHECK(access("/proc/self", F_OK) && access("/sys/devices", F_OK));
  if (access("/dev/console", F_OK))
    CHECK(!mount("devtmpfs", "/dev", "devtmpfs", 0, NULL));
  CHECK(!mount("proc", "/proc", "proc", 0, NULL));
  CHECK(!mount("sysfs", "/sys", "sysfs", 0, NULL));
  printf("MOUNTS %s", read_text("/proc/self/mountinfo"));
  char *line = read_text("/proc/self/stat");
  printf("STAT %s", line);
  char *tail = strrchr(line, ')');
  CHECK(tail);
  int fields = 2;
  for (char *p = strtok(tail + 1, " \n"); p; p = strtok(NULL, " \n"))
    fields++;
  CHECK(fields == 52);
  printf("STATM %s", read_text("/proc/self/statm"));
  printf("CPU %s", read_text("/proc/stat"));
  CHECK(!access("/sys/devices/system/cpu/online", R_OK));
  puts("MOUNT_ABI_PASS");
  if (strstr(read_text("/proc/cmdline"), "test.propagation=1"))
    propagation();
  if (strstr(read_text("/proc/cmdline"), "test.resources=1"))
    resources();
  if (strstr(read_text("/proc/cmdline"), "test.pidwrap=1"))
    pid_wrap();
  if (strstr(read_text("/proc/cmdline"), "test.groups=1"))
    group_test();
  if (strstr(read_text("/proc/cmdline"), "test.rt=1"))
    rt_test();
  isolate_workers = strstr(read_text("/proc/cmdline"), "test.bg=1") != NULL;
  realtime_probe = strstr(read_text("/proc/cmdline"), "test.fifo=1") != NULL;
  if (isolate_workers) {
    CHECK(!mkdir("/bench", 0755));
    CHECK(!mount("none", "/bench", "cgroup2", 0, NULL));
    set_control("/bench/cgroup.subtree_control", "+cpu");
    CHECK(!mkdir("/bench/bg", 0755));
    set_control("/bench/bg/cpu.weight", "25");
    set_control("/bench/bg/cpu.max", "150000 100000");
  }
  if (strstr(read_text("/proc/cmdline"), "test.latency=1"))
    for (int mode = 0; mode <= 4; mode++)
      sample(mode);
  if (strstr(read_text("/proc/cmdline"), "sched_trace")) {
    char *snapshot = read_text("/proc/sched_trace");
    CHECK(strstr(snapshot, "spin_wait_max_ns") &&
          strstr(snapshot, "irq_max_us"));
    puts("TRACE_PASS");
  }
  printf("FINAL %s", read_text("/proc/stat"));
  puts("VFS_TEST_PASS");
  sync();
  reboot(RB_POWER_OFF);
  for (;;)
    pause();
}

// Run as root with CAP_SYS_RESOURCE on a Linux or SpaceOS test guest.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(expr)                                                            \
  do {                                                                         \
    if (!(expr)) {                                                             \
      dprintf(2, "OOM ABI failed at %d: %s (errno %d)\n", __LINE__, #expr,     \
              errno);                                                          \
      _exit(1);                                                                \
    }                                                                          \
  } while (0)
static const char path[] = "/proc/self/oom_score_adj";

static int value(int fd) {
  char buf[32];
  ssize_t n = pread(fd, buf, sizeof buf - 1, 0);
  CHECK(n > 0 && buf[n - 1] == '\n');
  buf[n] = 0;
  return atoi(buf);
}

static void adjust(const char *s, int error) {
  int fd = open(path, O_WRONLY);
  CHECK(fd >= 0);
  ssize_t n = write(fd, s, strlen(s));
  CHECK(error ? n == -1 && errno == error : n == (ssize_t)strlen(s));
  close(fd);
}

static int shared(void *unused) {
  (void)unused;
  adjust("42", 0);
  return 0;
}

static void reap(pid_t pid) {
  int status;
  CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && status == 0);
}

int main(int argc, char **argv) {
  if (argc == 2) {
    CHECK(value(open(path, O_RDONLY)) == 42);
    CHECK(setuid(65534) == 0);
    // Restore ownership of proc files after setuid, not CAP_SYS_RESOURCE.
    CHECK(prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) == 0);
    adjust("1000", 0);
    adjust("41", EACCES);
    adjust("42", 0);
    return 0;
  }
  int fd = open(path, O_RDONLY);
  CHECK(fd >= 0);
  adjust(" -1000\n", 0);
  CHECK(value(fd) == -1000);
  CHECK(value(open("/proc/self/oom_score", O_RDONLY)) == 0);
  adjust("-1001", EINVAL);
  adjust("1001", EINVAL);
  adjust("08", EINVAL);
  adjust("2147483648", ERANGE);
  CHECK(value(fd) == -1000);
  adjust("0x10", 0);
  CHECK(value(fd) == 16);
  static char stack[65536] __attribute__((aligned(16)));
  reap(clone(shared, stack + sizeof stack, CLONE_VM | CLONE_VFORK | SIGCHLD,
             NULL));
  CHECK(value(fd) == 16);
  reap(clone(shared, stack + sizeof stack, CLONE_VM | SIGCHLD, NULL));
  CHECK(value(fd) == 42);
  pid_t pid = fork();
  if (!pid) {
    execl(argv[0], argv[0], "child", (char *)NULL);
    _exit(2);
  }
  reap(pid);
  CHECK(value(fd) == 42);
  dprintf(1, "OOM ABI passed\n");
  return 0;
}

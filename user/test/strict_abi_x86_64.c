// Run as an x86-64 userspace regression test, or as init on a test image.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      dprintf(2, "ABI FAIL line %d: %s errno=%d\n", __LINE__, #x, errno);      \
      _exit(1);                                                                \
    }                                                                          \
  } while (0)
#define ERR(x, e) CHECK((x) == -1 && errno == (e))

static void packets(void) {
  int p[2];
  char b[4100] = {0};
  CHECK(pipe2(p, O_DIRECT | O_NONBLOCK | O_CLOEXEC) == 0);
  CHECK(fcntl(p[1], F_GETFL) & O_DIRECT);
  CHECK(!(fcntl(p[0], F_GETFL) & O_DIRECT));
  CHECK(write(p[1], "abc", 3) == 3 && write(p[1], "de", 2) == 2);
  CHECK(read(p[0], b, 1) == 1 && b[0] == 'a');
  CHECK(read(p[0], b, sizeof b) == 2 && !memcmp(b, "de", 2));
  CHECK(write(p[1], b, sizeof b) == sizeof b);
  CHECK(read(p[0], b, sizeof b) == 4096);
  CHECK(read(p[0], b, sizeof b) == 4);
  struct iovec v[] = {{b, 1}, {b + 1, 2}};
  CHECK(writev(p[1], v, 2) == 3 && readv(p[0], v, 2) == 3);
  CHECK(write(p[1], "x", 1) == 1);
  CHECK(fcntl(p[1], F_SETFL, O_NONBLOCK) == 0);
  CHECK(write(p[1], "a", 1) == 1 && write(p[1], "b", 1) == 1);
  CHECK(read(p[0], b, 8) == 1 && read(p[0], b, 8) == 2);
  ERR(syscall(277, p[1], 0, 1, 2), ESPIPE);
  close(p[0]);
  close(p[1]);
}

static void directories(void) {
  int dir = open("/sys/block", O_DIRECTORY | O_RDONLY);
  CHECK(dir >= 0);
  char buf[4096], path[512];
  ERR(syscall(78, dir, buf, 1), EINVAL);
  int disks = 0, n;
  while ((n = syscall(78, dir, buf, sizeof buf)) > 0) {
    for (int i = 0; i < n;) {
      unsigned short len;
      memcpy(&len, buf + i + 16, 2);
      CHECK(len >= 24 && !(len % 8) && i + len <= n);
      char *name = buf + i + 18;
      CHECK(memchr(name, 0, len - 19));
      if (name[0] != '.') {
        CHECK(buf[i + len - 1] == 10);
        snprintf(path, sizeof path, "/sys/block/%s/size", name);
        int fd = open(path, O_RDONLY);
        CHECK(fd >= 0);
        char size[32];
        CHECK(read(fd, size, sizeof size) > 0);
        close(fd);
        disks++;
      }
      i += len;
    }
  }
  CHECK(n == 0 && disks > 0);
  CHECK(lseek(dir, 0, SEEK_CUR) > 0);
  CHECK(lseek(dir, 0, SEEK_SET) == 0);
  CHECK(syscall(217, dir, buf, sizeof buf) > 0);
  CHECK(syscall(78, dir, buf, sizeof buf) == 0);
  close(dir);
}

static void messages(void) {
  int s[2];
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, s) == 0);
  CHECK(write(s[0], "ab", 2) == 2 && write(s[0], "c", 1) == 1);
  struct mmsghdr msgs[3] = {0};
  struct iovec v[3];
  char b[3][8];
  for (int i = 0; i < 3; i++) {
    v[i] = (struct iovec){b[i], 8};
    msgs[i].msg_hdr.msg_iov = &v[i];
    msgs[i].msg_hdr.msg_iovlen = 1;
  }
  struct timespec ts = {5, 0};
  CHECK(syscall(299, s[1], msgs, 3, MSG_WAITFORONE, &ts) == 2);
  CHECK(msgs[0].msg_len == 2 && msgs[1].msg_len == 1 && b[1][0] == 'c');
  ERR(syscall(299, s[1], msgs, 3, MSG_DONTWAIT, NULL), EAGAIN);
  close(s[0]);
  close(s[1]);
}

static void sharing(int fd) {
  int *a =
      mmap(NULL, 4096, 3, MAP_SHARED | (fd < 0 ? MAP_ANONYMOUS : 0), fd, 0);
  int *b = fd < 0 ? a : mmap(NULL, 4096, 3, MAP_SHARED, fd, 0);
  CHECK(a != MAP_FAILED && b != MAP_FAILED);
  a[1] = 0;
  pid_t pid = fork();
  CHECK(pid >= 0);
  if (!pid) {
    struct timespec limit = {3, 0};
    CHECK(syscall(202, b + 1, 0, 0, &limit, NULL, 0) == 0);
    _exit(0);
  }
  int woke = 0;
  for (int i = 0; i < 1000 && !woke; i++) {
    usleep(1000);
    CHECK(syscall(202, a + 1, 129, 1, 0, 0, 0) == 0);
    CHECK(syscall(202, a + 2, 1, 1, 0, 0, 0) == 0);
    woke = syscall(202, a + 1, 1, 1, 0, 0, 0);
  }
  int status;
  CHECK(woke == 1 && waitpid(pid, &status, 0) == pid && status == 0);
  munmap(a, 4096);
  if (a != b)
    munmap(b, 4096);
}

static void seals(void) {
  char *p = mmap(NULL, 12288, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(p != MAP_FAILED);
  ERR(syscall(462, p + 1, 1, 0), EINVAL);
  ERR(syscall(462, p, 1, 1), EINVAL);
  CHECK(munmap(p + 8192, 4096) == 0);
  ERR(syscall(462, p, 12288, 0), ENOMEM);
  CHECK(mprotect(p, 4096, PROT_READ) == 0);
  CHECK(syscall(462, p, 1, 0) == 0 && syscall(462, p, 4096, 0) == 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    ERR(munmap(p, 4096), EPERM);
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  ERR(mprotect(p, 4096, 3), EPERM);
  ERR(madvise(p, 4096, MADV_DONTNEED), EPERM);
  ERR(munmap(p, 8192), EPERM);
  CHECK(munmap(p + 4096, 4096) == 0);
  CHECK(mmap(p, 4096, 3, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) ==
            MAP_FAILED &&
        errno == EPERM);
}

static void remote_fd(void) {
  int pipefd[2];
  CHECK(pipe(pipefd) == 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    char c;
    CHECK(read(pipefd[0], &c, 1) == 1 && c == 'Z');
    _exit(0);
  }
  int pidfd = syscall(434, child, 0);
  CHECK(pidfd >= 0);
  close(pipefd[1]); // Only the child owns the writer now.
  int copy = syscall(438, pidfd, pipefd[1], 0);
  CHECK(copy >= 0 && (fcntl(copy, F_GETFD) & FD_CLOEXEC));
  close(pipefd[0]);
  CHECK(write(copy, "Z", 1) == 1);
  close(copy);
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  ERR(syscall(438, pidfd, 0, 0), ESRCH);
  close(pidfd);
}

static void ranges(void) {
  // PID 1 runs on the writable ext4 test image. Avoid a tmpfs over /tmp.
  char name[32];
  strcpy(name, getpid() == 1 ? "/abXXXXXX" : "/tmp/abiXXXXXX");
  int f = mkstemp(name);
  CHECK(f >= 0);
  // Commit allocation first. The two range writes should reach the
  // device without a subsequent fsync or a metadata commit.
  char data[12288];
  memset(data, '0', sizeof data);
  CHECK(write(f, data, sizeof data) == sizeof data && fsync(f) == 0);
  memset(data, 'X', 4096);
  memset(data + 4096, 'A', 4096);
  memset(data + 8192, 'B', 4096);
  CHECK(pwrite(f, data, sizeof data, 0) == sizeof data);
  CHECK(syscall(277, f, 8191, 1, 2) == 0);
  CHECK(syscall(277, f, 4096, 4096, 4) == 0);
  CHECK(syscall(277, f, 8192, 0, 7) == 0);
  ERR(syscall(277, f, 0x7fffffffffffffffL, 1, 2), EINVAL);
  close(f);
  if (getpid() == 1)
    dprintf(1, "Range test file %s\n", name);
  else
    CHECK(unlink(name) == 0);
}

static void proc_stat(void) {
  static const char *keys[] = {"intr", "ctxt", "btime", "processes",
                               "procs_running", "procs_blocked", "softirq"};
  struct timespec uptime;
  CHECK(clock_gettime(CLOCK_BOOTTIME, &uptime) == 0);
  long long boot = time(NULL) - uptime.tv_sec;
  FILE *f = fopen("/proc/stat", "r");
  CHECK(f != NULL);
  char *line = NULL;
  size_t size = 0, next = 0;
  while (getline(&line, &size, f) >= 0) {
    if (!strncmp(line, "cpu", 3))
      continue;
    CHECK(next < sizeof keys / sizeof *keys);
    char *p = strtok(line, " \t\n");
    CHECK(p && !strcmp(p, keys[next]));
    unsigned fields = 0;
    unsigned long long total = 0, sum = 0;
    while ((p = strtok(NULL, " \t\n"))) {
      char *end;
      errno = 0;
      unsigned long long n = strtoull(p, &end, 10);
      CHECK(!errno && *p != '-' && !*end);
      if (!fields++)
        total = n;
      else
        sum += n;
    }
    if (!strcmp(keys[next], "intr"))
      CHECK(fields > 1 && total >= sum);
    else if (!strcmp(keys[next], "softirq"))
      CHECK(fields == 11 && total == sum);
    else
      CHECK(fields == 1);
    if (!strcmp(keys[next], "btime"))
      CHECK(total > 0 && llabs((long long)total - boot) <= 1);
    next++;
  }
  CHECK(!ferror(f) && next == sizeof keys / sizeof *keys);
  free(line);
  fclose(f);
}

int main(int argc, char **argv) {
  if (argc == 2 && !strcmp(argv[1], "--proc-stat")) {
    proc_stat();
    puts("PROC_STAT_OK");
    return 0;
  }
  if (getpid() != 1 || access("/proc/stat", R_OK) == 0)
    proc_stat();
  int fd = memfd_create("test", 0);
  char c;
  CHECK(fd >= 0 && ftruncate(fd, 4096) == 0);
  ERR(syscall(17, fd, &c, 1, -1L), EINVAL);
  ERR(syscall(17, -1, NULL, 0, -1L), EINVAL);
  ERR(syscall(277, fd, -1L, 0, 0), EINVAL);
  ERR(syscall(277, fd, 0, 0, 8), EINVAL);
  CHECK(syscall(277, fd, 0, 0, 7) == 0);
  ERR(syscall(78, -1, NULL, 0), EBADF);
  ERR(syscall(277, -1, 0, 0, 0), EBADF);
  ERR(syscall(299, -1, NULL, 0, 0, NULL), EBADF);
  ERR(syscall(438, -1, 0, 0), EBADF);
  CHECK(syscall(462, NULL, 0, 0) == 0);
  packets();
  directories();
  messages();
  ranges();
  sharing(fd);
  sharing(-1);
  remote_fd();
  int pidfd = syscall(434, getpid(), 0);
  CHECK(pidfd >= 0);
  int copy = syscall(438, pidfd, fd, 0);
  CHECK(copy >= 0 && (fcntl(copy, F_GETFD) & FD_CLOEXEC));
  CHECK(lseek(copy, 7, SEEK_SET) == 7 && lseek(fd, 0, SEEK_CUR) == 7);
  ERR(syscall(438, pidfd, fd, 1), EINVAL);
  close(copy);
  close(pidfd);
  close(fd);
  seals();
  dprintf(1, "STRICT_ABI_REGRESSION_OK\n");
  while (getpid() == 1)
    pause();
  return 0;
}

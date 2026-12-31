// Destructive low-memory test: only run in a disposable, small guest.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      dprintf(2, "pressure failure at %d: %s errno=%d\n", __LINE__, #x,        \
              errno);                                                          \
      _exit(1);                                                                \
    }                                                                          \
  } while (0)

static void adjust(const char *text) {
  int fd = open("/proc/self/oom_score_adj", O_WRONLY);
  CHECK(fd >= 0 && write(fd, text, strlen(text)) == (ssize_t)strlen(text));
  close(fd);
}

static void touch(size_t length) {
  volatile char *p = mmap(NULL, length, PROT_READ | PROT_WRITE,
                          MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
  CHECK(p != MAP_FAILED);
  for (size_t i = 0; i < length; i += 4096)
    p[i] = 1;
}

int main(int argc, char **argv) {
  if (argc != 2 || strcmp(argv[1], "--disposable-guest"))
    return 2;
  adjust("-1000");
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    adjust("1000");
    dprintf(1, "OOM pressure victim pid=%d\n", getpid());
    touch(1024UL << 20);
    _exit(3);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child);
  dprintf(1, "OOM pressure wait status=%d\n", status);
  CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
  touch(64UL << 20);
  dprintf(1, "OOM pressure passed: 64 MiB reused\n");
  return 0;
}

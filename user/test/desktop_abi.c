// Desktop regressions. Run on a multi-vCPU guest after networking starts.
#define _GNU_SOURCE
#include <errno.h>
#include <linux/ethtool.h>
#include <linux/sockios.h>
#include <net/if.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      dprintf(2, "desktop ABI failure at %d: %s (errno %d)\n", __LINE__, #x,   \
              errno);                                                          \
      _exit(1);                                                                \
    }                                                                          \
  } while (0)

static void driver(int fd, const char *name, const char *expected) {
  struct ethtool_drvinfo info = {.cmd = ETHTOOL_GDRVINFO};
  struct ifreq req = {.ifr_data = (void *)&info};
  CHECK(strlen(name) < IFNAMSIZ);
  strcpy(req.ifr_name, name);
  int r = ioctl(fd, SIOCETHTOOL, &req);
  if (expected)
    CHECK(!r && !strncmp(info.driver, expected, sizeof info.driver));
  else
    CHECK(r == -1 && errno == EOPNOTSUPP);
}

static void keepalive(void) {
  int fd = socket(AF_INET, SOCK_STREAM, 0), value, configured;
  socklen_t len = sizeof value;
  FILE *f = fopen("/proc/sys/net/ipv4/tcp_keepalive_time", "r");
  CHECK(f && fscanf(f, "%d", &configured) == 1);
  fclose(f);
  CHECK(!getsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &value, &len));
  CHECK(value == configured);
  value = 0;
  CHECK(setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &value, len) == -1 &&
        errno == EINVAL);
  value = 17;
  CHECK(!setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &value, len));
  value = 0;
  CHECK(!getsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &value, &len) &&
        value == 17);
  close(fd);
}

static void wait_ok(pid_t pid, int code) {
  int status;
  CHECK(pid > 0 && waitpid(pid, &status, 0) == pid);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == code);
}

int main(int argc, char **argv) {
  int fd = socket(AF_INET, SOCK_DGRAM, 0);
  CHECK(fd >= 0);
  driver(fd, "lo", NULL);
  if (argc == 3)
    driver(fd, argv[1], argv[2]);
  close(fd);
  keepalive();

  // Independent stacks and distinct child return codes catch a clone using
  // another task's saved context after preemption.
  pid_t workers[6];
  for (int i = 0; i < 6; i++) {
    workers[i] = fork();
    CHECK(workers[i] >= 0);
    if (!workers[i]) {
      for (int j = 0; j < 300; j++) {
        volatile int cookie = (i * 31 + j) % 123;
        pid_t child = fork();
        if (!child)
          _exit(cookie);
        wait_ok(child, cookie);
      }
      _exit(0);
    }
  }
  for (int i = 0; i < 6; i++)
    wait_ok(workers[i], 0);
  puts("DESKTOP_ABI_OK");
}

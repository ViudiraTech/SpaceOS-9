// Run only in an isolated guest: this temporarily lowers a global limit.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static const char max_path[] = "/proc/sys/fs/file-max";
static int number(int fd, unsigned long *limit) {
  char text[128];
  unsigned long count, unused;
  ssize_t n = pread(fd, text, sizeof text - 1, 0);
  if (n <= 0)
    return -1;
  text[n] = 0;
  return sscanf(text, "%lu %lu %lu", &count, &unused, limit) == 3 && !unused
             ? (int)count
             : -1;
}
int main(int argc, char **argv) {
  if (argc != 2 || strcmp(argv[1], "--disposable-guest"))
    return 2;
  int fd = open("/proc/sys/fs/file-nr", O_RDONLY);
  int control = open(max_path, O_RDWR);
  unsigned long old, limit;
  if (fd < 0 || control < 0 || number(fd, &old) < 0)
    return 1;
  if (write(control, "-1", 2) != -1 || errno != EINVAL)
    return 1;
  if (write(control, "0", 1) != 1)
    return 1;
  int bypass = open("/dev/null", O_RDONLY);
  int ok = bypass >= 0 && number(fd, &limit) > 0 && !limit;
  pid_t child = fork();
  if (!child) {
    if (setuid(65534) || dup(fd) < 0)
      _exit(1);
    _exit(!(open("/dev/null", O_RDONLY) == -1 && errno == ENFILE));
  }
  int status;
  ok = ok && child > 0 && waitpid(child, &status, 0) == child && !status;
  char text[32];
  int len = snprintf(text, sizeof text, "%lu", old);
  if (lseek(control, 0, SEEK_SET) != 0 || write(control, text, len) != len ||
      number(fd, &limit) < 0 || limit != old)
    return 1;
  dprintf(1, "file-max %s: restored %lu\n", ok ? "passed" : "failed", old);
  return !ok;
}

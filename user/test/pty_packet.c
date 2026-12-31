// Linux PTY packet mode, including the VTE setup sequence. Never use stdin.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      dprintf(2, "pty_packet:%d: %s (errno %d)\n", __LINE__, #x, errno);       \
      _exit(1);                                                                \
    }                                                                          \
  } while (0)

static int master;

static void ready(short expected) {
  struct pollfd p = {.fd = master, .events = POLLIN | POLLRDNORM | POLLPRI};
  CHECK(poll(&p, 1, expected ? 1000 : 0) == !!expected);
  CHECK(p.revents == expected);
}

static void status(unsigned char expected) {
  unsigned char buf[32];
  ready(POLLIN | POLLRDNORM | POLLPRI);
  CHECK(read(master, buf, sizeof buf) == 1);
  CHECK(buf[0] == expected);
  printf("status 0x%02x\n", expected);
}

static void data(const char *expected, size_t n) {
  unsigned char buf[32];
  ready(POLLIN | POLLRDNORM);
  CHECK(n < sizeof buf && read(master, buf, n + 1) == (ssize_t)n + 1);
  CHECK(buf[0] == TIOCPKT_DATA && !memcmp(buf + 1, expected, n));
}

int main(void) {
  int mode = -1, on = 7, off = 0, count;
  const int flags = O_RDWR | O_NOCTTY | O_NONBLOCK | O_CLOEXEC;
  char buf[8];
  alarm(10);
  master = posix_openpt(flags);
  CHECK(master >= 0 && grantpt(master) == 0 && unlockpt(master) == 0);
  CHECK(ioctl(master, TIOCGPKT, &mode) == 0 && mode == 0);
  CHECK(ioctl(master, TIOCPKT, &on) == 0);
  CHECK(ioctl(master, TIOCGPKT, &mode) == 0 && mode == 1);
  int slave = ioctl(master, TIOCGPTPEER, flags);
  CHECK(slave >= 0 && (fcntl(slave, F_GETFD) & FD_CLOEXEC));
  CHECK(ioctl(slave, TIOCPKT, &on) == -1 && errno == ENOTTY);
  CHECK(ioctl(slave, TIOCGPKT, &mode) == -1 && errno == ENOTTY);
  struct winsize ws = {.ws_row = 35, .ws_col = 100}, got;
  CHECK(ioctl(master, TIOCSWINSZ, &ws) == 0);
  CHECK(ioctl(slave, TIOCGWINSZ, &got) == 0 && got.ws_row == 35 &&
        got.ws_col == 100);
  struct termios t;
  CHECK(tcgetattr(master, &t) == 0);
  t.c_iflag |= IXON | IUTF8;
  t.c_lflag &= ~ECHO;
  CHECK(tcsetattr(master, TCSANOW, &t) == 0);
  ready(0);
  CHECK(read(master, buf, sizeof buf) == -1 && errno == EAGAIN);
  puts("TIOCPKT/TIOCGPKT, TIOCGPTPEER, winsize and termios OK");

  CHECK(write(slave, "ab\n", 3) == 3);
  ready(POLLIN | POLLRDNORM);
  CHECK(ioctl(master, FIONREAD, &count) == 0 && count == 4);
  CHECK(tcflush(slave, TCIFLUSH) == 0);
  CHECK(ioctl(master, TIOCPKT, &on) ==
        0); // idempotent, preserve pending status
  CHECK(read(master, buf, 0) == 0);
  status(TIOCPKT_FLUSHREAD);
  data("", 0); // header only, does not consume payload
  data("a", 1);
  data("b\r\n", 3);
  CHECK(tcflush(slave, TCOFLUSH) == 0);
  status(TIOCPKT_FLUSHWRITE);
  CHECK(tcflush(slave, TCIOFLUSH) == 0);
  status(TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE);
  CHECK(tcflush(master, TCIOFLUSH) == 0);
  ready(0);

  CHECK(tcflow(slave, TCOOFF) == 0);
  status(TIOCPKT_STOP);
  struct pollfd p = {.fd = slave, .events = POLLOUT};
  CHECK(poll(&p, 1, 0) == 0);
  CHECK(write(slave, "x", 1) == -1 && errno == EAGAIN);
  CHECK(tcflow(slave, TCOON) == 0);
  status(TIOCPKT_START);
  CHECK(poll(&p, 1, 1000) == 1 && (p.revents & POLLOUT));
  CHECK(tcflow(slave, TCIOFF) == 0);
  data("\023", 1);
  CHECK(tcflow(slave, TCION) == 0);
  data("\021", 1);
  CHECK(write(master, "\023", 1) == 1);
  status(TIOCPKT_STOP);
  CHECK(write(master, "\021", 1) == 1);
  status(TIOCPKT_START);
  CHECK(tcflow(slave, TCOOFF) == 0 && tcflow(slave, TCOON) == 0);
  CHECK(tcflush(slave, TCIFLUSH) == 0);
  status(TIOCPKT_START | TIOCPKT_FLUSHREAD);

  t.c_iflag |= IXANY;
  CHECK(tcsetattr(slave, TCSANOW, &t) == 0);
  CHECK(write(master, "\023", 1) == 1);
  status(TIOCPKT_STOP);
  CHECK(write(master, "q", 1) == 1);
  status(TIOCPKT_START);
  CHECK(write(master, "\003", 1) == 1);
  status(TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE);
  CHECK(write(master, "\n", 1) == 1);
  p.events = POLLIN;
  CHECK(poll(&p, 1, 1000) == 1);
  CHECK(read(slave, buf, sizeof buf) == 1 && buf[0] == '\n');

  t.c_iflag &= ~(IXON | IXANY);
  CHECK(tcsetattr(slave, TCSANOW, &t) == 0);
  status(TIOCPKT_NOSTOP);
  t.c_iflag |= IXON;
  CHECK(tcsetattr(master, TCSAFLUSH, &t) == 0);
  status(TIOCPKT_DOSTOP | TIOCPKT_FLUSHREAD);
  t.c_cc[VSTOP] = 's';
  CHECK(tcsetattr(slave, TCSANOW, &t) == 0);
  status(TIOCPKT_NOSTOP);
  t.c_cc[VSTOP] = 19;
  t.c_lflag |= EXTPROC;
  CHECK(tcsetattr(slave, TCSANOW, &t) == 0);
  status(TIOCPKT_DOSTOP | TIOCPKT_IOCTL);
  t.c_lflag &= ~EXTPROC;
  CHECK(tcsetattr(slave, TCSANOW, &t) == 0);
  status(TIOCPKT_IOCTL);

  CHECK(tcflush(slave, TCIOFLUSH) == 0);
  CHECK(ioctl(master, TIOCPKT, &off) == 0);
  CHECK(ioctl(master, TIOCGPKT, &mode) == 0 && mode == 0);
  CHECK(write(slave, "raw", 3) == 3);
  ready(POLLIN | POLLRDNORM);
  CHECK(read(master, buf, sizeof buf) == 3 && !memcmp(buf, "raw", 3));
  CHECK(ioctl(master, TIOCPKT, &on) == 0);
  ready(0);
  // Only the new session in the child acquires our private slave.
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    CHECK(setsid() >= 0);
    CHECK(ioctl(slave, TIOCSCTTY, 0) == 0);
    CHECK(tcgetpgrp(slave) == getpgrp());
    _exit(0);
  }
  int result;
  CHECK(waitpid(child, &result, 0) == child && WIFEXITED(result) &&
        !WEXITSTATUS(result));
  puts("TIOCSCTTY and TIOCGPGRP OK");
  CHECK(close(slave) == 0);
  ready(POLLHUP);
  CHECK(read(master, buf, sizeof buf) == -1 && errno == EIO);
  CHECK(close(master) == 0);
  puts("pty_packet: PASS");
  return 0;
}

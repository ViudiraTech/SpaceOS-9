// Static Linux PID 1 for the disposable ext4/NTFS QEMU test.
#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      perror(#x);                                                              \
      goto done;                                                               \
    }                                                                          \
  } while (0)
#include <linux/userfaultfd.h>
#include <pthread.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
static char *region;
static void *worker(void *p) {
  int fd = *(int *)p;
  for (int i = 0; i < 2; i++) {
    struct uffd_msg m;
    if (read(fd, &m, sizeof m) != sizeof m || m.event != UFFD_EVENT_PAGEFAULT ||
        m.arg.pagefault.address != (unsigned long)(region + 4096 * i))
      _exit(3);
    if (i == 0) {
      static char data[4096] __attribute__((aligned(4096))) = {42};
      struct uffdio_copy copy = {.dst = (unsigned long)region,
                                 .src = (unsigned long)data,
                                 .len = 4096};
      if (ioctl(fd, UFFDIO_COPY, &copy) || copy.copy != 4096)
        _exit(4);
    } else {
      struct uffdio_zeropage z = {
          .range = {(unsigned long)region + 4096, 4096}};
      if (ioctl(fd, UFFDIO_ZEROPAGE, &z) || z.zeropage != 4096)
        _exit(5);
    }
  }
  return NULL;
}
static void uff_test(void) {
  int fd = syscall(SYS_userfaultfd, UFFD_USER_MODE_ONLY | O_CLOEXEC);
  if (fd < 0) {
    perror("userfaultfd");
    return;
  }
  struct uffdio_api api = {.api = UFFD_API};
  if (ioctl(fd, UFFDIO_API, &api)) {
    perror("api");
    return;
  }
  region = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
                -1, 0);
  struct uffdio_register reg = {.range = {(unsigned long)region, 8192},
                                .mode = UFFDIO_REGISTER_MODE_MISSING};
  if (ioctl(fd, UFFDIO_REGISTER, &reg)) {
    perror("register");
    return;
  }
  pthread_t t;
  if (pthread_create(&t, NULL, worker, &fd))
    return;
  if (*(volatile char *)region != 42 || *(volatile char *)(region + 4096) != 0)
    return;
  pthread_join(t, NULL);
  if (ioctl(fd, UFFDIO_UNREGISTER, &reg.range))
    return;
  close(fd);
  munmap(region, 8192);
  puts("UFFD_PASS");
}

#include <errno.h>
#include <linux/landlock.h>
#include <linux/mempolicy.h>
#include <sys/prctl.h>
static void landlock_test(void) {
  pid_t pid = fork();
  int status;
  if (pid < 0) {
    perror("fork");
    return;
  }
  if (!pid) {
    int dir = open("/bin", O_PATH | O_DIRECTORY);
    struct landlock_ruleset_attr attr = {.handled_access_fs =
                                             LANDLOCK_ACCESS_FS_READ_FILE};
    int fd = syscall(SYS_landlock_create_ruleset, &attr, 8, 0);
    if (fd < 0) {
      perror("create_ruleset");
      _exit(1);
    }
    struct landlock_path_beneath_attr path = {
        .allowed_access = LANDLOCK_ACCESS_FS_READ_FILE, .parent_fd = dir};
    if (syscall(SYS_landlock_add_rule, fd, LANDLOCK_RULE_PATH_BENEATH, &path,
                0) < 0) {
      perror("add_rule");
      _exit(2);
    }
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
        syscall(SYS_landlock_restrict_self, fd, 0)) {
      perror("restrict");
      _exit(3);
    }
    close(fd);
    close(dir);
    if (open("/bin/ntfs-3g", O_RDONLY) < 0)
      _exit(4);
    if (open("/test.img", O_RDONLY) >= 0 || errno != EACCES)
      _exit(5);
    pid_t child = fork();
    if (!child)
      _exit(open("/init", O_RDONLY) < 0 && errno == EACCES ? 0 : 6);
    if (child < 0 || waitpid(child, &status, 0) != child || status)
      _exit(7);
    _exit(0);
  }
  if (waitpid(pid, &status, 0) == pid && !status)
    puts("LANDLOCK_PASS");
  else
    printf("LANDLOCK_FAIL %d\n", status);
}

static void wait_usage_test(void) {
  int gate[2], status = -1;
  struct rusage before, peek, actual, after;
  siginfo_t info = {.si_signo = -1};
  CHECK(getrusage(RUSAGE_CHILDREN, &before) == 0);
  CHECK(pipe(gate) == 0);
  pid_t pid = fork();
  if (!pid) {
    char byte;
    close(gate[1]);
    _exit(read(gate[0], &byte, 1) == 0 ? 37 : 1);
  }
  CHECK(pid > 0);
  close(gate[0]);
  peek.ru_maxrss = -1;
  long rc = syscall(SYS_waitid, P_PID, pid, &info, WEXITED | WNOHANG, &peek);
  close(gate[1]);
  CHECK(!rc && !info.si_signo && !info.si_pid && peek.ru_maxrss == -1);
  CHECK(!syscall(SYS_waitid, P_PID, pid, &info, WEXITED | WNOWAIT, &peek));
  CHECK(info.si_pid == pid && info.si_code == CLD_EXITED && info.si_status == 37);
  CHECK(peek.ru_maxrss > 0 && peek.ru_nvcsw > 0);
  CHECK(!syscall(SYS_waitid, P_PID, pid, NULL, WEXITED | WNOWAIT, &actual));
  CHECK(!memcmp(&peek, &actual, sizeof peek));
  CHECK(!getrusage(RUSAGE_CHILDREN, &after));
  CHECK(after.ru_nvcsw == before.ru_nvcsw);
  CHECK(wait4(pid, &status, 0, &actual) == pid);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 37);
  CHECK(!memcmp(&peek, &actual, sizeof peek));
  CHECK(!getrusage(RUSAGE_CHILDREN, &after));
  CHECK(after.ru_nvcsw == before.ru_nvcsw + actual.ru_nvcsw);
  CHECK(after.ru_maxrss >= actual.ru_maxrss);
  puts("WAIT_USAGE_PASS");
done:
  return;
}

static void memory_test(void) {
  char *p = mmap(NULL, 8192, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(p != MAP_FAILED);
  int mode = -1;
  unsigned long nodes[3] = {~0UL, ~0UL, ~0UL};
  unsigned char resident;
  CHECK(syscall(SYS_get_mempolicy, &mode, nodes, 65UL, NULL, 0UL) == 0);
  CHECK(mode == MPOL_DEFAULT && !nodes[0] && nodes[1] == ~0UL);
  CHECK(syscall(SYS_get_mempolicy, NULL, nodes, 66UL, p, MPOL_F_MEMS_ALLOWED) == 0);
  CHECK(nodes[0] == 1 && !nodes[1] && nodes[2] == ~0UL);
  CHECK(syscall(SYS_get_mempolicy, NULL, nodes, 1UL, NULL, 0UL) == 0);
  CHECK(nodes[0] == 1);
  CHECK(syscall(SYS_get_mempolicy, NULL, nodes, 0UL, NULL, 0UL) == -1 &&
        errno == EINVAL);
  CHECK(syscall(SYS_get_mempolicy, NULL, nodes, 32770UL, NULL, 0UL) == -1 &&
        errno == EINVAL);
  CHECK(syscall(SYS_get_mempolicy, NULL, NULL, 0UL, NULL, MPOL_F_NODE) == -1 &&
        errno == EINVAL);
  CHECK(syscall(SYS_get_mempolicy, NULL, NULL, 0UL, p, 0UL) == -1 && errno == EINVAL);
  CHECK(syscall(SYS_get_mempolicy, NULL, NULL, 0UL, p,
                MPOL_F_MEMS_ALLOWED | MPOL_F_ADDR) == -1 && errno == EINVAL);
  CHECK(syscall(SYS_get_mempolicy, (void *)-1, NULL, 0UL, NULL, 0UL) == -1 &&
        errno == EFAULT);
  CHECK(mprotect(p, 4096, PROT_NONE) == 0);
  CHECK(syscall(SYS_get_mempolicy, &mode, NULL, 0UL, p + 1, MPOL_F_ADDR) == 0 &&
        mode == MPOL_DEFAULT);
  CHECK(syscall(SYS_get_mempolicy, &mode, NULL, 0UL, p,
                MPOL_F_ADDR | MPOL_F_NODE) == -1 && errno == EFAULT);
  CHECK(mprotect(p, 4096, PROT_READ | PROT_WRITE) == 0);
  CHECK(mincore(p, 4096, &resident) == 0 && !resident);
  mode = -1;
  CHECK(syscall(SYS_get_mempolicy, &mode, NULL, 0UL, p + 1,
                MPOL_F_ADDR | MPOL_F_NODE) == 0 && mode == 0);
  CHECK(mincore(p, 4096, &resident) == 0 && resident == 1);
  p[0] = 3;
  p[4096] = 4;
  CHECK(mlock(p, 4096) == 0);
  CHECK(msync(p, 4096, MS_INVALIDATE) == -1 && errno == EBUSY);
  CHECK(madvise(p, 4096, MADV_DONTNEED) == -1 && errno == EINVAL);
  CHECK(munlock(p, 4096) == 0);
  CHECK(madvise(p, 4096, MADV_DONTFORK) == 0);
  CHECK(madvise(p + 4096, 4096, MADV_WIPEONFORK) == 0);
  pid_t child = fork();
  if (!child) {
    unsigned char resident;
    _exit(mincore(p, 4096, &resident) < 0 && errno == ENOMEM && !p[4096] ? 0
                                                                         : 1);
  }
  int status;
  CHECK(child > 0 && waitpid(child, &status, 0) == child && status == 0);
  CHECK(p[0] == 3 && p[4096] == 4);
  CHECK(munmap(p, 8192) == 0);
  CHECK(syscall(SYS_membarrier, 16, 0, 0) == 0);
  CHECK(syscall(SYS_membarrier, 8, 0, 0) == 0);
  CHECK(syscall(SYS_membarrier, 1, 0, 0) == 0);
  puts("MEMORY_PASS");
done:
  return;
}
#include <linux/netlink.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sched.h>
static void options_test(void) {
  int fd = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(fd >= 0);
  int v = 1500, out = 0;
  socklen_t len = sizeof(out);
  CHECK(setsockopt(fd, IPPROTO_TCP, TCP_USER_TIMEOUT, &v, sizeof v) == 0);
  CHECK(getsockopt(fd, IPPROTO_TCP, TCP_USER_TIMEOUT, &out, &len) == 0 &&
        out == v);
  v = 3;
  CHECK(setsockopt(fd, IPPROTO_TCP, TCP_SYNCNT, &v, sizeof v) == 0);
  CHECK(getsockopt(fd, IPPROTO_TCP, TCP_SYNCNT, &out, &len) == 0 && out == v);
  close(fd);
  fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
  CHECK(fd >= 0);
  v = 1;
  CHECK(setsockopt(fd, SOL_SOCKET, SO_TIMESTAMPNS, &v, sizeof v) == 0);
  CHECK(getsockopt(fd, SOL_SOCKET, SO_TIMESTAMPNS, &out, &len) == 0 &&
        out == v);
  close(fd);
  struct sched_param param = {0};
  CHECK(sched_setscheduler(0, SCHED_BATCH, &param) == 0);
  CHECK(sched_getscheduler(0) == SCHED_BATCH);
  CHECK(sched_setscheduler(0, SCHED_OTHER, &param) == 0);
  puts("OPTIONS_PASS");
done:
  return;
}
#include <linux/futex.h>
#include <stdint.h>

static int exec_test(const char *image) {
  int fd = open(image, O_PATH | O_CLOEXEC);
  if (fd < 0)
    return 1;
  pid_t child = fork();
  if (!child) {
    char *args[5002] = {"large-exec"};
    char *env[] = {"CHECK_ENV=correct", "RAW_ENV=\xff", NULL};
    char *large = malloc(131073);
    if (!large)
      _exit(2);
    memset(large, 'x', 131072);
    large[131072] = 0;
    args[1] = large;
    if (execve(image, args, env) != -1 || errno != E2BIG)
      _exit(3);
    large[131071] = 0;
    for (int i = 2; i <= 5000; i++)
      args[i] = "0123456789012345678901234567890123456789";
    args[2] = "\xff";
    if (execveat(fd, "", args, env, AT_EMPTY_PATH) < 0)
      _exit(4);
  }
  close(fd);
  int status;
  return child < 0 || waitpid(child, &status, 0) != child ||
         !WIFEXITED(status) || WEXITSTATUS(status);
}

static int waitv_test(void) {
  unsigned words[] = {0, 1};
  struct futex_waitv entries[2] = {
      {.uaddr = (uintptr_t)&words[0], .flags = FUTEX_32 | FUTEX_PRIVATE_FLAG},
      {.uaddr = (uintptr_t)&words[1], .flags = FUTEX_32 | FUTEX_PRIVATE_FLAG}};
  if (syscall(SYS_futex_waitv, entries, 2, 0, NULL, CLOCK_MONOTONIC) != -1 ||
      errno != EAGAIN)
    return 1;
  entries[1].val = 1;
  struct timespec past = {0};
  if (syscall(SYS_futex_waitv, entries, 2, 0, &past, CLOCK_MONOTONIC) != -1 ||
      errno != ETIMEDOUT)
    return 1;
  for (int i = 0; i < 2; i++)
    if (syscall(SYS_futex, &words[i], FUTEX_WAKE_PRIVATE, 1) != 0)
      return 1;
  return 0;
}

#include <sys/msg.h>
#include <sys/sem.h>
#include <sys/rseq.h>
#include <sched.h>

static int ipc_test(void) {
  int failed = 1;
  int queue = msgget(IPC_PRIVATE, 0600);
  int set = semget(IPC_PRIVATE, 2, 0600);
  struct { long type; char text[4]; } msg = {5, "abc"};
  struct msqid_ds info;
  struct semid_ds sem_info;
  CHECK(queue >= 0 && set >= 0);
  CHECK(msgsnd(queue, &msg, 4, 0) == 0);
  msg.type = 2;
  CHECK(msgsnd(queue, &msg, 4, 0) == 0);
  CHECK(msgrcv(queue, &msg, 1, -5, IPC_NOWAIT) == -1 && errno == E2BIG);
  CHECK(msgrcv(queue, &msg, 4, -5, IPC_NOWAIT) == 4 && msg.type == 2);
  CHECK(msgctl(queue, IPC_STAT, &info) == 0 && info.msg_qnum == 1);
  CHECK(msgrcv(queue, &msg, 4, 0, IPC_NOWAIT) == 4 && msg.type == 5);
  CHECK(semctl(set, 0, IPC_STAT, &sem_info) == 0 && sem_info.sem_nsems == 2);
  struct sembuf ops[] = {{0, 1, 0}, {1, -1, IPC_NOWAIT}};
  CHECK(semop(set, ops, 2) == -1 && errno == EAGAIN);
  CHECK(semctl(set, 0, GETVAL) == 0);
  ops[1].sem_flg = 0;
  struct timespec timeout = {0, 1000000};
  CHECK(semtimedop(set, ops, 2, &timeout) == -1 && errno == EAGAIN);
  int child = fork();
  if (!child) {
    struct sembuf change = {0, 2, SEM_UNDO};
    _exit(semop(set, &change, 1) || semctl(set, 0, GETVAL) != 2);
  }
  int status;
  CHECK(child > 0 && waitpid(child, &status, 0) == child && status == 0);
  CHECK(semctl(set, 0, GETVAL) == 0);
  failed = 0;
done:
  if (queue >= 0) msgctl(queue, IPC_RMID, NULL);
  if (set >= 0) semctl(set, 0, IPC_RMID);
  return failed;
}

static int rseq_test(void) {
  if (!__rseq_size)
    return 1;
  struct rseq *area = (struct rseq *)((char *)__builtin_thread_pointer() + __rseq_offset);
  if (syscall(SYS_rseq, area, 32, 0, RSEQ_SIG) != -1 || errno != EBUSY)
    return 1;
  for (int i = 0; i < 32; i++) {
    sched_yield();
    unsigned cpu;
    if (syscall(SYS_getcpu, &cpu, NULL, NULL))
      return 1;
    if (cpu == area->cpu_id && cpu == area->cpu_id_start)
      return 0;
  }
  return 1;
}

#include <sys/fanotify.h>
#include <sys/ptrace.h>
#include <signal.h>

static int trace_test(void) {
  int failed = 1, status;
  pid_t child = fork();
  if (child < 0)
    return 1;
  if (!child) {
    if (ptrace(PTRACE_TRACEME, 0, NULL, NULL))
      _exit(1);
    raise(SIGSTOP);
    syscall(SYS_getpid);
    _exit(0);
  }
  CHECK(waitpid(child, &status, 0) == child && WIFSTOPPED(status) &&
        WSTOPSIG(status) == SIGSTOP);
  CHECK(ptrace(PTRACE_SETOPTIONS, child, NULL, PTRACE_O_TRACESYSGOOD) == 0);
  for (int op = 1; op <= 2; op++) {
    CHECK(ptrace(PTRACE_SYSCALL, child, NULL, NULL) == 0);
    CHECK(waitpid(child, &status, 0) == child && WIFSTOPPED(status) &&
          WSTOPSIG(status) == (SIGTRAP | 128));
    struct __ptrace_syscall_info info = {0};
    CHECK(ptrace(PTRACE_GET_SYSCALL_INFO, child, sizeof(info), &info) > 0);
    CHECK(info.op == op && info.instruction_pointer && info.stack_pointer);
    CHECK(op == 1 ? info.entry.nr == SYS_getpid : info.exit.rval == child);
  }
  CHECK(ptrace(PTRACE_DETACH, child, NULL, NULL) == 0);
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  failed = 0;
done:
  if (failed) {
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
  }
  return failed;
}

static int fan_test(void) {
  int failed = 1, fd = -1;
  int listener = fanotify_init(FAN_CLASS_NOTIF | FAN_NONBLOCK | FAN_CLOEXEC,
                               O_RDONLY | O_CLOEXEC);
  CHECK(listener >= 0);
  CHECK(fanotify_mark(listener, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, "/init") == 0);
  fd = open("/init", O_RDONLY);
  CHECK(fd >= 0);
  struct fanotify_event_metadata event;
  CHECK(read(listener, &event, sizeof(event)) == sizeof(event));
  CHECK(event.vers == FANOTIFY_METADATA_VERSION && event.pid == getpid() &&
        event.mask == FAN_OPEN && event.fd >= 0);
  char magic[4];
  CHECK(read(event.fd, magic, 4) == 4 && !memcmp(magic, "\177ELF", 4));
  close(event.fd);
  CHECK(read(listener, &event, sizeof(event)) == -1 && errno == EAGAIN);
  CHECK(fanotify_mark(listener, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL) == 0);
  failed = 0;
done:
  if (fd >= 0) close(fd);
  if (listener >= 0) close(listener);
  return failed;
}

int main(int argc, char **argv) {
  if (!strcmp(argv[0], "large-exec"))
    return argc != 5001 || strlen(argv[1]) != 131071 ||
           strcmp(argv[5000], "0123456789012345678901234567890123456789") ||
           !getenv("CHECK_ENV") || strcmp(getenv("CHECK_ENV"), "correct") ||
           strcmp(argv[2], "\xff") || !getenv("RAW_ENV") ||
           strcmp(getenv("RAW_ENV"), "\xff");
  if (argc == 2 && !strcmp(argv[1], "--check-exec"))
    return exec_test(argv[0]);
  if (argc == 2 && !strcmp(argv[1], "--check-waitv"))
    return waitv_test();
  if (argc == 2 && !strcmp(argv[1], "--check-ipc"))
    return ipc_test();
  if (argc == 2 && !strcmp(argv[1], "--check-rseq"))
    return rseq_test();
  if (argc == 2 && !strcmp(argv[1], "--check-trace"))
    return trace_test();
  if (getpid() != 1)
    return 1;
  int tty = open("/dev/ttyS0", O_RDWR);
  dup2(tty, 1);
  dup2(tty, 2);
  setbuf(stdout, NULL);
  mount("proc", "/proc", "proc", 0, NULL);
  puts(exec_test("/init") ? "EXEC_FAIL" : "EXEC_PASS");
  puts(waitv_test() ? "WAITV_FAIL" : "WAITV_PASS");
  puts(ipc_test() ? "SYSV_FAIL" : "SYSV_PASS");
  puts(rseq_test() ? "RSEQ_FAIL" : "RSEQ_PASS");
  puts(fan_test() ? "FAN_FAIL" : "FAN_PASS");
  puts(trace_test() ? "TRACE_FAIL" : "TRACE_PASS");
  puts("NTFS_START");
  int pid = fork();
  if (!pid) {
    execl("/bin/ntfs-3g", "ntfs-3g", "/test.img", "/mnt", "-o",
          "no_detach,debug", NULL);
    perror("exec");
    _exit(1);
  }
  for (int attempt = 0; attempt < 100; attempt++) {
    FILE *mounts = fopen("/proc/mounts", "r");
    char entry[512];
    int mounted = 0;
    if (mounts) {
      while (fgets(entry, sizeof entry, mounts))
        if (strstr(entry, " /mnt fuse"))
          mounted = 1;
      fclose(mounts);
    }
    if (mounted)
      break;
    usleep(100000);
  }
  int st;
  if (waitpid(pid, &st, WNOHANG) == pid) {
    printf("daemon exit %d\n", st);
    goto done;
  }
  FILE *fp = fopen("/proc/mounts", "r");
  CHECK(fp);
  char line[512];
  int found = 0;
  while (fgets(line, sizeof line, fp)) {
    puts(line);
    if (strstr(line, " /mnt fuse"))
      found = 1;
  }
  CHECK(found);
  static char a[65536], b[65536];
  for (int i = 0; i < sizeof a; i++)
    a[i] = i * 31;
  int f = open("/mnt/probe", O_RDWR | O_CREAT, 0644);
  CHECK(f >= 0);
  CHECK(write(f, a, sizeof a) == sizeof a);
  CHECK(fsync(f) == 0);
  CHECK(close(f) == 0);
  CHECK(rename("/mnt/probe", "/mnt/renamed") == 0);
  f = open("/mnt/renamed", O_RDONLY);
  CHECK(f >= 0);
  CHECK(read(f, b, sizeof b) == sizeof b);
  CHECK(!memcmp(a, b, sizeof a));
  close(f);
  DIR *d = opendir("/mnt");
  CHECK(d);
  struct dirent *de;
  found = 0;
  while ((de = readdir(d)))
    if (!strcmp(de->d_name, "renamed"))
      found = 1;
  closedir(d);
  CHECK(found);
  CHECK(unlink("/mnt/renamed") == 0);
  CHECK(umount("/mnt") == 0);
  puts("NTFS_PASS");
done:
  uff_test();
  landlock_test();
  wait_usage_test();
  memory_test();
  options_test();
  sync();
  reboot(RB_POWER_OFF);
  for (;;)
    pause();
}

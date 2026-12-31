// Destructive: disposable x86-64 guest, ext4 / with internal quotas only.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/dqblk_xfs.h>
#include <linux/magic.h>
#include <linux/quota.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <unistd.h>

_Static_assert(SYS_quotactl == 179 && SYS_quotactl_fd == 443, "x86-64 ABI");
_Static_assert(sizeof(struct if_dqblk) == 72 && sizeof(struct if_nextdqblk) == 72 &&
               sizeof(struct if_dqinfo) == 24, "quota UAPI");

static const char device[] = "/dev/nvme0n1";
static const char dir[] = "/.quota-test";
static const char file[] = "/.quota-test/data";
static const char extra[] = "/.quota-test/extra";
enum { UID = 410001, GID = 420001, MOVE = 10, SIZE = 4096 };
static int rootfd;

#define CHECK(expr) do {                                                       \
  errno = 0;                                                                   \
  if (!(expr)) {                                                               \
    int e = errno;                                                             \
    dprintf(2, "quotactl FAIL line %d: %s errno=%d (%s)\n",                   \
            __LINE__, #expr, e, strerror(e));                                  \
    _exit(1);                                                                  \
  }                                                                            \
} while (0)
#define ERROR(call, code) CHECK((call) == -1 && errno == (code))

static long devq(unsigned op, int type, unsigned id, void *arg) {
  return syscall(179, QCMD(op, type), device, id, arg);
}

static long fdq(unsigned op, int type, unsigned id, void *arg) {
  return syscall(443, rootfd, QCMD(op, type), id, arg);
}

static void errors(void) {
  struct if_dqinfo bad = {.dqi_valid = IIF_ALL + 1};
  struct if_dqblk q;
  ERROR(syscall(443, -1, QCMD((unsigned)Q_SYNC, 0), 0, NULL), EBADF);
  ERROR(syscall(179, QCMD((unsigned)Q_GETINFO, 0), NULL, 0, &bad), ENODEV);
  ERROR(devq(Q_SYNC, MAXQUOTAS, 0, NULL), EINVAL);
  ERROR(fdq(Q_SYNC, MAXQUOTAS, 0, NULL), EINVAL);
  ERROR(devq(0x8000ff, USRQUOTA, 0, NULL), EINVAL);
  ERROR(fdq(Q_GETFMT, USRQUOTA, 0, NULL), EFAULT);
  ERROR(devq(Q_GETQUOTA, USRQUOTA, UID, NULL), EFAULT);
  ERROR(fdq(Q_SETQUOTA, GRPQUOTA, GID, NULL), EFAULT);
  ERROR(devq(Q_SETINFO, USRQUOTA, 0, &bad), EINVAL);
  ERROR(fdq(Q_GETQUOTA, USRQUOTA, -1U, &q), EINVAL);
}

static void state(unsigned enforced) {
  struct fs_quota_statv s = {.qs_version = FS_QSTATV_VERSION1};
  unsigned acct = FS_QUOTA_UDQ_ACCT | FS_QUOTA_GDQ_ACCT;
  unsigned limits = FS_QUOTA_UDQ_ENFD | FS_QUOTA_GDQ_ENFD;
  CHECK(fdq(Q_XGETQSTATV, USRQUOTA, 0, &s) == 0);
  CHECK((s.qs_flags & (acct | limits)) == (acct | enforced));
}

static void info(int type) {
  unsigned fmt = 0;
  struct if_dqinfo old = {0}, got = {0};
  CHECK(devq(Q_GETFMT, type, 0, &fmt) == 0);
  CHECK(fmt == QFMT_VFS_V1);
  CHECK(fdq(Q_GETINFO, type, 0, &old) == 0);
  CHECK(old.dqi_valid == IIF_ALL && (old.dqi_flags & DQF_SYS_FILE));
  struct if_dqinfo change = {.dqi_valid = IIF_BGRACE,
                             .dqi_bgrace = old.dqi_bgrace == 12345 ? 12346 : 12345,
                             .dqi_igrace = old.dqi_igrace + 1};
  CHECK(devq(Q_SETINFO, type, 0, &change) == 0);
  CHECK(devq(Q_GETINFO, type, 0, &got) == 0);
  CHECK(got.dqi_bgrace == change.dqi_bgrace && got.dqi_igrace == old.dqi_igrace);
  old.dqi_valid = IIF_BGRACE;
  CHECK(fdq(Q_SETINFO, type, 0, &old) == 0);
  CHECK(fdq(Q_GETINFO, type, 0, &got) == 0);
  CHECK(got.dqi_bgrace == old.dqi_bgrace);
}

static struct if_dqblk get(int type, unsigned id) {
  struct if_dqblk q = {0};
  CHECK(devq(Q_GETQUOTA, type, id, &q) == 0);
  CHECK(q.dqb_valid == QIF_ALL);
  return q;
}

static void usage(unsigned offset, unsigned inodes, unsigned bytes) {
  for (int t = USRQUOTA; t <= GRPQUOTA; ++t) {
    struct if_dqblk q = get(t, (t == USRQUOTA ? UID : GID) + offset);
    CHECK(q.dqb_curinodes == inodes && q.dqb_curspace == bytes);
  }
}

static void unlimited(int type, unsigned id) {
  struct if_dqblk q = get(type, id);
  CHECK(!q.dqb_bhardlimit && !q.dqb_bsoftlimit && !q.dqb_ihardlimit && !q.dqb_isoftlimit);
}

static void limits(int type, unsigned id) {
  // Block limits use KiB; curspace uses bytes. Ignore unselected fields.
  struct if_dqblk q = {.dqb_valid = QIF_BLIMITS, .dqb_bhardlimit = SIZE / QIF_DQBLKSIZE,
                       .dqb_bsoftlimit = 3, .dqb_ihardlimit = 99};
  CHECK(fdq(Q_SETQUOTA, type, id, &q) == 0);
  q = get(type, id);
  CHECK(q.dqb_bhardlimit == 4 && q.dqb_bsoftlimit == 3 && !q.dqb_ihardlimit);
  q.dqb_valid = QIF_ILIMITS;
  q.dqb_bhardlimit = 99;
  q.dqb_ihardlimit = q.dqb_isoftlimit = 1;
  CHECK(devq(Q_SETQUOTA, type, id, &q) == 0);
  CHECK(fdq(Q_GETQUOTA, type, id, &q) == 0);
  CHECK(q.dqb_valid == QIF_ALL && q.dqb_bhardlimit == 4 && q.dqb_bsoftlimit == 3);
  CHECK(q.dqb_ihardlimit == 1 && q.dqb_isoftlimit == 1);
  CHECK(devq(Q_SYNC, type, 0, NULL) == 0);
  struct if_nextdqblk n = {0};
  CHECK(fdq(Q_GETNEXTQUOTA, type, id - 1, &n) == 0);
  CHECK(n.dqb_id == id && n.dqb_valid == QIF_ALL && n.dqb_bhardlimit == 4);
  n.dqb_id = 0;
  CHECK(devq(Q_GETNEXTQUOTA, type, id, &n) == 0);
  CHECK(n.dqb_id == id && n.dqb_ihardlimit == 1);
  ERROR(fdq(Q_GETNEXTQUOTA, type, -2U, &n), ENOENT);
}

static void unprivileged(int type, unsigned id) {
  struct if_dqblk q = {0};
  struct if_nextdqblk n;
  CHECK(setgroups(0, NULL) == 0);
  CHECK(setgid(GID) == 0 && setuid(UID) == 0);
  CHECK(geteuid() == UID && getegid() == GID);
  CHECK(fdq(Q_GETQUOTA, type, id, &q) == 0);
  ERROR(fdq(Q_GETQUOTA, type, id + MOVE, &q), EPERM);
  ERROR(fdq(Q_SETQUOTA, type, id, &q), EPERM);
  ERROR(fdq(Q_GETNEXTQUOTA, type, id, &n), EPERM);
  int fd = open(file, O_CREAT | O_EXCL | O_RDWR, 0600);
  CHECK(fd >= 0);
  ERROR(open(extra, O_CREAT | O_EXCL | O_WRONLY, 0600), EDQUOT);
  char data[SIZE] = {1};
  CHECK(write(fd, data, SIZE) == SIZE);
  CHECK(fsync(fd) == 0);
  ERROR(write(fd, data, SIZE), EDQUOT);
  CHECK(close(fd) == 0);
  _exit(0);
}

static void exercise(int type, unsigned id) {
  dprintf(1, "quotactl: type=%d id=%u\n", type, id);
  limits(type, id);
  // Enable only one class so either implementation must enforce independently.
  CHECK(fdq(Q_QUOTAON, type, 0, NULL) == 0);
  ERROR(devq(Q_QUOTAON, type, 0, NULL), EEXIST);
  state(type == USRQUOTA ? FS_QUOTA_UDQ_ENFD : FS_QUOTA_GDQ_ENFD);
  pid_t pid = fork();
  CHECK(pid >= 0);
  if (!pid)
    unprivileged(type, id);
  int status;
  CHECK(waitpid(pid, &status, 0) == pid);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
  usage(0, 1, SIZE);
  CHECK(chown(file, UID + MOVE, GID + MOVE) == 0);
  usage(0, 0, 0);
  usage(MOVE, 1, SIZE);
  CHECK(truncate(file, 0) == 0);
  usage(MOVE, 1, 0);
  CHECK(unlink(file) == 0);
  usage(MOVE, 0, 0);
  CHECK(devq(Q_QUOTAOFF, type, 0, NULL) == 0);
  ERROR(fdq(Q_QUOTAOFF, type, 0, NULL), EEXIST);
  state(0);
  struct if_dqblk clear = {.dqb_valid = QIF_LIMITS};
  CHECK(fdq(Q_SETQUOTA, type, id, &clear) == 0);
  CHECK(fdq(Q_SYNC, type, 0, NULL) == 0);
  unlimited(type, id);
}

int main(int argc, char **argv) {
  if (argc != 3 || strcmp(argv[1], "--disposable-guest") || strcmp(argv[2], device)) {
    dprintf(2, "Disposable guest only: %s --disposable-guest %s\n", argv[0], device);
    return 2;
  }
  CHECK(getuid() == 0 && geteuid() == 0);
  rootfd = open("/", O_RDONLY | O_DIRECTORY);
  CHECK(rootfd >= 0);
  struct stat root, dev;
  struct statfs fs;
  CHECK(fstat(rootfd, &root) == 0 && stat(device, &dev) == 0);
  CHECK(S_ISBLK(dev.st_mode) && dev.st_rdev == root.st_dev);
  CHECK(fstatfs(rootfd, &fs) == 0 && fs.f_type == EXT4_SUPER_MAGIC);
  state(0);
  errors();
  usage(0, 0, 0);
  usage(MOVE, 0, 0);
  for (int t = USRQUOTA; t <= GRPQUOTA; ++t) {
    unsigned id = t == USRQUOTA ? UID : GID;
    unlimited(t, id);
    unlimited(t, id + MOVE);
    info(t);
  }
  umask(0);
  CHECK(mkdir(dir, 01777) == 0);
  exercise(USRQUOTA, UID);
  exercise(GRPQUOTA, GID);
  CHECK(rmdir(dir) == 0);
  CHECK(syscall(179, QCMD((unsigned)Q_SYNC, USRQUOTA), NULL, 0, NULL) == 0);
  CHECK(close(rootfd) == 0);
  dprintf(1, "quotactl PASS: 179 443 user group info limits next sync errors EDQUOT transfer release\n");
  return 0;
}

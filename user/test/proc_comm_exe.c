// Verify /proc/self/comm writes, /proc/self/exe magic link resolution across
// execv("/proc/self/exe") and symlinks, and tmpfs default directory modes.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { \
    if (!(x)) { \
        fprintf(stderr, "proc_comm_exe: line %d (errno=%d %s): %s\n", \
                __LINE__, errno, strerror(errno), #x); \
        exit(1); \
    } \
} while (0)

static pthread_barrier_t b_ready, b_done;
static char sibling_comm[32];

static void read_file(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0);
    ssize_t n = read(fd, buf, cap - 1);
    CHECK(n >= 0);
    buf[n] = '\0';
    close(fd);
}

static void *worker(void *unused) {
    (void)unused;
    char p[64];
    snprintf(p, sizeof(p), "/proc/self/task/%d/comm", gettid());
    int fd = open(p, O_WRONLY);
    CHECK(fd >= 0);
    CHECK(write(fd, "sib-worker", 10) == 10);
    close(fd);
    pthread_barrier_wait(&b_ready);
    pthread_barrier_wait(&b_done);
    read_file(p, sibling_comm, sizeof(sibling_comm));
    return NULL;
}

static void check_exe_self(const char *expected) {
    char buf[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", buf, sizeof(buf) - 1);
    CHECK(n > 0);
    buf[n] = '\0';
    if (strcmp(buf, expected) != 0) {
        fprintf(stderr, "exe mismatch: got '%s', expected '%s'\n", buf, expected);
        exit(1);
    }
    struct stat a, b;
    CHECK(stat("/proc/self/exe", &a) == 0);
    CHECK(stat(expected, &b) == 0);
    CHECK(a.st_dev == b.st_dev && a.st_ino == b.st_ino);
}

int main(int argc, char **argv) {
    if (argc >= 3 && strcmp(argv[1], "--child-exe") == 0) {
        check_exe_self(argv[2]);
        if (argc == 4 && strcmp(argv[3], "again") == 0) {
            char *next[] = { "/proc/self/exe", "--child-exe", argv[2], NULL };
            execv("/proc/self/exe", next);
            CHECK(0);
        }
        puts("CHILD_EXE_OK");
        return 0;
    }

    struct stat st;
    CHECK(stat("/dev/shm", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK((st.st_mode & 07777) == 01777);
    CHECK(stat("/tmp", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK((st.st_mode & 07777) == 01777);

    // /proc/self/comm write semantics (Linux fs/proc/base.c: comm_write).
    int fd = open("/proc/self/comm", O_WRONLY);
    CHECK(fd >= 0);
    CHECK(write(fd, "code-oss", 8) == 8);
    close(fd);
    char buf[64];
    read_file("/proc/self/comm", buf, sizeof(buf));
    CHECK(strcmp(buf, "code-oss\n") == 0);

    // Overlong write truncates to 15 chars while returning the full count.
    fd = open("/proc/self/comm", O_WRONLY);
    CHECK(fd >= 0);
    const char *long_name = "0123456789abcdefXYZ";
    CHECK(write(fd, long_name, strlen(long_name)) == (ssize_t)strlen(long_name));
    close(fd);
    read_file("/proc/self/comm", buf, sizeof(buf));
    CHECK(strcmp(buf, "0123456789abcde\n") == 0);

    // Embedded NUL terminates the new comm name.
    fd = open("/proc/self/comm", O_WRONLY);
    CHECK(fd >= 0);
    CHECK(write(fd, "nul\0ignored", 11) == 11);
    close(fd);
    read_file("/proc/self/comm", buf, sizeof(buf));
    CHECK(strcmp(buf, "nul\n") == 0);

    // Writing a sibling thread's comm is allowed.
    CHECK(pthread_barrier_init(&b_ready, NULL, 2) == 0);
    CHECK(pthread_barrier_init(&b_done, NULL, 2) == 0);
    pthread_t th;
    CHECK(pthread_create(&th, NULL, worker, NULL) == 0);
    pthread_barrier_wait(&b_ready);
    read_file("/proc/self/comm", buf, sizeof(buf));
    CHECK(strcmp(buf, "nul\n") == 0);
    pthread_barrier_wait(&b_done);
    CHECK(pthread_join(th, NULL) == 0);
    CHECK(strcmp(sibling_comm, "sib-worker\n") == 0);

    // Writing another process's comm returns EINVAL.
    int pfd[2];
    CHECK(pipe(pfd) == 0);
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (pid == 0) {
        close(pfd[1]);
        char c;
        (void)read(pfd[0], &c, 1);
        _exit(0);
    }
    close(pfd[0]);
    char other_comm[64];
    snprintf(other_comm, sizeof(other_comm), "/proc/%d/comm", pid);
    fd = open(other_comm, O_WRONLY);
    CHECK(fd >= 0);
    errno = 0;
    CHECK(write(fd, "nope", 4) == -1 && errno == EINVAL);
    close(fd);
    CHECK(write(pfd[1], "x", 1) == 1);
    close(pfd[1]);
    int status = 0;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);

    // /proc/self/exe resolves to the real binary path across nested
    // execv("/proc/self/exe") and symlink execution.
    char self[PATH_MAX];
    ssize_t len = readlink("/proc/self/exe", self, sizeof(self) - 1);
    CHECK(len > 0);
    self[len] = '\0';
    CHECK(strcmp(self, "/proc/self/exe") != 0);

    pid = fork();
    CHECK(pid >= 0);
    if (pid == 0) {
        char *args[] = { "/proc/self/exe", "--child-exe", self, "again", NULL };
        execv("/proc/self/exe", args);
        _exit(127);
    }
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);

    char linkpath[] = "/tmp/proc_exe_link.XXXXXX";
    int tmp = mkstemp(linkpath);
    CHECK(tmp >= 0);
    close(tmp);
    CHECK(unlink(linkpath) == 0);
    CHECK(symlink(self, linkpath) == 0);
    pid = fork();
    CHECK(pid >= 0);
    if (pid == 0) {
        char *args[] = { linkpath, "--child-exe", self, NULL };
        execv(linkpath, args);
        _exit(127);
    }
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(unlink(linkpath) == 0);

    puts("PROC_COMM_EXE_PASS");
    return 0;
}

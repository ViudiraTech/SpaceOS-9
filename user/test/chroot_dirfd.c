// Verify Linux path_init() semantics after chroot: pre-opened dirfds/cwd
// outside the new root still resolve relative paths, absolute paths stay
// clamped to the chroot, and openat2 RESOLVE_IN_ROOT/BENEATH keep their bounds.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/openat2.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(x) do { \
    if (!(x)) { \
        fprintf(stderr, "chroot_dirfd: line %d (errno=%d %s): %s\n", \
                __LINE__, errno, strerror(errno), #x); \
        exit(1); \
    } \
} while (0)

static long sys_openat2(int dfd, const char *path, struct open_how *how) {
    return syscall(SYS_openat2, dfd, path, how, sizeof(*how));
}

int main(void) {
    char base[] = "/tmp/chroot_dirfd.XXXXXX";
    CHECK(mkdtemp(base) != NULL);

    char chr[256], chr_etc[256], chr_in[256], chr_sub[256], outdir[256], out_file[256];
    snprintf(chr, sizeof(chr), "%s/root", base);
    snprintf(chr_etc, sizeof(chr_etc), "%s/root/etc", base);
    snprintf(chr_in, sizeof(chr_in), "%s/root/etc/in", base);
    snprintf(chr_sub, sizeof(chr_sub), "%s/root/sub", base);
    snprintf(outdir, sizeof(outdir), "%s/outside", base);
    snprintf(out_file, sizeof(out_file), "%s/outside/hello", base);

    CHECK(mkdir(chr, 0755) == 0);
    CHECK(mkdir(chr_etc, 0755) == 0);
    CHECK(mkdir(chr_sub, 0755) == 0);
    CHECK(mkdir(outdir, 0755) == 0);

    int f = open(chr_in, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(f >= 0 && write(f, "in", 2) == 2 && close(f) == 0);
    f = open(out_file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(f >= 0 && write(f, "out", 3) == 3 && close(f) == 0);

    int proc_fd = open("/proc", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(proc_fd >= 0);
    int out_fd = open(outdir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(out_fd >= 0);
    int in_fd = open(chr_sub, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(in_fd >= 0);
    int real_root_fd = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(real_root_fd >= 0);

    // openat2 constraints before chroot.
    struct open_how how = { .flags = O_RDONLY, .resolve = RESOLVE_BENEATH };
    errno = 0;
    CHECK(sys_openat2(in_fd, "../etc/in", &how) == -1 && errno == EXDEV);
    errno = 0;
    CHECK(sys_openat2(in_fd, "/etc/in", &how) == -1 && errno == EXDEV);
    how.resolve = RESOLVE_IN_ROOT;
    long rfd = sys_openat2(in_fd, "/../.", &how);
    CHECK(rfd >= 0 && close((int)rfd) == 0);

    if (chroot(chr) != 0) {
        if (errno == EPERM) {
            puts("CHROOT_DIRFD_SKIP_EPERM");
            goto cleanup;
        }
        CHECK(0);
    }

    // Chromium sandbox/linux/services/proc_util.cc pattern:
    // openat(proc_fd, "self/fd/", O_DIRECTORY|O_RDONLY|O_CLOEXEC)
    int sfd = openat(proc_fd, "self/fd/", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    CHECK(sfd >= 0);
    close(sfd);

    // Relative lookup via pre-opened outside dirfd works.
    f = openat(out_fd, "hello", O_RDONLY);
    CHECK(f >= 0);
    char buf[16] = {0};
    CHECK(read(f, buf, sizeof(buf) - 1) == 3 && strcmp(buf, "out") == 0);
    close(f);

    // Absolute lookup still resolves inside chroot.
    f = open("/etc/in", O_RDONLY);
    CHECK(f >= 0);
    memset(buf, 0, sizeof(buf));
    CHECK(read(f, buf, sizeof(buf) - 1) == 2 && strcmp(buf, "in") == 0);
    close(f);

    errno = 0;
    CHECK(open("/outside/hello", O_RDONLY) == -1 && errno == ENOENT);

    // Pre-opened cwd outside chroot resolves relative paths.
    CHECK(fchdir(out_fd) == 0);
    f = open("hello", O_RDONLY);
    CHECK(f >= 0);
    close(f);

    // openat2 RESOLVE_BENEATH and RESOLVE_IN_ROOT keep their containment.
    how.resolve = RESOLVE_BENEATH;
    errno = 0;
    CHECK(sys_openat2(in_fd, "../etc/in", &how) == -1 && errno == EXDEV);
    errno = 0;
    CHECK(sys_openat2(out_fd, "../root/etc/in", &how) == -1 && errno == EXDEV);
    how.resolve = RESOLVE_IN_ROOT;
    f = (int)sys_openat2(out_fd, "/hello", &how);
    CHECK(f >= 0 && close(f) == 0);

    // Escape back via real root fd to clean up.
    CHECK(fchdir(real_root_fd) == 0);
    CHECK(chroot(".") == 0);
    puts("CHROOT_DIRFD_PASS");

cleanup:
    unlink(out_file);
    rmdir(outdir);
    unlink(chr_in);
    rmdir(chr_sub);
    rmdir(chr_etc);
    rmdir(chr);
    rmdir(base);
    close(real_root_fd);
    close(in_fd);
    close(out_fd);
    close(proc_fd);
    return 0;
}

// Compare procfs task-directory link counts with Linux as threads come and go.
#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "proc task nlink: line %d: %s\n", __LINE__, #x); exit(1); } } while (0)
static pthread_barrier_t ready, stop;

static void *worker(void *unused) {
    (void)unused;
    pthread_barrier_wait(&ready);
    pthread_barrier_wait(&stop);
    return NULL;
}

static void verify(int fd, unsigned threads) {
    struct stat st;
    CHECK(fstatat(fd, "task/", &st, 0) == 0 && S_ISDIR(st.st_mode));
    CHECK(st.st_nlink == 2 + threads);
    CHECK(stat("/proc/self/task", &st) == 0 && st.st_nlink == 2 + threads);
    DIR *dir = opendir("/proc/self/task");
    CHECK(dir);
    unsigned count = 0;
    for (struct dirent *e; (e = readdir(dir));)
        if (e->d_name[0] != '.') ++count;
    CHECK(closedir(dir) == 0 && count == threads);
}

int main(void) {
    int fd = open("/proc/self", O_PATH | O_DIRECTORY);
    CHECK(fd >= 0);
    verify(fd, 1);
    CHECK(pthread_barrier_init(&ready, NULL, 3) == 0);
    CHECK(pthread_barrier_init(&stop, NULL, 3) == 0);
    pthread_t a, b;
    CHECK(pthread_create(&a, NULL, worker, NULL) == 0);
    CHECK(pthread_create(&b, NULL, worker, NULL) == 0);
    pthread_barrier_wait(&ready);
    verify(fd, 3);
    pthread_barrier_wait(&stop);
    CHECK(pthread_join(a, NULL) == 0 && pthread_join(b, NULL) == 0);
    // pthread_join can return as clear_child_tid is observed, before the
    // exiting task has been removed from the kernel's thread list.
    for (unsigned i = 0; i < 100; ++i) {
        struct stat st;
        CHECK(fstatat(fd, "task/", &st, 0) == 0);
        if (st.st_nlink == 3) break;
        usleep(10000);
    }
    verify(fd, 1);
    close(fd);
    puts("PROC_TASK_NLINK_PASS");
    return 0;
}

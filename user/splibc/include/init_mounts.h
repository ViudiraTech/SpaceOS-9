/* Early mounts shared by SpaceOS native PID 1 programs. */
#pragma once
#include <splibc.h>

static int init_mounts(void) {
    if (getpid() != 1) return 0;
    const unsigned long nosuid = 2, nodev = 4, noexec = 8;
    const unsigned long flags = nosuid | nodev | noexec;
    struct stat root, dev;
    if (stat("/", &root) || stat("/dev", &dev)) return -1;
    if (root.st_dev == dev.st_dev &&
        mount("devtmpfs", "/dev", "devtmpfs", nosuid, NULL)) return -1;
    if (mount("proc", "/proc", "proc", flags, NULL) ||
        mount("sysfs", "/sys", "sysfs", flags, NULL)) return -1;
    if (mkdir("/dev/pts", 0755) && errno != EEXIST) return -1;
    if (mkdir("/dev/shm", 01777) && errno != EEXIST) return -1;
    if (mount("devpts", "/dev/pts", "devpts", nosuid | noexec, NULL)) return -1;
    return mount("tmpfs", "/dev/shm", "tmpfs", nosuid | nodev, "mode=1777");
}

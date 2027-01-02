# VFS and scheduling regression tests

Run `tools/vfs_latency_qemu.sh` from the repository root on x86-64 Linux.
It uses the normal ISO build dependencies, static glibc, gcc, e2fsprogs and
QEMU. The guest runs a dedicated PID 1 on a disposable ext4 image. Its sysctl
writes, resource limits and shutdown affect that guest only.

Use `EXTRA_CMDLINE=devtmpfs.mount=0 tools/vfs_latency_qemu.sh` to exercise
userspace creation of /dev. Pass a prebuilt ISO as the first argument to
skip the build and any QEMU options after it. The script checks the final
markers and all five measurement rows. The kernel command line must include
`root=/dev/nvme0n1 rootfstype=ext4 init=/init console=ttyS0` and the test
flags in the script. Individual flags can be used for manual runs.

* `test.propagation=1` checks a shared mount across CLONE_NEWNS, overmount
  restoration and propagation type changes.
* `test.resources=1` exercises commit accounting, private and shared mappings,
  resource limits, inotify quotas, threads-max and unprivileged NPROC.
* `test.pidwrap=1` tests allocation with pid_max set to 301. A zombie holds
  the only reusable PID until waitpid reaps it.
* `test.latency=1` records 400 absolute 5 ms deadlines per mode. Modes 0
  through 4 run idle, three CPU workers, one memory worker, one synchronous
  writer, and two CPU workers plus memory and I/O. WORK records count
  completed batches. Memory batches touch 4 MiB and release it. I/O batches
  write 64 KiB and fsync. CPU batches loop 20,000 times.

LAT reports lateness in microseconds. A miss is at least one period late.
runqueue_us sums ready-queue delays, including preemptions. wake_us sums
wake-to-dispatch intervals from /proc/self/sched. These overlap and should
not be added. Timer delivery, guest execution and host pauses can all
influence the remaining lateness. This probe does not count ALSA XRUNs.
For comparisons alternate baseline and candidate runs on the same idle
host. Keep the CPU count, accelerator, memory and build profile identical.

For a scheduler comparison, build once with `CONFIG_EEVDF_WAKE_REQUEST=n`
and once with `CONFIG_EEVDF_WAKE_REQUEST=y` in the environment. The default
is off. When enabled, the first request of a waking SCHED_NORMAL task with
no explicit runtime is capped at the PELT runnable fraction of a base slice,
with a floor of one quarter of the base slice. This is an experimental
SpaceOS policy. The existing EEVDF eligibility check still applies.

# SpaceOS-9 Linux ABI test payloads

This directory contains the minimal user-mode payloads used by the kernel
self-test:

| File | Purpose |
| --- | --- |
| `test_x86_64.S` / `test_x86_64.elf` | x86_64 Linux ABI test program |
| `test_aarch64.S` / `test_aarch64.elf` | AArch64 Linux ABI test program |
| `test_riscv64.S` / `test_riscv64.elf` | RISC-V 64 Linux ABI test program |

Each program writes a fixed greeting with the architecture's `write` syscall,
then exits with status 42 (`exit_group`/`exit`). It deliberately does not use
libc, a dynamic loader, or any SpaceOS-9-specific user library.

`src/user/test_binaries.rs` embeds the prebuilt `.elf` file for the active
target with `include_bytes!`. The ELF files are checked in because the kernel
build does not require cross binutils. When changing a `.S` file, rebuild the
matching `.elf` with the target toolchain and preserve the existing load
address and entry layout.

## StrictABI regression test

Build the standalone x86-64 test with a Linux musl toolchain and run it
inside SpaceOS-9 with sysfs mounted and a writable temporary directory.

```sh
musl-gcc -static -O2 -Wall -Wextra -Werror user/test/strict_abi_x86_64.c -o strict-abi
```

The test checks packet pipes, negative offsets, block device links,
cross-process futex wakeups and syscall numbers 78, 277, 299, 438 and 462.
Success prints `STRICT_ABI_REGRESSION_OK`. When booted as PID 1 on a writable
test image, it leaves the range test file on the root filesystem and
waits after printing the result so the VM can be stopped by its harness.

For the disk check, boot with a writable ext4 root and stop the VM as
soon as the success marker appears, before periodic writeback runs.
Replay the journal on a copy of the disk image. The printed file should
contain three 4096-byte pages filled with `0`, `A` and `B`, respectively.
The first page was dirtied with `X` outside the requested range. A later
background flush can legitimately write that page too.

### Desktop and procfs regressions

Run the procfs case alone on Linux and on the booted guest. It checks the
Linux field order, IRQ totals, softirq vector layout and the boot timestamp
against CLOCK_BOOTTIME. The full StrictABI test also runs it when procfs is
mounted.

```sh
./strict-abi --proc-stat
cc -O2 -Wall -Wextra -Werror user/test/desktop_abi.c -o desktop-abi
./desktop-abi
user/test/real-apps/htop.sh
```

Pass the interface and expected driver as positional arguments to check a
specific NIC, for example `./desktop-abi eth0 e1000e` on the desktop VM.
This test also checks loopback, TCP keepalive settings and 1,800 concurrent
fork/wait iterations across six workers. Run it with several CPUs enabled.
The separate htop smoke test requires htop, xterm terminfo, grep, mktemp
and timeout. It checks the first screen and a clean exit via the quit key.

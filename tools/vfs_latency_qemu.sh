#!/bin/bash
set -euo pipefail
# Run from the repository root, optionally passing a prebuilt ISO and QEMU options.
if [ "$#" -eq 0 ]; then
    make iso ARCH=x86_64 PROFILE=release CONFIG_MODULES=n CONFIG_KALLSYMS=n CONFIG_BOOT_SELF_TEST=n WITH_ROOTFS=0 \
        CMDLINE="console=ttyS0 root=/dev/nvme0n1 rootfstype=ext4 init=/init test.propagation=1 test.resources=1 test.pidwrap=1 test.latency=1 ${EXTRA_CMDLINE:-}"
    set -- build/x86_64/release/SpaceKernel-x86_64.iso
fi
iso=$1
shift
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/root"/{dev,proc,sys,tmp,mnt,run}
gcc -static -O2 -Wall -Wextra -Werror tools/vfs_latency_init.c -o "$work/root/init"
mke2fs -q -F -t ext4 -b 4096 -J size=16 -E lazy_itable_init=0,lazy_journal_init=0 -O has_journal,extent,huge_file,flex_bg,metadata_csum,metadata_csum_seed,64bit,dir_nlink,extra_isize,^orphan_file,^resize_inode,^dir_index -d "$work/root" "$work/root.img" 128M
status=0
timeout 150 qemu-system-x86_64 "$@" -machine q35 -cpu max -m 1024 -smp "${VCPUS:-2}" -nic none -display none -serial stdio -monitor none -no-reboot -boot d -cdrom "$iso" -drive file="$work/root.img",if=none,id=root,format=raw -device nvme,drive=root,serial=SPTEST 2>&1 | tee "$work/serial" || status=$?
test "$status" = 0
if [ -n "${CLASS_TESTS:-}" ]; then
    for marker in $CLASS_TESTS VFS_TEST_PASS; do
        grep -q "^$marker" "$work/serial"
    done
    exit 0
fi
if [ "${LATENCY_ONLY:-0}" = 1 ]; then
    grep -q "^VFS_TEST_PASS" "$work/serial"
else
for marker in MOUNT_ABI_PASS PROPAGATION_PASS VM_PASS INOTIFY_PASS THREAD_PASS PID_WRAP_PASS VFS_TEST_PASS; do
    grep -q "^$marker" "$work/serial"
done
fi
test "$(grep -c '^LAT mode=' "$work/serial")" = 5

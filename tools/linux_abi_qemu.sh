#!/bin/bash
# Run from the checkout root on x86_64 Linux with glibc, gcc, ntfs-3g,
# e2fsprogs, QEMU and the project's normal ISO build dependencies.
set -eu
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root
mkdir -p "$root"/{bin,dev,proc,sys,tmp,run,mnt,etc,lib64,lib/x86_64-linux-gnu}
gcc -static -pthread -O2 -Wall tools/linux_abi_init.c -o "$root/init"
cp "$(command -v ntfs-3g)" "$root/bin/"
cp -L /lib64/ld-linux-x86-64.so.2 "$root/lib64/"
ldd "$root/bin/ntfs-3g" | awk '$2=="=>" && $3 ~ /^\// {print $3}' |
while read -r lib; do
    cp -L "$lib" "$root/lib/x86_64-linux-gnu/"
done
truncate -s 32M "$root/test.img"
mkntfs -FQ "$root/test.img"
mke2fs -q -F -t ext4 -b 4096 -J size=16 -E lazy_itable_init=0,lazy_journal_init=0 \
  -O has_journal,extent,huge_file,flex_bg,metadata_csum,metadata_csum_seed,64bit,dir_nlink,extra_isize,^orphan_file,^resize_inode,^dir_index \
  -d "$root" "$work/root.img" 128M
if [ "$#" -eq 0 ]; then
    make iso ARCH=x86_64 PROFILE=release CONFIG_MODULES=n CONFIG_KALLSYMS=n CONFIG_BOOT_SELF_TEST=n WITH_ROOTFS=0 \
        CMDLINE="console=ttyS0 root=/dev/nvme0n1 rootfstype=ext4 init=/init"
    set -- build/x86_64/release/SpaceKernel-x86_64.iso
fi
iso=$1
shift
status=0
timeout 120 qemu-system-x86_64 "$@" -machine q35 -cpu max -m 1024 -smp 2 -nic none \
    -display none -serial stdio -monitor none -no-reboot -boot d -cdrom "$iso" \
    -drive file="$work/root.img",if=none,id=root,format=raw -device nvme,drive=root,serial=SPTEST \
    >"$work/serial" 2>&1 || status=$?
cat "$work/serial"
test "$status" = 0
for marker in EXEC_PASS WAITV_PASS RSEQ_PASS SYSV_PASS FAN_PASS TRACE_PASS NTFS_PASS UFFD_PASS LANDLOCK_PASS WAIT_USAGE_PASS MEMORY_PASS OPTIONS_PASS; do
    grep -q "^$marker" "$work/serial"
done

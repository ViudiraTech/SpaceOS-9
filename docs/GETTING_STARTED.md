# Trying SpaceOS-9

[简体中文](GETTING_STARTED.zh-CN.md) · [Project home](../README.md)

Download `SpaceOS-9-Installer-x86_64.iso` from the [latest release](https://github.com/ViudiraTech/SpaceOS-9/releases/latest). The single ISO contains the native graphical installer and its offline system payload. The latest release, v9.0.3, does not require a separate root disk download. Use a virtual machine for your first experience.

The installer requires x86_64 UEFI without Secure Boot and a non-removable target disk with 512-byte logical sectors. **Installation erases the selected disk, including existing partitions. Dual boot and preserving partitions are not supported.** Back up data before installing on hardware and disconnect disks you do not intend to use.

## Start a QEMU virtual machine

On a Linux host, install QEMU for x86 and OVMF. Create a blank virtual disk and boot the installer. The example allocates 4 GiB RAM, four virtual CPUs and a 32 GiB virtual disk. Adjust the firmware path for your distribution.

```sh
qemu-img create -f qcow2 spaceos9.qcow2 32G
OVMF=/usr/share/OVMF/OVMF_CODE_4M.fd
qemu-system-x86_64 -accel tcg -cpu max -machine q35 -m 4G -smp 4 \
  -drive "if=pflash,format=raw,readonly=on,file=$OVMF" \
  -vga none -device virtio-gpu-pci,xres=1280,yres=800 \
  -device virtio-tablet-pci -device virtio-keyboard-pci \
  -nic user,model=e1000e \
  -drive file=spaceos9.qcow2,if=none,id=root,format=qcow2 \
  -device nvme,serial=SPROOT,drive=root \
  -cdrom SpaceOS-9-Installer-x86_64.iso
```

If the host can access `/dev/kvm`, replace `-accel tcg -cpu max` with `-enable-kvm -cpu host`. The example uses firmware defaults without a persistent UEFI variable store. Firmware paths and boot behavior vary by distribution.

In the installer, select the blank virtual disk and check its name and capacity. Enter `ERASE` to confirm. After installation, remove the ISO and boot the installed disk. The first-boot wizard sets the language, time zone and account. Some desktop screens remain in Chinese.

If the VM does not boot, check the UEFI firmware path, that Secure Boot is disabled, and that the disk is attached as NVMe. Report the release, VM configuration, steps and error in a [GitHub issue](https://github.com/ViudiraTech/SpaceOS-9/issues). See the [software guide](SOFTWARE.md) for applications and updates and the [development guide](DEVELOPMENT.md) for source builds.

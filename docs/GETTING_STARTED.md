# Trying SpaceOS-9

[简体中文](GETTING_STARTED.zh-CN.md) · [Project home](../README.md)

## Download the desktop

These steps are for a Linux computer with an Intel or AMD 64-bit processor (x86_64). Install QEMU for x86, OVMF (the virtual machine's UEFI firmware) and Zstandard (`zstd`) through your Linux distribution. The VM below uses 4 GiB of RAM and four virtual CPUs. Leave at least 4 GiB of free disk space for the downloads and the unpacked system disk.

Download these files from the same [SpaceOS-9 release](https://github.com/ViudiraTech/SpaceOS-9/releases/latest).

| File | What it does |
| --- | --- |
| `SpaceOS-9-x86_64.iso` | Starts SpaceOS-9 in QEMU. Keep it attached when you start the VM again. |
| `SpaceOS-9-x86_64-rootfs.img.zst` | Contains the desktop and apps. The unpacked disk also holds your accounts, settings and files. |
| `SHA256SUMS` | Lets you check that both downloads match the release. |

Open a terminal in the download folder. Check the downloads and, if both files show `OK`, unpack the disk.

```sh
sha256sum -c SHA256SUMS
zstd -d SpaceOS-9-x86_64-rootfs.img.zst
```

## Start the virtual machine

The firmware path below is used by recent Debian and Ubuntu releases. If the file lives elsewhere on your system, set `OVMF` to the path of your OVMF UEFI code image.

```sh
OVMF=/usr/share/OVMF/OVMF_CODE_4M.fd

qemu-system-x86_64 -accel tcg -cpu max -machine q35 -m 4G -smp 4 \
  -drive "if=pflash,format=raw,readonly=on,file=$OVMF" \
  -vga none -device virtio-gpu-pci,xres=1280,yres=800 \
  -device virtio-tablet-pci -device virtio-keyboard-pci \
  -nic user,model=e1000e \
  -drive file=SpaceOS-9-x86_64-rootfs.img,if=none,id=root,format=raw \
  -device nvme,serial=SPROOT,drive=root \
  -cdrom SpaceOS-9-x86_64.iso
```

The command uses software emulation. If your Linux account has access to `/dev/kvm`, replace `-accel tcg -cpu max` with `-enable-kvm -cpu host` for a faster VM.

On first boot, use the setup wizard to choose Simplified Chinese or English, review the keyboard and time zone, and create your account. Use the password you set here at the login screen and for administrator prompts. Some desktop apps and settings still display Chinese.

## Find your way around

- Open **Start** to find the file manager, terminal, text editor, Space Browser and other apps. The **Help** app is available from the same menu.
- Open **Settings → Appearance** to change the theme and accent color. In the Chinese interface, look for **设置 → 外观**.
- Use [the software guide](SOFTWARE.md) to install Space Store, add optional apps and themes, or check for updates.
- Shut down from the desktop before closing QEMU or copying the unpacked disk. Keep the original `.zst` download so you can unpack a fresh disk in another folder. To keep your work, back up the VM's unpacked disk or copy important files out first.

## If something goes wrong

- **QEMU cannot open the firmware file.** Check the `OVMF` path. Use the UEFI code image, such as `OVMF_CODE_4M.fd`, on a system that packages the code and variables separately.
- **The system cannot find its disk.** Check that both images are attached, they came from the same release, and the unpacked `.img` is attached as the NVMe drive in the example.
- **There is no sound.** The example does not attach virtual sound hardware. To enable sound, add `-audiodev alsa,id=snd0 -device intel-hda -device hda-duplex,audiodev=snd0` to the QEMU command if your host QEMU supports the ALSA backend.
- **An app fails or the system stops.** Include the SpaceOS-9 release, the steps that led to the issue, and any visible error in your report. **Settings → About** includes a button to copy system information. [Report an issue on GitHub](https://github.com/ViudiraTech/SpaceOS-9/issues).

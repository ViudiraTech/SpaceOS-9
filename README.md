<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">An operating system with its own Rust kernel that runs Linux programs.</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a></p>

<p align="center">
  <a href="#try-it">Try it</a> · <a href="#build-it">Build it</a> · <a href="#documentation">Documentation</a> · <a href="https://github.com/ViudiraTech/SpaceOS-9/releases">Download</a>
</p>

<p align="center"><img src="docs/images/desktop.jpg" alt="The SpaceOS-9 desktop with the file manager open" width="860"></p>

SpaceOS-9 is a complete operating system: a kernel written from scratch in Rust, and on top of it a desktop, a login screen, a first-start guide and everyday applications of our own. The kernel, SpaceKernel, speaks the Linux ABI, so programs built for Linux run on it as they are.

It is made by a few students. It is young: try it in a virtual machine and keep important files somewhere else.

## What it does

- **Runs Linux programs unchanged.** systemd, Xorg, Bash and the rest of the base system are the stock Arch Linux binaries. SuperTux and mpv have run on it too.
- **Three architectures.** x86_64, AArch64 and RISC-V share one kernel, and CI boots all three on every push. The desktop is for x86_64 so far.
- **A desktop of its own.** Window manager, panel, Start menu, themes, settings, file manager, terminal, text editor, music player, image viewer, system monitor, and Minesweeper.
- **A kernel with the parts you expect.** SMP with an EEVDF scheduler, a page cache, ext4 with journaling, IPv4 and IPv6, namespaces, seccomp, DRM/KMS graphics and ALSA sound.
- **Loadable drivers.** VirtIO, NVMe, AHCI, USB, Intel and Realtek network cards, HD Audio and more.
- **Crashes you can read.** If the kernel fails, the screen shows where and why, with a QR code that opens a bug report with the details filled in.

<table>
  <tr>
    <td width="50%"><img src="docs/images/themes.jpg" alt="Themes and accent colors"></td>
    <td width="50%"><img src="docs/images/monitor.jpg" alt="System monitor"></td>
  </tr>
  <tr>
    <td align="center">Themes and accent colors</td>
    <td align="center">System monitor</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/minesweeper.jpg" alt="Minesweeper"></td>
    <td width="50%"><img src="docs/images/panic.jpg" alt="When the kernel crashes"></td>
  </tr>
  <tr>
    <td align="center">Minesweeper</td>
    <td align="center">When the kernel crashes</td>
  </tr>
</table>

## Try it

You need QEMU with KVM, OVMF firmware and about 4 GB of free disk space. Download the ISO and the disk image from the [latest release](https://github.com/ViudiraTech/SpaceOS-9/releases/latest), unpack the disk image, and start it:

```sh
zstd -d SpaceOS-9-x86_64-rootfs.img.zst
```

```sh
qemu-system-x86_64 -enable-kvm -cpu host -machine q35 -m 4G -smp 4 \
  -bios /usr/share/ovmf/OVMF.fd -vga none \
  -device virtio-gpu-pci,xres=1920,yres=1080 \
  -device virtio-tablet-pci -device virtio-keyboard-pci \
  -nic user,model=e1000e \
  -drive file=SpaceOS-9-x86_64-rootfs.img,if=none,id=root,format=raw \
  -device nvme,serial=SPROOT,drive=root \
  -cdrom SpaceOS-9-x86_64.iso
```

The first start asks for a language, a user name and a password. The disk image is changed as you use the system, so keep the `.zst` file if you want to start over.

## How it is put together

| Directory | What is in it |
| --- | --- |
| [`src/`](src) | The kernel: memory, scheduler, file systems, network, graphics, sound, system calls |
| [`arch/`](arch), [`boot/`](boot) | Linker scripts and the Limine boot configuration |
| [`modules/`](modules) | Drivers loaded at run time, in C and Rust |
| [`user/`](user) | Desktop, login screen, applications, package manager |
| [`packages/`](packages) | Recipes for the packages we ship |
| [`tools/`](tools) | Image builders and tests |

## Build it

You need rustup, GNU Make, Python 3, `xorriso`, and QEMU with UEFI firmware for the architecture you build. `make` fetches the Rust toolchain and Limine by itself.

```sh
make menuconfig    # choose architecture, drivers and options
make               # build a bootable ISO
make run           # start it in QEMU
make release-try   # build the desktop ISO and disk image
make desktop-run   # start the desktop in QEMU
```

To check a change:

```sh
make check         # formatting and type checks for all architectures
make test-host     # tests that run on your computer
make test          # boot self-tests in QEMU
make debug         # wait for GDB on port 1234
```

## Documentation

The design documents are written in Chinese.

- [Subsystem design](docs/SPACEOS9_SUBSYSTEM_DESIGN.md)
- [SMP and the scheduler](docs/SCHEDULER.md)
- [CPU and extended state](docs/CPU_STATE.md)
- [Graphics](docs/DRM.md)
- [Sound](docs/SOUND_STACK_DESIGN.md)
- [Network](docs/NETWORK_STACK_DESIGN.md)
- [Login screen and first start](docs/DDM_OOBE.md)
- [Coding style](docs/CODING_STYLE.md)

## Contributing

Bug reports and pull requests are welcome, in English or Chinese. Work happens on the `develop` branch; please run `make check` and `make test-host` before you open a pull request. Report security problems to the maintainers in private.

## License

[Apache License 2.0](LICENSE). Contributions are accepted under the same license. The names SpaceOS, SpaceOS-9, SpaceKernel and SPK and the logos belong to ViudiraTech and are not covered by it. Third-party parts keep their own licenses; see [NOTICE](NOTICE).

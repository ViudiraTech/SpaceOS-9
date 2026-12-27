# Building and contributing

If you want to use a prebuilt desktop, see the [getting started guide](GETTING_STARTED.md).

## Build from source

Use a Linux build host. For the kernel and boot ISO, start with rustup, GNU Make, Python 3, Clang, LLVM tools, curl, xz and xorriso. The build uses the Rust nightly pinned in [rust-toolchain.toml](../rust-toolchain.toml) and fetches Limine. To boot in a VM, install QEMU and UEFI firmware for the target architecture.

```sh
make iso
make run
```

A fresh checkout uses the checked-in defaults. If you want to change kernel options interactively, install the Kconfig front end that provides `kconfig-mconf` and run `make menuconfig`.

The x86_64 desktop build also needs the Rust `x86_64-unknown-linux-musl` target, a C toolchain with LLD, Zstandard, fakeroot, e2fsprogs, `systemd-sysusers` and a CA certificate bundle. It downloads distribution packages to assemble the system disk. Use `make release-try` (also the default `make` target) to produce `build/spacekernel-release-try.iso` and `build/spacekernel-release-try-rootfs.img`. On an x86_64 Linux host with KVM, `make desktop-run` builds and boots the desktop using the QEMU firmware path configured in the [Makefile](../Makefile).

Work on `develop` for contributions. Run `make check`, `make test-host` and the relevant runtime tests before opening a pull request. Use `make help` to find build and test targets. Report security issues privately to the maintainers.

## Source map

| Path | Contents |
| --- | --- |
| [`src/`](../src) | SpaceKernel |
| [`arch/`](../arch) and [`boot/`](../boot) | Linker scripts and boot configuration |
| [`modules/`](../modules) | Loadable drivers |
| [`user/desktop/`](../user/desktop), [`user/apps/`](../user/apps) and [`user/uxconf/`](../user/uxconf) | Desktop shell and login, built-in apps, and configuration services |
| [`user/spk/`](../user/spk) and [`packages/`](../packages) | Package manager and package recipes |
| [`tools/`](../tools) | Image builders and test tools |

## Technical reading

Most design notes are in Chinese. Use them alongside the current source. Some describe the goals and validation results of earlier implementation stages.

- [Coding style](CODING_STYLE.md) and [adding packages](ADDING_PACKAGES.md)
- [SPK command and implementation reference](../user/spk/README.md) and [package manager design](PACKAGE_MANAGER_PLAN.md)
- [Graphical login and first boot](DDM_OOBE.md) and [administrator tools](SUDO_DOAS_DESIGN.md)
- [Kernel subsystem design](SPACEOS9_SUBSYSTEM_DESIGN.md), [processes and signals](PROCESS_SIGNAL_ABI.md), [scheduler](SCHEDULER.md) and [CPU state](CPU_STATE.md)
- [Graphics](DRM.md), [sound](SOUND_STACK_DESIGN.md), [network](NETWORK_STACK_DESIGN.md) and [driver interfaces](HAL.md)

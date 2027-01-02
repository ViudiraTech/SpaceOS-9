<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">An independent Rust operating system that runs compatible Linux applications without the Linux kernel.</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a></p>

<p align="center"><a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest">Download</a> · <a href="docs/DEVELOPMENT.md">Documentation</a> · <a href="docs/SPACEOS9_SUBSYSTEM_DESIGN.md">Architecture</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="SpaceOS-9 desktop" width="860"></p>

## Why SpaceOS?

SpaceOS-9 combines SpaceKernel, an independently developed Rust monolithic kernel, with the native SPUI desktop and Linux ABI support. It is an operating system in its own right, not a Linux distribution.

## Download & quick start

Download the x86_64 single-ISO offline installer from [GitHub Releases](https://github.com/ViudiraTech/SpaceOS-9/releases/latest) (latest: v9.0.3). Start in a virtual machine and follow the [installation guide](docs/GETTING_STARTED.md). Installation erases the selected disk.

## Key features

- **Kernel and compatibility.** SpaceKernel implements Linux interfaces without using the Linux kernel. The desktop uses Linux binaries including systemd, Xorg and Bash. Application and dependency compatibility varies.
- **Desktop and installer.** SPUI provides the native desktop. The graphical installer runs offline and installs to a target disk.
- **Graphics.** DRM/KMS and VirtIO GPU support include tested 2D and VirGL paths. Venus kernel interfaces have been tested; complete Vulkan application rendering is not established by those tests.
- **Scheduling and architectures.** EEVDF, SMP and resource management are implemented. The downloadable desktop targets x86_64; AArch64 and RISC-V 64 kernel builds and QEMU boots are supported, with different levels of device validation.

## Architecture & Linux compatibility

SpaceKernel provides the kernel interfaces used by Linux user programs, while SPUI and system services run in user space. Compatibility depends on the application, drivers and configuration. See the [subsystem design](docs/SPACEOS9_SUBSYSTEM_DESIGN.md), [graphics notes](docs/DRM.md) and [scheduler documentation](docs/SCHEDULER.md).

## Project status

The latest public release is v9.0.3. The `develop` branch contains later changes, including optional scheduler experiments, and is not the released image. SpaceOS follows a rolling update model and uses MAJOR.MINOR.PATCH release numbers. The 9.0.x series is being stabilized. Older releases remain available without a commitment to long-term maintenance. Experimental features may change.

## Documentation

- [Getting started / 上手指南](docs/GETTING_STARTED.md) · [简体中文](docs/GETTING_STARTED.zh-CN.md)
- [Build and development](docs/DEVELOPMENT.md) · [Software](docs/SOFTWARE.md) · [Graphics](docs/DRM.md)

## Contributing

Testing, compatibility reports, bug reports, kernel and driver work, documentation, translations and pull requests are welcome. See the [contributor guide](docs/DEVELOPMENT.md) and [open an issue](https://github.com/ViudiraTech/SpaceOS-9/issues). If you find SpaceOS-9 interesting, consider giving it a star to follow its development.

## License

SpaceOS-9 uses the [Apache License 2.0](LICENSE) for project code and contributions. The SpaceOS, SpaceOS-9, SpaceKernel and SPK names and logos belong to ViudiraTech and are excluded from that license. Third-party components retain their own licenses. See [NOTICE](NOTICE).

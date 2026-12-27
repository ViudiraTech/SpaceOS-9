<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">An operating system with its own Rust kernel and desktop.</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="The SpaceOS-9 desktop with the file manager open" width="860"></p>

## Try SpaceOS-9

Download the x86_64 desktop from [GitHub Releases](https://github.com/ViudiraTech/SpaceOS-9/releases/latest). You'll need the boot ISO and the compressed system disk from the same release. The [getting started guide](docs/GETTING_STARTED.md) walks you through checking the downloads, starting QEMU and creating your account.

SpaceOS-9 is an early-stage project. Try it in a virtual machine and keep important files backed up outside it. The downloadable desktop targets x86_64 (64-bit Intel and AMD). The kernel also boots on AArch64 and 64-bit RISC-V in QEMU.

## What you can do

- Browse files, open a terminal, edit text, view images, play music and try Minesweeper from the Start menu.
- Change themes and accent colors in Settings and add optional apps with [Space Store or the terminal](docs/SOFTWARE.md).
- Try compatible Linux applications. SpaceKernel runs some Linux programs as distributed, including systemd, Xorg and Bash from Arch Linux in the desktop image. Compatibility varies by application and its dependencies.

## Help and project documentation

- [Start the desktop and troubleshoot boot problems](docs/GETTING_STARTED.md)
- [Install software, change themes and check for updates](docs/SOFTWARE.md)
- [Report a problem](https://github.com/ViudiraTech/SpaceOS-9/issues)
- [Build from source and explore the project documentation](docs/DEVELOPMENT.md)

## License

SpaceOS-9 uses the [Apache License 2.0](LICENSE) for project code and contributions. The SpaceOS, SpaceOS-9, SpaceKernel and SPK names and logos belong to ViudiraTech and are excluded from that license. Third-party components retain their own licenses. See [NOTICE](NOTICE).

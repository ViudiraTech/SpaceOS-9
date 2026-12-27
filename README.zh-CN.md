<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">拥有自研 Rust 内核和桌面的操作系统。</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <strong>简体中文</strong> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="SpaceOS-9 桌面，开着文件管理器" width="860"></p>

## 试用 SpaceOS-9

从 [GitHub 发布页面](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)下载 x86_64 桌面版。请选用同一版本的启动 ISO 和压缩系统盘。[上手指南](docs/GETTING_STARTED.zh-CN.md)会带你验证下载文件、用 QEMU 启动系统并创建账户。

SpaceOS-9 仍处于早期阶段，建议先在虚拟机里体验，并在虚拟机外备份重要文件。桌面版镜像面向 x86_64（64 位 Intel 和 AMD 电脑）。内核也能在 QEMU 中以 AArch64 和 64 位 RISC-V 架构启动。

## 可以做什么

- 从开始菜单浏览文件、打开终端、编辑文本、看图、听音乐或玩扫雷。
- 在设置中更换主题和强调色，也可以用 [Space 商店或终端](docs/SOFTWARE.zh-CN.md)安装选装应用。
- 试用兼容的 Linux 软件。桌面版的 systemd、Xorg 和 Bash 等组件直接使用 Arch Linux 提供的程序。其他应用能否运行，取决于它使用的系统功能和依赖。

## 帮助与项目文档

- [启动桌面并排查启动问题](docs/GETTING_STARTED.zh-CN.md)
- [安装软件、更换主题与检查更新](docs/SOFTWARE.zh-CN.md)
- [反馈问题](https://github.com/ViudiraTech/SpaceOS-9/issues)
- [从源码构建与项目技术文档（英文索引）](docs/DEVELOPMENT.md)

## 许可证

项目代码及贡献采用 [Apache License 2.0](LICENSE)。SpaceOS、SpaceOS-9、SpaceKernel 和 SPK 的名称及标志归 ViudiraTech 所有，商标授权另行处理。第三方组件遵循各自的许可证，详见 [NOTICE](NOTICE)。

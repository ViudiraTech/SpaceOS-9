<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">独立 Rust 操作系统，无需 Linux 内核运行兼容的 Linux 应用。</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <strong>简体中文</strong> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a></p>

<p align="center"><a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest">Download</a> · <a href="docs/DEVELOPMENT.md">Documentation</a> · <a href="docs/SPACEOS9_SUBSYSTEM_DESIGN.md">Architecture</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="SpaceOS-9 desktop" width="860"></p>

## 为什么选择 SpaceOS？

SpaceOS-9 将独立开发的 Rust 宏内核 SpaceKernel、原生 SPUI 桌面和 Linux ABI 支持结合在一起，是独立操作系统，而非 Linux 发行版。

## 下载与快速开始

从 [GitHub Releases](https://github.com/ViudiraTech/SpaceOS-9/releases/latest) 下载 x86_64 单 ISO 离线安装器（最新版 v9.0.3）。建议先在虚拟机中体验，参阅[安装指南](docs/GETTING_STARTED.zh-CN.md)。安装会清空所选磁盘。

## 核心功能

- **内核与兼容性。** SpaceKernel 不使用 Linux 内核，实现 Linux 接口。桌面使用 systemd、Xorg 和 Bash 等 Linux 二进制程序，应用与依赖的兼容性各不相同。
- **桌面与安装器。** SPUI 提供原生桌面。图形安装器支持离线安装到目标磁盘。
- **图形。** DRM/KMS 和 VirtIO GPU 包含经过测试的 2D 与 VirGL 路径。Venus 内核接口经过测试，这些测试尚不能证明完整 Vulkan 应用渲染。
- **调度与架构。** 已实现 EEVDF、SMP 和资源管理。公开桌面版面向 x86_64，内核支持 AArch64 和 RISC-V 64 构建及 QEMU 启动，设备验证范围有所不同。

## 架构与 Linux 兼容性

SpaceKernel 提供 Linux 用户程序所需的内核接口，SPUI 与系统服务运行于用户态。兼容性取决于应用、驱动和配置。参阅[子系统设计](docs/SPACEOS9_SUBSYSTEM_DESIGN.md)、[图形文档](docs/DRM.md)和[调度文档](docs/SCHEDULER.md)。

## 项目状态

最新公开发行版为 v9.0.3。`develop` 包含之后的更改，包括可选调度实验，并非发行镜像。项目采用滚动更新，发行版本号格式为 MAJOR.MINOR.PATCH。9.0.x 正逐步稳定，历史发行版保留下载，不承诺长期维护。实验功能可能变化。

## 文档

- [Getting started / 上手指南](docs/GETTING_STARTED.md) · [简体中文](docs/GETTING_STARTED.zh-CN.md)
- [Build and development](docs/DEVELOPMENT.md) · [Software](docs/SOFTWARE.md) · [Graphics](docs/DRM.md)

## 参与贡献

欢迎测试、兼容性反馈、Bug 报告、内核和驱动开发、文档、翻译与 Pull Request。请参阅[贡献指南](docs/DEVELOPMENT.md)或[提交问题](https://github.com/ViudiraTech/SpaceOS-9/issues)。如果你对项目感兴趣，欢迎点 Star 关注开发。

## 许可证

项目代码及贡献采用 [Apache License 2.0](LICENSE)。SpaceOS、SpaceOS-9、SpaceKernel 和 SPK 的名称及标志归 ViudiraTech 所有，商标授权另行处理。第三方组件遵循各自的许可证，详见 [NOTICE](NOTICE)。

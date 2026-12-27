<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">自己写 Rust 内核、能直接跑 Linux 程序的操作系统。</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <strong>简体中文</strong> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a></p>

<p align="center">
  <a href="#试一试">试一试</a> · <a href="#自己编译">自己编译</a> · <a href="#文档">文档</a> · <a href="https://github.com/ViudiraTech/SpaceOS-9/releases">下载</a>
</p>

<p align="center"><img src="docs/images/desktop.jpg" alt="SpaceOS-9 桌面，开着文件管理器" width="860"></p>

SpaceOS-9 是一套完整的操作系统：内核用 Rust 从头写，上面的桌面、登录界面、首次开机向导和常用软件也是自己做的。内核叫 SpaceKernel，用的是 Linux 的接口，所以给 Linux 编译的程序拿来就能跑。

它由几个学生在做，还很年轻：请先在虚拟机里玩，重要文件别放在里面。

## 能做什么

- **Linux 程序不用改就能跑。** systemd、Xorg、Bash 这些基础软件用的就是 Arch Linux 的原版程序，SuperTux 和 mpv 也跑起来过。
- **三种架构。** x86_64、AArch64、RISC-V 共用一个内核，每次推送 CI 都会把三个都开机测一遍。桌面目前只有 x86_64。
- **自己的桌面。** 窗口管理、任务栏、开始菜单、主题、设置、文件管理器、终端、文本编辑器、音乐播放器、看图、系统监视器，还有扫雷。
- **内核该有的都有。** 多核与 EEVDF 调度、页缓存、带日志的 ext4、IPv4 和 IPv6、命名空间、seccomp、DRM/KMS 图形、ALSA 声音。
- **驱动可以单独加载。** VirtIO、NVMe、AHCI、USB、Intel 和 Realtek 网卡、HD Audio 等。
- **崩溃了看得懂。** 内核出错时，屏幕会写明错在哪、为什么，扫二维码就能打开一份填好内容的反馈。

<table>
  <tr>
    <td width="50%"><img src="docs/images/themes.jpg" alt="主题和强调色"></td>
    <td width="50%"><img src="docs/images/monitor.jpg" alt="系统监视器"></td>
  </tr>
  <tr>
    <td align="center">主题和强调色</td>
    <td align="center">系统监视器</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/minesweeper.jpg" alt="扫雷"></td>
    <td width="50%"><img src="docs/images/panic.jpg" alt="内核崩溃时的画面"></td>
  </tr>
  <tr>
    <td align="center">扫雷</td>
    <td align="center">内核崩溃时的画面</td>
  </tr>
</table>

## 试一试

需要支持 KVM 的 QEMU、OVMF 固件和大约 4 GB 空闲硬盘。从[最新版本](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)下载 ISO 和硬盘镜像，解压镜像后启动：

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

第一次开机会让你选语言、设用户名和密码。使用中的改动会写进硬盘镜像，想重新来过就留着 `.zst` 文件。

## 代码在哪

| 目录 | 内容 |
| --- | --- |
| [`src/`](src) | 内核：内存、调度、文件系统、网络、图形、声音、系统调用 |
| [`arch/`](arch)、[`boot/`](boot) | 链接脚本和 Limine 启动配置 |
| [`modules/`](modules) | 运行时加载的驱动，用 C 和 Rust 写 |
| [`user/`](user) | 桌面、登录界面、应用、包管理器 |
| [`packages/`](packages) | 自带软件包的打包脚本 |
| [`tools/`](tools) | 镜像构建和测试工具 |

## 自己编译

需要 rustup、GNU Make、Python 3、`xorriso`，以及对应架构的 QEMU 和 UEFI 固件。Rust 工具链和 Limine 由 `make` 自动下载。

```sh
make menuconfig    # 选择架构、驱动和选项
make               # 构建可启动的 ISO
make run           # 在 QEMU 里启动
make release-try   # 构建桌面版 ISO 和硬盘镜像
make desktop-run   # 在 QEMU 里启动桌面
```

改完代码后检查：

```sh
make check         # 三个架构的格式和类型检查
make test-host     # 在本机运行的测试
make test          # QEMU 开机自检
make debug         # 等待 GDB 连接 1234 端口
```

## 文档

- [子系统设计](docs/SPACEOS9_SUBSYSTEM_DESIGN.md)
- [多核与调度器](docs/SCHEDULER.md)
- [CPU 与扩展状态](docs/CPU_STATE.md)
- [图形](docs/DRM.md)
- [声音](docs/SOUND_STACK_DESIGN.md)
- [网络](docs/NETWORK_STACK_DESIGN.md)
- [登录界面与首次开机](docs/DDM_OOBE.md)
- [代码规范](docs/CODING_STYLE.md)

## 参与

欢迎提问题和 Pull Request，中文英文都行。开发在 `develop` 分支上进行，提交前请先跑 `make check` 和 `make test-host`。安全问题请私下联系维护者。

## 许可证

[Apache License 2.0](LICENSE)，提交的贡献按同一许可证授权。SpaceOS、SpaceOS-9、SpaceKernel、SPK 的名称和 logo 归 ViudiraTech 所有，不在许可范围内。第三方组件遵循各自的许可证，见 [NOTICE](NOTICE)。

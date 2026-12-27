# 上手体验 SpaceOS-9

[English](GETTING_STARTED.md) · [项目主页](../README.zh-CN.md)

## 下载桌面版

以下步骤适用于装有 Linux 的 64 位 Intel 或 AMD 电脑（x86_64）。请通过发行版的软件包管理器安装 x86 版 QEMU、OVMF（虚拟机的 UEFI 固件）和 Zstandard（`zstd`）。示例会给虚拟机分配 4 GiB 内存和 4 个虚拟 CPU。请留出至少 4 GiB 磁盘空间存放下载文件和解压后的系统盘。

在同一个 [SpaceOS-9 发布页面](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)下载以下文件。

| 文件 | 用途 |
| --- | --- |
| `SpaceOS-9-x86_64.iso` | 用于启动 SpaceOS-9。以后每次启动虚拟机都要挂载它。 |
| `SpaceOS-9-x86_64-rootfs.img.zst` | 包含桌面和应用。解压后的系统盘也会保存你的账户、设置和文件。 |
| `SHA256SUMS` | 用于检查两个镜像是否与发布版一致。 |

在下载目录打开终端。先执行第一条命令校验镜像，确认两个文件均通过，再执行第二条命令解压系统盘。

```sh
sha256sum -c SHA256SUMS
zstd -d SpaceOS-9-x86_64-rootfs.img.zst
```

## 启动虚拟机

示例使用较新 Debian 和 Ubuntu 的固件路径。如果你的发行版将固件放在别处，请把 `OVMF` 改为本机 OVMF UEFI 固件的代码镜像路径。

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

以上命令使用软件模拟。如果当前 Linux 账户有权访问 `/dev/kvm`，可以将 `-accel tcg -cpu max` 换成 `-enable-kvm -cpu host` 来加快运行。

第一次启动时，按向导选择简体中文或英语，确认键盘和时区，然后创建账户。登录和进行需要管理员权限的操作时，使用在这里设置的密码。部分应用和设置页面仍以中文显示。

## 开始使用桌面

- 在**开始菜单**里打开文件管理器、终端、文本编辑器、Space 浏览器等应用。菜单里的**帮助**应用也提供桌面操作说明。
- 在**设置 → 外观**中更换主题和强调色。
- 按[软件安装与更新指南](SOFTWARE.zh-CN.md)安装 Space 商店、选装应用和主题，或检查软件更新。
- 关闭 QEMU 或复制系统盘前，先从桌面关机。想重新体验首次启动，可以保留原始 `.zst` 文件，在另一个目录解压出一份新系统盘。想保留个人文件和设置，请先备份解压后的系统盘，或将重要文件复制到虚拟机外。

## 遇到问题时

- **QEMU 打不开固件文件**。检查 `OVMF` 路径。如果发行版把固件代码和变量分成两个文件，请选择 `OVMF_CODE_4M.fd` 这样的代码镜像。
- **系统找不到系统盘**。确认 ISO 和系统盘来自同一个发布版，而且按示例把解压后的 `.img` 挂载成 NVMe 磁盘。
- **没有声音**。示例未添加虚拟声卡。如果宿主机的 QEMU 支持 ALSA 音频后端，可在启动命令中加入 `-audiodev alsa,id=snd0 -device intel-hda -device hda-duplex,audiodev=snd0`。
- **应用报错或系统停止运行**。反馈时请附上 SpaceOS-9 版本、出错前的操作和屏幕上的提示。可在**设置 → 关于**中复制系统信息。[在 GitHub 提交问题](https://github.com/ViudiraTech/SpaceOS-9/issues)。

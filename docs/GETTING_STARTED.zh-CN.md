# 上手体验 SpaceOS-9

[English](GETTING_STARTED.md) · [项目主页](../README.zh-CN.md)

## 从源码构建原生安装介质

在已经能[构建 x86_64 桌面](DEVELOPMENT.md#build-from-source)的 Linux 主机上，再安装 `dosfstools`、`mtools` 和提供 `objcopy` 的 `binutils`，以及 LZ4 共享库（Debian/Ubuntu 上的 `liblz4-1`）、FreeType 开发包、Fontconfig、`pkg-config` 和 Noto Sans CJK SC 字体，然后运行：

```sh
make installer-iso
```

产物是 `build/installer/SpaceOS-9-Installer-x86_64.iso`。安装介质直接启动 SpaceKernel，不包含 Linux Live。Limine 只把压缩的离线安装数据载入内存；安装器分块解压并写入目标盘。虚拟机可先分配 4 GiB 内存。仅支持 64 位 UEFI（不支持 Secure Boot）、512 字节逻辑扇区的非移动目标盘。建议先用 QEMU 的空白虚拟盘测试。

安装器不会预选磁盘。用方向键选盘，核对设备名、型号和容量；只有输入 `ERASE` 并回车后才会重建 GPT、EFI 和 ext4 分区。**所选磁盘上的现有分区和数据会丢失。不支持双系统或保留已有分区。** 首次真机测试前请备份，并断开不参与测试的磁盘。装完移除安装介质，从目标盘的 UEFI 启动项启动；系统自带的首次启动向导会设置语言、时区和账户。

GTX 1650 真机请先用默认的 **SpaceOS 9 (safe graphics)**；该启动项不加载 `xjgpu`，使用固件帧缓冲。`experimental GPU acceleration` 不是自动回退模式；TU116/TU117 固件需要在构建前准备（见 `tools/fetch_nvidia_570_fw.py`，它不涵盖使用 TU106 芯片的 1650 变体）。报告问题时请附上 PCI ID（可在 Linux 用 `lspci -nn` 查询）和串口上的 `gpu nvidia:` 日志。

VMware 中，开启虚拟机的 3D 加速后，`experimental GPU acceleration` 可尝试使用 `xjgpu` 的 SVGA DX 桌面合成路径。它不是 [Linux `vmwgfx`](https://github.com/torvalds/linux/tree/v6.18/drivers/gpu/drm/vmwgfx) 的用户态 ABI：目前没有为 [Mesa Gallium `svga`](https://docs.mesa3d.org/drivers/svga3d.html) 提供 VMware OpenGL 应用所需的渲染节点和命令提交接口，也不提供 VMware Vulkan 硬件加速。QEMU VirtIO GPU 的 Venus 路径不适用于 VMware SVGA。

## 运行时内核热补丁（实验）

```sh
sudo spk-livepatch /path/to/patch.elf
sudo spk-livepatch --remove
```

只加载本机可信、针对当前构建生成的 x86_64 ELF 热补丁。工具复用 Linux ABI 的 `finit_module` 和 `delete_module`，内核要求 `CAP_SYS_MODULE`。目前只有 `uname -v` 的版本字符串槽支持无重启切换，样例见 `modules/livepatch/version.c`（`SPK_PATCH_BUILD` 设为未打补丁时的 `uname -v`，使用正常模块的编译选项和 vermagic）。不接受完整的 `kernel.elf`，不跨重启保留。安装器不会执行热更新，也不重复账户、时区和其他首次启动设置。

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

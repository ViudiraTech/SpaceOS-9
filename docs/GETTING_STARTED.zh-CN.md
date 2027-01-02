# 上手体验 SpaceOS-9

[English](GETTING_STARTED.md) · [项目主页](../README.zh-CN.md)

## 下载并启动虚拟机

从[最新发行版](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)下载 `SpaceOS-9-Installer-x86_64.iso`。v9.0.3 的单个 ISO 已包含离线系统数据，无需另行下载系统盘。建议先使用空白虚拟磁盘。安装器要求 x86_64 UEFI（关闭 Secure Boot）和 512 字节逻辑扇区的非移动目标磁盘。

**安装会清空所选磁盘及其所有分区，不支持保留分区或双系统。** 真机安装前请备份数据并断开不参与安装的磁盘。

在 Linux 主机安装 QEMU 和 OVMF 后，创建空白磁盘并启动安装器。示例分配 4 GiB 内存、4 个虚拟 CPU 和 32 GiB 虚拟磁盘，请按发行版调整 OVMF 路径。

```sh
qemu-img create -f qcow2 spaceos9.qcow2 32G
OVMF=/usr/share/OVMF/OVMF_CODE_4M.fd
qemu-system-x86_64 -accel tcg -cpu max -machine q35 -m 4G -smp 4 \
  -drive "if=pflash,format=raw,readonly=on,file=$OVMF" \
  -vga none -device virtio-gpu-pci,xres=1280,yres=800 \
  -device virtio-tablet-pci -device virtio-keyboard-pci \
  -nic user,model=e1000e \
  -drive file=spaceos9.qcow2,if=none,id=root,format=qcow2 \
  -device nvme,serial=SPROOT,drive=root \
  -cdrom SpaceOS-9-Installer-x86_64.iso
```

如可访问 `/dev/kvm`，可将 `-accel tcg -cpu max` 换成 `-enable-kvm -cpu host`。示例使用固件默认设置，不提供持久 UEFI 变量存储，不同发行版的固件路径及启动行为可能不同。

在安装器中选中空白虚拟盘并核对名称与容量，输入 `ERASE` 确认。安装后移除 ISO，从已安装的磁盘启动，首次启动向导会设置语言、时区和账户。启动失败时请检查固件路径、Secure Boot 和 NVMe 磁盘连接。反馈时请附上发行版、虚拟机配置、步骤及错误信息，在 [GitHub 提交问题](https://github.com/ViudiraTech/SpaceOS-9/issues)。软件安装和更新见[软件指南](SOFTWARE.zh-CN.md)。

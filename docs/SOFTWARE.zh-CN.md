# 安装和更新软件

[English](SOFTWARE.md) · [上手指南](GETTING_STARTED.zh-CN.md)

SpaceOS-9 使用 `spk` 从 SpaceOS 软件目录安装应用。桌面发布版自带 `spk`，并已配置 SpaceOS 软件源。

## 使用 Space 商店

如果开始菜单里已有 **Space 商店**，可直接打开。如果还没有，请先让虚拟机联网，然后在 **SpaceOS-9 的终端**里运行以下命令。

```sh
doas spk sync
doas spk install space-store
```

`doas` 会用你创建账户时设置的密码来授权系统变更。安装完成后，从**开始菜单**打开 **Space 商店**，即可浏览应用和主题、查看更新或卸载选装软件。

需要排版文档时，可以搜索 `space-editor`。想换主题，可以搜索 [Aqua Classic](../packages/theme-aqua/README.md)、[Ambiance](../packages/theme-ambiance/README.md)或 [XP Luna](../packages/theme-winxp/README.md)。安装后，在**设置 → 外观**中选用新主题。

## 使用终端

| 操作 | 命令 |
| --- | --- |
| 刷新软件目录 | `doas spk sync` |
| 搜索软件包 | `spk search theme` |
| 查看已安装的软件包 | `spk list` |
| 安装软件 | `doas spk install space-editor` |
| 预览可用更新 | `doas spk upgrade --print` |
| 应用可用更新 | `doas spk upgrade` |
| 卸载选装软件 | `doas spk remove space-editor` |

如果软件目录刷新失败，请在虚拟机的**设置 → 网络**中检查网络连接，连通后再试。联网后仍收到服务器错误时，软件源可能暂时不可用，已安装的应用仍可继续使用。用 `spk` 安装或更新软件时，变更保存在虚拟机的系统盘里。要新建虚拟机，请从[发布页面](https://github.com/ViudiraTech/SpaceOS-9/releases)下载同一版本的 ISO 和系统盘。

要了解命令选项，可以运行 `spk --help`，或查看 [SPK 参考文档（英文）](../user/spk/README.md)。

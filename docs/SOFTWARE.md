# Installing and updating software

[简体中文](SOFTWARE.zh-CN.md) · [Getting started](GETTING_STARTED.md)

SpaceOS-9 uses `spk` to install software from the SpaceOS package catalog. The desktop release includes `spk` and configures the SpaceOS repository for you.

## Use Space Store

If **Space Store** (`Space 商店`) is already in your Start menu, open it there. Otherwise, connect the VM to the internet and run these commands in the **SpaceOS-9 terminal**.

```sh
doas spk sync
doas spk install space-store
```

`doas` authorizes a system change using the password you set when you created your account. After installation, use **Start** to open **Space Store**. You can browse apps and themes there, review updates, and remove optional software.

Try searching for `space-editor` if you want a document editor. To try a theme, search for [Aqua Classic](../packages/theme-aqua/README.md), [Ambiance](../packages/theme-ambiance/README.md) or [XP Luna](../packages/theme-winxp/README.md). After installing a theme, choose it in **Settings → Appearance**.

## Use the terminal

| Task | Command |
| --- | --- |
| Refresh the software catalog | `doas spk sync` |
| Search for a package | `spk search theme` |
| See installed packages | `spk list` |
| Install a package | `doas spk install space-editor` |
| Preview available upgrades | `doas spk upgrade --print` |
| Apply available upgrades | `doas spk upgrade` |
| Remove an optional package | `doas spk remove space-editor` |

If the catalog will not refresh, check **Settings → Network** in the VM and try again once it is connected. A server error after the VM is online can mean the repository is temporarily unavailable. You can keep using the apps that are already installed. Keep the ISO and system disk from the same release when starting a fresh VM. Installing or upgrading software with `spk` works on the VM's system disk. New boot images are available on the [releases page](https://github.com/ViudiraTech/SpaceOS-9/releases).

For command options, run `spk --help` or see the [SPK reference](../user/spk/README.md).

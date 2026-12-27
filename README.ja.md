<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">Rust で書いた独自カーネルの上で、Linux のプログラムがそのまま動く OS。</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <strong>日本語</strong> · <a href="README.ko.md">한국어</a></p>

<p align="center">
  <a href="#試してみる">試してみる</a> · <a href="#ビルド">ビルド</a> · <a href="#ドキュメント">ドキュメント</a> · <a href="https://github.com/ViudiraTech/SpaceOS-9/releases">ダウンロード</a>
</p>

<p align="center"><img src="docs/images/desktop.jpg" alt="ファイルマネージャーを開いた SpaceOS-9 のデスクトップ" width="860"></p>

SpaceOS-9 は、Rust でゼロから書いたカーネルに、自作のデスクトップ、ログイン画面、初回セットアップ、日常用のアプリを載せた OS です。カーネルの SpaceKernel は Linux ABI に対応しているので、Linux 向けにビルドされたプログラムがそのまま動きます。

数人の学生が作っています。まだ若いプロジェクトなので、まずは仮想マシンで試し、大切なファイルは別の場所に置いてください。

## できること

- **Linux のプログラムを変更なしで実行。** systemd、Xorg、Bash などの基本システムは Arch Linux のバイナリそのままです。SuperTux と mpv も動きました。
- **3 つのアーキテクチャ。** x86_64、AArch64、RISC-V が 1 つのカーネルを共有し、プッシュのたびに CI が 3 つとも起動します。デスクトップは今のところ x86_64 のみです。
- **独自のデスクトップ。** ウィンドウマネージャー、パネル、スタートメニュー、テーマ、設定、ファイルマネージャー、端末、テキストエディター、音楽プレーヤー、画像ビューアー、システムモニター、そしてマインスイーパー。
- **必要なものが揃ったカーネル。** SMP と EEVDF スケジューラー、ページキャッシュ、ジャーナル付き ext4、IPv4/IPv6、名前空間、seccomp、DRM/KMS グラフィックス、ALSA サウンド。
- **あとから読み込めるドライバー。** VirtIO、NVMe、AHCI、USB、Intel と Realtek のネットワークカード、HD Audio など。
- **読めるクラッシュ画面。** カーネルが止まると、場所と原因が画面に表示されます。QR コードを読み取ると、内容が入力済みのバグ報告が開きます。

<table>
  <tr>
    <td width="50%"><img src="docs/images/themes.jpg" alt="テーマとアクセントカラー"></td>
    <td width="50%"><img src="docs/images/monitor.jpg" alt="システムモニター"></td>
  </tr>
  <tr>
    <td align="center">テーマとアクセントカラー</td>
    <td align="center">システムモニター</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/minesweeper.jpg" alt="マインスイーパー"></td>
    <td width="50%"><img src="docs/images/panic.jpg" alt="カーネルがクラッシュしたとき"></td>
  </tr>
  <tr>
    <td align="center">マインスイーパー</td>
    <td align="center">カーネルがクラッシュしたとき</td>
  </tr>
</table>

## 試してみる

KVM が使える QEMU、OVMF ファームウェア、約 4 GB の空き容量が必要です。[最新リリース](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)から ISO とディスクイメージをダウンロードし、イメージを展開して起動します。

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

初回起動時に言語、ユーザー名、パスワードを設定します。使用中の変更はディスクイメージに書き込まれるので、最初からやり直したい場合は `.zst` ファイルを残しておいてください。

## 構成

| ディレクトリ | 内容 |
| --- | --- |
| [`src/`](src) | カーネル：メモリ、スケジューラー、ファイルシステム、ネットワーク、グラフィックス、サウンド、システムコール |
| [`arch/`](arch)、[`boot/`](boot) | リンカースクリプトと Limine の起動設定 |
| [`modules/`](modules) | 実行時に読み込むドライバー（C と Rust） |
| [`user/`](user) | デスクトップ、ログイン画面、アプリ、パッケージマネージャー |
| [`packages/`](packages) | 同梱パッケージのビルド手順 |
| [`tools/`](tools) | イメージ作成とテストのツール |

## ビルド

rustup、GNU Make、Python 3、`xorriso`、対象アーキテクチャの QEMU と UEFI ファームウェアが必要です。Rust ツールチェーンと Limine は `make` が自動で取得します。

```sh
make menuconfig    # アーキテクチャ、ドライバー、オプションを選ぶ
make               # 起動可能な ISO を作る
make run           # QEMU で起動する
make release-try   # デスクトップ版の ISO とディスクイメージを作る
make desktop-run   # QEMU でデスクトップを起動する
```

変更を確認するには：

```sh
make check         # 全アーキテクチャの書式と型チェック
make test-host     # 手元のマシンで動くテスト
make test          # QEMU での起動セルフテスト
make debug         # ポート 1234 で GDB を待つ
```

## ドキュメント

設計文書は中国語で書かれています。

- [サブシステムの設計](docs/SPACEOS9_SUBSYSTEM_DESIGN.md)
- [SMP とスケジューラー](docs/SCHEDULER.md)
- [CPU と拡張状態](docs/CPU_STATE.md)
- [グラフィックス](docs/DRM.md)
- [サウンド](docs/SOUND_STACK_DESIGN.md)
- [ネットワーク](docs/NETWORK_STACK_DESIGN.md)
- [ログイン画面と初回起動](docs/DDM_OOBE.md)
- [コーディング規約](docs/CODING_STYLE.md)

## 参加する

バグ報告とプルリクエストを歓迎します（英語または中国語）。開発は `develop` ブランチで進めています。プルリクエストの前に `make check` と `make test-host` を実行してください。セキュリティの問題はメンテナーに非公開で連絡してください。

## ライセンス

[Apache License 2.0](LICENSE)。コントリビューションも同じライセンスで受け付けます。SpaceOS、SpaceOS-9、SpaceKernel、SPK の名称とロゴは ViudiraTech に帰属し、ライセンスの対象外です。サードパーティーの部分はそれぞれのライセンスに従います（[NOTICE](NOTICE) を参照）。

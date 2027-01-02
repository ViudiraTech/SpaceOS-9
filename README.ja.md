<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">Linux カーネルを使わず、互換性のある Linux アプリを実行する独立した Rust OS。</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <strong>日本語</strong> · <a href="README.ko.md">한국어</a></p>

<p align="center"><a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest">Download</a> · <a href="docs/DEVELOPMENT.md">Documentation</a> · <a href="docs/SPACEOS9_SUBSYSTEM_DESIGN.md">Architecture</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="SpaceOS-9 desktop" width="860"></p>

## SpaceOS について

SpaceOS-9 は独自開発の Rust モノリシックカーネル SpaceKernel、ネイティブデスクトップ SPUI、Linux ABI 対応を組み合わせた OS です。Linux ディストリビューションではありません。

## ダウンロードと起動

[GitHub Releases](https://github.com/ViudiraTech/SpaceOS-9/releases/latest) から x86_64 向け単一 ISO のオフラインインストーラーを入手できます（最新 v9.0.3）。まず仮想マシンで試し、[インストールガイド](docs/GETTING_STARTED.md)をご覧ください。選択したディスクのデータは消去されます。

## 主な機能

- **カーネルと互換性。** Linux カーネルを使わず Linux インターフェースを実装し、systemd、Xorg、Bash などの Linux バイナリを使用します。互換性はアプリと依存関係によって異なります。
- **デスクトップとインストーラー。** SPUI はネイティブデスクトップです。グラフィカルインストーラーはオフラインで動作します。
- **グラフィックス。** DRM/KMS と VirtIO GPU の 2D・VirGL 経路をテストしています。Venus のカーネルインターフェースのテストは Vulkan アプリの描画全体を保証するものではありません。
- **スケジューリングとアーキテクチャ。** EEVDF、SMP、リソース管理を実装。公開デスクトップは x86_64 向けです。AArch64 と RISC-V 64 はビルドと QEMU 起動に対応しますが、デバイスの検証範囲は異なります。

## アーキテクチャと Linux 互換性

SpaceKernel が Linux ユーザープログラム向けのカーネルインターフェースを提供し、SPUI とシステムサービスはユーザー空間で動作します。詳細は[設計](docs/SPACEOS9_SUBSYSTEM_DESIGN.md)、[グラフィックス](docs/DRM.md)、[スケジューラー](docs/SCHEDULER.md)を参照してください。

## プロジェクトの現状

最新リリースは v9.0.3 です。`develop` には実験的なスケジューラーなど後続の変更が含まれます。ローリング更新を採用し、バージョンは MAJOR.MINOR.PATCH 形式です。9.0.x は安定化中です。過去のリリースはダウンロードできますが、長期保守は約束していません。実験的な機能は変更される場合があります。

## ドキュメント

- [Getting started / 上手指南](docs/GETTING_STARTED.md) · [简体中文](docs/GETTING_STARTED.zh-CN.md)
- [Build and development](docs/DEVELOPMENT.md) · [Software](docs/SOFTWARE.md) · [Graphics](docs/DRM.md)

## 貢献

テスト、互換性の報告、バグ報告、カーネル・ドライバー開発、文書、翻訳、Pull Request を歓迎します。[貢献ガイド](docs/DEVELOPMENT.md)と[課題](https://github.com/ViudiraTech/SpaceOS-9/issues)をご覧ください。関心があれば Star で開発をフォローしてください。

## ライセンス

本体のコードとコントリビューションには [Apache License 2.0](LICENSE) が適用されます。SpaceOS、SpaceOS-9、SpaceKernel、SPK の名称とロゴは ViudiraTech に帰属し、同ライセンスの対象外です。第三者のコンポーネントには各ライセンスが適用されます。[NOTICE](NOTICE)

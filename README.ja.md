<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">Rust で書いた独自カーネルとデスクトップを備えた OS。</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <strong>日本語</strong> · <a href="README.ko.md">한국어</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="ファイルマネージャーを開いた SpaceOS-9 のデスクトップ" width="860"></p>

## 試してみる

[GitHub Releases](https://github.com/ViudiraTech/SpaceOS-9/releases/latest) から x86_64 版をダウンロードできます。同じリリースの起動用 ISO と圧縮されたシステムディスクを用意してください。[クイックスタート（英語）](docs/GETTING_STARTED.md) では、ファイルの確認から QEMU の起動、初回のアカウント作成までを説明しています。

SpaceOS-9 は開発初期の OS です。まず仮想マシンで試し、大切なファイルは仮想マシンの外にバックアップしてください。配布しているデスクトップ版は x86_64（64 ビットの Intel または AMD）向けです。カーネルは QEMU の AArch64 と 64 ビット RISC-V でも起動します。初回セットアップでは簡体字中国語または英語を選べます。一部の画面は中国語で表示されます。

## できること

- スタートメニューからファイル管理、端末、テキスト編集、画像表示、音楽再生、マインスイーパーを開けます。
- 設定でテーマやアクセントカラーを変更し、[Space Store や端末（英語ガイド）](docs/SOFTWARE.md) から追加のアプリを入れられます。
- 対応する Linux アプリを試せます。デスクトップ版の systemd、Xorg、Bash には Arch Linux の配布バイナリを使っています。動作するかどうかはアプリや依存関係によって異なります。

## ヘルプと資料

- [起動とトラブル対処（英語）](docs/GETTING_STARTED.md)
- [アプリのインストールと更新（英語）](docs/SOFTWARE.md)
- [問題を報告する](https://github.com/ViudiraTech/SpaceOS-9/issues)
- [ソースからのビルドと開発資料（英語の索引）](docs/DEVELOPMENT.md)

## ライセンス

本体のコードとコントリビューションには [Apache License 2.0](LICENSE) が適用されます。SpaceOS、SpaceOS-9、SpaceKernel、SPK の名称とロゴは ViudiraTech に帰属し、同ライセンスの対象外です。第三者のコンポーネントには各ライセンスが適用されます。[NOTICE](NOTICE)

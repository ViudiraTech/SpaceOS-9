<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">Linux 커널 없이 호환되는 Linux 애플리케이션을 실행하는 독립적인 Rust 운영체제입니다.</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <strong>한국어</strong></p>

<p align="center"><a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest">Download</a> · <a href="docs/DEVELOPMENT.md">Documentation</a> · <a href="docs/SPACEOS9_SUBSYSTEM_DESIGN.md">Architecture</a></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="SpaceOS-9 desktop" width="860"></p>

## SpaceOS 소개

SpaceOS-9는 독자 개발한 Rust 모놀리식 커널 SpaceKernel, 네이티브 SPUI 데스크톱과 Linux ABI 지원을 결합한 운영체제입니다. Linux 배포판이 아닙니다.

## 다운로드 및 시작

[GitHub Releases](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)에서 x86_64 단일 ISO 오프라인 설치 프로그램을 받으세요 (최신 v9.0.3). 가상 머신에서 먼저 실행하고 [설치 가이드](docs/GETTING_STARTED.md)를 참고하세요. 선택한 디스크의 데이터는 삭제됩니다.

## 주요 기능

- **커널과 호환성.** Linux 커널 없이 Linux 인터페이스를 구현하며 systemd, Xorg, Bash 등 Linux 바이너리를 사용합니다. 호환성은 애플리케이션과 의존성에 따라 다릅니다.
- **데스크톱과 설치 프로그램.** SPUI는 네이티브 데스크톱이며 그래픽 설치 프로그램은 오프라인으로 동작합니다.
- **그래픽.** DRM/KMS와 VirtIO GPU의 2D 및 VirGL 경로를 테스트했습니다. Venus 커널 인터페이스 테스트가 완전한 Vulkan 애플리케이션 렌더링을 입증하지는 않습니다.
- **스케줄링과 아키텍처.** EEVDF, SMP와 리소스 관리가 구현되어 있습니다. 공개 데스크톱은 x86_64용입니다. AArch64와 RISC-V 64 커널 빌드 및 QEMU 부팅을 지원하며 장치 검증 범위는 다릅니다.

## 아키텍처와 Linux 호환성

SpaceKernel이 Linux 사용자 프로그램을 위한 커널 인터페이스를 제공하고 SPUI와 시스템 서비스는 사용자 공간에서 실행됩니다. [서브시스템 설계](docs/SPACEOS9_SUBSYSTEM_DESIGN.md), [그래픽](docs/DRM.md), [스케줄러](docs/SCHEDULER.md)를 참고하세요.

## 프로젝트 현황

최신 공개 릴리스는 v9.0.3입니다. `develop`에는 선택적 스케줄러 실험을 포함한 이후 변경이 있습니다. 롤링 업데이트를 사용하며 버전 형식은 MAJOR.MINOR.PATCH입니다. 9.0.x는 안정화 중입니다. 이전 릴리스는 다운로드할 수 있으나 장기 유지보수는 보장하지 않습니다. 실험 기능은 변경될 수 있습니다.

## 문서

- [Getting started / 上手指南](docs/GETTING_STARTED.md) · [简体中文](docs/GETTING_STARTED.zh-CN.md)
- [Build and development](docs/DEVELOPMENT.md) · [Software](docs/SOFTWARE.md) · [Graphics](docs/DRM.md)

## 기여

테스트, 호환성 피드백, 버그 보고, 커널과 드라이버 개발, 문서, 번역과 Pull Request를 환영합니다. [기여 가이드](docs/DEVELOPMENT.md)와 [이슈](https://github.com/ViudiraTech/SpaceOS-9/issues)를 참고하세요. 프로젝트가 흥미롭다면 Star로 개발을 지켜봐 주세요.

## 라이선스

프로젝트 코드와 기여에는 [Apache License 2.0](LICENSE)이 적용됩니다. SpaceOS, SpaceOS-9, SpaceKernel, SPK의 이름과 로고는 ViudiraTech에 속하며 이 라이선스의 적용 대상에서 제외됩니다. 타사 구성 요소에는 각각의 라이선스가 적용됩니다. [NOTICE](NOTICE)

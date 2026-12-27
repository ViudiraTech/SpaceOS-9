<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">Rust로 작성한 자체 커널과 데스크톱을 갖춘 운영체제.</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <strong>한국어</strong></p>

<p align="center"><img src="docs/images/desktop.jpg" alt="파일 관리자를 연 SpaceOS-9 데스크톱" width="860"></p>

## 사용해 보기

[GitHub 릴리스](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)에서 x86_64 데스크톱 이미지를 내려받으세요. 같은 릴리스의 부팅용 ISO와 압축된 시스템 디스크가 필요합니다. [시작 안내서(영어)](docs/GETTING_STARTED.md)에 다운로드 확인, QEMU 실행, 첫 계정 만들기 방법이 나와 있습니다.

SpaceOS-9는 개발 초기 단계입니다. 가상 머신에서 먼저 사용해 보고 중요한 파일은 가상 머신 밖에 백업하세요. 데스크톱 이미지는 x86_64(64비트 Intel 및 AMD)용입니다. 커널은 QEMU에서 AArch64와 64비트 RISC-V로도 부팅됩니다. 첫 설정에서 중국어 간체 또는 영어를 선택할 수 있습니다. 일부 화면은 중국어로 표시됩니다.

## 할 수 있는 일

- 시작 메뉴에서 파일 관리자, 터미널, 텍스트 편집기, 이미지 뷰어, 음악 플레이어와 지뢰 찾기를 열 수 있습니다.
- 설정에서 테마와 강조 색상을 바꾸고 [Space Store 또는 터미널(영어 안내)](docs/SOFTWARE.md)로 앱을 추가할 수 있습니다.
- 호환되는 Linux 앱을 사용해 볼 수 있습니다. 데스크톱에는 Arch Linux에서 배포하는 systemd, Xorg, Bash 바이너리가 쓰입니다. 앱과 의존성에 따라 호환성은 달라집니다.

## 도움말과 문서

- [데스크톱 실행과 부팅 문제 해결(영어)](docs/GETTING_STARTED.md)
- [앱 설치 및 업데이트(영어)](docs/SOFTWARE.md)
- [문제 신고](https://github.com/ViudiraTech/SpaceOS-9/issues)
- [소스 빌드와 개발 문서(영어 색인)](docs/DEVELOPMENT.md)

## 라이선스

프로젝트 코드와 기여에는 [Apache License 2.0](LICENSE)이 적용됩니다. SpaceOS, SpaceOS-9, SpaceKernel, SPK의 이름과 로고는 ViudiraTech에 속하며 이 라이선스의 적용 대상에서 제외됩니다. 타사 구성 요소에는 각각의 라이선스가 적용됩니다. [NOTICE](NOTICE)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-dark.png">
    <img src="docs/images/logo-light.png" alt="SpaceOS-9" width="128">
  </picture>
</p>

<h1 align="center">SpaceOS-9</h1>

<p align="center">직접 만든 Rust 커널 위에서 Linux 프로그램이 그대로 실행되는 운영체제.</p>

<p align="center">
  <a href="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml"><img src="https://github.com/ViudiraTech/SpaceOS-9/actions/workflows/ci.yml/badge.svg?branch=develop" alt="CI"></a>
  <a href="https://github.com/ViudiraTech/SpaceOS-9/releases/latest"><img src="https://img.shields.io/github/v/release/ViudiraTech/SpaceOS-9?color=8b5cf6" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-19b5e0" alt="Apache-2.0"></a>
</p>

<p align="center"><a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a> · <strong>한국어</strong></p>

<p align="center">
  <a href="#사용해-보기">사용해 보기</a> · <a href="#빌드">빌드</a> · <a href="#문서">문서</a> · <a href="https://github.com/ViudiraTech/SpaceOS-9/releases">다운로드</a>
</p>

<p align="center"><img src="docs/images/desktop.jpg" alt="파일 관리자를 연 SpaceOS-9 데스크톱" width="860"></p>

SpaceOS-9는 Rust로 처음부터 작성한 커널 위에 직접 만든 데스크톱, 로그인 화면, 첫 시작 안내, 일상용 앱을 올린 운영체제입니다. 커널인 SpaceKernel은 Linux ABI를 지원하므로 Linux용으로 빌드된 프로그램이 그대로 실행됩니다.

학생 몇 명이 만들고 있습니다. 아직 초기 단계이니 가상 머신에서 먼저 사용해 보고, 중요한 파일은 다른 곳에 보관하세요.

## 할 수 있는 일

- **Linux 프로그램을 수정 없이 실행합니다.** systemd, Xorg, Bash 등 기본 시스템은 Arch Linux 바이너리 그대로입니다. SuperTux와 mpv도 실행해 보았습니다.
- **세 가지 아키텍처.** x86_64, AArch64, RISC-V가 하나의 커널을 공유하며, 푸시할 때마다 CI가 셋 모두 부팅합니다. 데스크톱은 아직 x86_64만 지원합니다.
- **자체 데스크톱.** 창 관리자, 패널, 시작 메뉴, 테마, 설정, 파일 관리자, 터미널, 텍스트 편집기, 음악 플레이어, 이미지 뷰어, 시스템 모니터, 그리고 지뢰 찾기.
- **갖출 것은 갖춘 커널.** SMP와 EEVDF 스케줄러, 페이지 캐시, 저널링 ext4, IPv4와 IPv6, 네임스페이스, seccomp, DRM/KMS 그래픽, ALSA 사운드.
- **필요할 때 불러오는 드라이버.** VirtIO, NVMe, AHCI, USB, Intel 및 Realtek 네트워크 카드, HD Audio 등.
- **읽을 수 있는 충돌 화면.** 커널이 멈추면 위치와 원인이 화면에 표시됩니다. QR 코드를 스캔하면 내용이 채워진 버그 신고 페이지가 열립니다.

<table>
  <tr>
    <td width="50%"><img src="docs/images/themes.jpg" alt="테마와 강조 색상"></td>
    <td width="50%"><img src="docs/images/monitor.jpg" alt="시스템 모니터"></td>
  </tr>
  <tr>
    <td align="center">테마와 강조 색상</td>
    <td align="center">시스템 모니터</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/minesweeper.jpg" alt="지뢰 찾기"></td>
    <td width="50%"><img src="docs/images/panic.jpg" alt="커널이 충돌했을 때"></td>
  </tr>
  <tr>
    <td align="center">지뢰 찾기</td>
    <td align="center">커널이 충돌했을 때</td>
  </tr>
</table>

## 사용해 보기

KVM을 지원하는 QEMU, OVMF 펌웨어, 약 4 GB의 여유 공간이 필요합니다. [최신 릴리스](https://github.com/ViudiraTech/SpaceOS-9/releases/latest)에서 ISO와 디스크 이미지를 내려받아 이미지의 압축을 풀고 시작하세요.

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

처음 시작할 때 언어, 사용자 이름, 비밀번호를 설정합니다. 사용 중 변경 사항은 디스크 이미지에 저장되므로, 처음부터 다시 시작하려면 `.zst` 파일을 보관해 두세요.

## 구성

| 디렉터리 | 내용 |
| --- | --- |
| [`src/`](src) | 커널: 메모리, 스케줄러, 파일 시스템, 네트워크, 그래픽, 사운드, 시스템 콜 |
| [`arch/`](arch), [`boot/`](boot) | 링커 스크립트와 Limine 부팅 설정 |
| [`modules/`](modules) | 실행 중에 불러오는 드라이버(C와 Rust) |
| [`user/`](user) | 데스크톱, 로그인 화면, 앱, 패키지 관리자 |
| [`packages/`](packages) | 함께 제공하는 패키지의 빌드 스크립트 |
| [`tools/`](tools) | 이미지 빌드 및 테스트 도구 |

## 빌드

rustup, GNU Make, Python 3, `xorriso`, 그리고 대상 아키텍처의 QEMU와 UEFI 펌웨어가 필요합니다. Rust 툴체인과 Limine은 `make`가 자동으로 받습니다.

```sh
make menuconfig    # 아키텍처, 드라이버, 옵션 선택
make               # 부팅 가능한 ISO 빌드
make run           # QEMU에서 시작
make release-try   # 데스크톱 ISO와 디스크 이미지 빌드
make desktop-run   # QEMU에서 데스크톱 시작
```

변경 사항을 확인하려면:

```sh
make check         # 모든 아키텍처의 형식 및 타입 검사
make test-host     # 내 컴퓨터에서 실행하는 테스트
make test          # QEMU 부팅 자체 테스트
make debug         # 1234 포트에서 GDB 대기
```

## 문서

설계 문서는 중국어로 작성되어 있습니다.

- [서브시스템 설계](docs/SPACEOS9_SUBSYSTEM_DESIGN.md)
- [SMP와 스케줄러](docs/SCHEDULER.md)
- [CPU와 확장 상태](docs/CPU_STATE.md)
- [그래픽](docs/DRM.md)
- [사운드](docs/SOUND_STACK_DESIGN.md)
- [네트워크](docs/NETWORK_STACK_DESIGN.md)
- [로그인 화면과 첫 시작](docs/DDM_OOBE.md)
- [코딩 스타일](docs/CODING_STYLE.md)

## 기여하기

버그 신고와 풀 리퀘스트를 환영합니다(영어 또는 중국어). 개발은 `develop` 브랜치에서 진행합니다. 풀 리퀘스트를 열기 전에 `make check`와 `make test-host`를 실행해 주세요. 보안 문제는 관리자에게 비공개로 알려 주세요.

## 라이선스

[Apache License 2.0](LICENSE). 기여도 같은 라이선스로 받습니다. SpaceOS, SpaceOS-9, SpaceKernel, SPK 이름과 로고는 ViudiraTech의 소유이며 라이선스에 포함되지 않습니다. 서드파티 구성 요소는 각자의 라이선스를 따릅니다([NOTICE](NOTICE) 참고).

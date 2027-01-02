#
#       Makefile
#       Multi-architecture build, ISO generation and verification targets
#
#       2026/9/30 By JiTianYu391
#       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
#

SHELL := /bin/sh

# A generated .config is authoritative; the checked-in defaults make a fresh
# clone buildable without visiting menuconfig first.
ifneq ($(wildcard .config),)
include .config
else
include .config-default
endif

ifeq ($(CONFIG_ARCH_AARCH64),y)
CONFIGURED_ARCH := aarch64
else ifeq ($(CONFIG_ARCH_RISCV64),y)
CONFIGURED_ARCH := riscv64
else
CONFIGURED_ARCH := x86_64
endif
ARCH ?= $(CONFIGURED_ARCH)
PROFILE ?= $(if $(filter y,$(CONFIG_PROFILE_RELEASE)),release,debug)
CPUS ?= $(CONFIG_QEMU_CPUS)
MEMORY_MIB ?= $(CONFIG_QEMU_MEMORY_MIB)

ifeq ($(ARCH),x86_64)
TARGET := x86_64-unknown-none
EFI := BOOTX64.EFI
QEMU := qemu-system-x86_64
FIRMWARE := /usr/share/OVMF/OVMF_CODE_4M.fd
MACHINE := q35
DTB_CMD := true
DTB_LINE :=
else ifeq ($(ARCH),aarch64)
TARGET := aarch64-unknown-none-softfloat
EFI := BOOTAA64.EFI
QEMU := qemu-system-aarch64
FIRMWARE := /usr/share/AAVMF/AAVMF_CODE.fd
MACHINE := virt
QEMU_CPU := -cpu max
DTB_CMD = $(QEMU) -machine $(MACHINE),dumpdtb=$(ISO_ROOT)/boot/limine/dtb.dtb $(QEMU_CPU) -smp $(CPUS) -m $(MEMORY_MIB) -nic none
DTB_LINE = dtb_path: boot():/boot/limine/dtb.dtb
else ifeq ($(ARCH),riscv64)
TARGET := riscv64imac-unknown-none-elf
EFI := BOOTRISCV64.EFI
QEMU := qemu-system-riscv64
FIRMWARE := /usr/share/qemu-efi-riscv64/RISCV_VIRT_CODE.fd
MACHINE := virt
DTB_CMD = $(QEMU) -machine $(MACHINE),dumpdtb=$(ISO_ROOT)/boot/limine/dtb.dtb $(QEMU_CPU) -smp $(CPUS) -m $(MEMORY_MIB) -nic none
DTB_LINE = dtb_path: boot():/boot/limine/dtb.dtb
else
$(error Unsupported ARCH=$(ARCH))
endif

ifeq ($(PROFILE),release)
CARGO_PROFILE := --release
else ifeq ($(PROFILE),debug)
CARGO_PROFILE :=
else
$(error Unsupported PROFILE=$(PROFILE))
endif

ifeq ($(CONFIG_BOOT_SELF_TEST),y)
CARGO_FEATURE_LIST := boot-self-test
else
CARGO_FEATURE_LIST :=
endif

ifeq ($(CONFIG_EEVDF_WAKE_REQUEST),y)
CARGO_FEATURE_LIST += eevdf-wake-request
endif

ifeq ($(CONFIG_DEVTMPFS_MOUNT),y)
CARGO_FEATURE_LIST += devtmpfs-mount
endif

ifeq ($(CONFIG_RISCV_SV48),y)
CARGO_FEATURE_LIST += riscv-sv48
endif

ifeq ($(CONFIG_MODULES),y)
CARGO_FEATURE_LIST += modules
endif

ifeq ($(CONFIG_MODULE_UNLOAD),y)
CARGO_FEATURE_LIST += module-unload
endif

ifeq ($(CONFIG_MODULE_FORCE_UNLOAD),y)
CARGO_FEATURE_LIST += module-force-unload
endif

ifeq ($(CONFIG_KALLSYMS),y)
CARGO_FEATURE_LIST += kallsyms
endif

ifeq ($(CONFIG_KALLSYMS_ALL),y)
CARGO_FEATURE_LIST += kallsyms-all
endif

ifeq ($(CONFIG_SOUND),y)
CARGO_FEATURE_LIST += sound
endif

ifeq ($(CONFIG_SOUND_DUMMY),y)
CARGO_FEATURE_LIST += sound-dummy
endif
CARGO_FEATURES = $(foreach feature,$(CARGO_FEATURE_LIST),--features $(feature))
# Only the freestanding kernel targets request build-std. A global build-std
# setting also applies to host workspace builds and breaks std/alloc linkage.
BUILD_STD = -Z build-std=core,alloc,compiler_builtins

MODULE_LIST := $(strip \
  $(if $(filter y,$(CONFIG_MODULE_E1000)),e1000) \
  $(if $(filter y,$(CONFIG_MODULE_E1000E)),e1000e) \
  $(if $(filter y,$(CONFIG_MODULE_R8169)),r8169) \
  $(if $(filter y,$(CONFIG_MODULE_IGC)),igc) \
  $(if $(filter y,$(CONFIG_MODULE_HELLO)),hello) \
  $(if $(filter y,$(CONFIG_MODULE_HELLO_RUST)),hello-rust) \
  $(if $(filter y,$(CONFIG_MODULE_SPFS)),spfs) \
  $(if $(and $(filter y,$(CONFIG_MODULE_SB16)),$(filter x86_64,$(ARCH))),sb16) \
  $(if $(filter y,$(CONFIG_MODULE_HDA)),hda) \
  $(if $(filter y,$(CONFIG_MODULE_USB)),usb) \
  $(if $(filter y,$(CONFIG_MODULE_SIMPLEFB)),simplefb) \
  $(if $(and $(filter y,$(CONFIG_MODULE_XJGPU)),$(filter x86_64,$(ARCH))),xjgpu))

OUT := build/$(ARCH)/$(PROFILE)
MODULE_OUT := build/modules/$(ARCH)
KERNEL := target/$(TARGET)/$(PROFILE)/spacekernel
ISO := $(OUT)/SpaceKernel-$(ARCH).iso
ISO_ROOT := $(OUT)/iso
LIMINE_VERSION := v12.9.1
LIMINE_DIR := build/limine/$(LIMINE_VERSION)
LIMINE_ARCHIVE := build/downloads/limine-$(LIMINE_VERSION)-binary.tar.gz
LIMINE_SHA256 := 5cdebc518daa3af30b22c2322ba0dba2e0e2046fa8b087b9e13071b8dbcdcff4
LIMINE_URL ?= https://github.com/Limine-Bootloader/Limine/releases/download/$(LIMINE_VERSION)/limine-binary.tar.gz
# Host ABI probes compile against the UAPI of one pinned Linux release, built
# with headers_install from the kernel.org tarball, never the build host's
# /usr/include (CI's ubuntu-24.04 ships 6.8 headers). Nothing is vendored.
LINUX_UAPI_VERSION := 7.3
LINUX_UAPI_SHA256 := 87363c24f10e06321eb362765521094e94471f6bff8bce2d6b3e40f39f004953
LINUX_UAPI_URL ?= https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-$(LINUX_UAPI_VERSION).tar.xz
LINUX_UAPI_ARCHIVE := build/downloads/linux-$(LINUX_UAPI_VERSION).tar.xz
LINUX_UAPI_DIR := build/linux-uapi/$(LINUX_UAPI_VERSION)
LINUX_UAPI_ARCH := $(patsubst x86_64,x86,$(patsubst aarch64,arm64,$(patsubst riscv64,riscv,$(shell uname -m))))
DOWNLOAD_JOBS ?= 8
QEMU_FLAGS := -machine $(MACHINE) $(QEMU_CPU) -m $(MEMORY_MIB) -smp $(CPUS) -serial stdio -monitor none -no-reboot
QEMU_RESULT ?=
QEMU_NIC ?=
ifeq ($(ARCH),x86_64)
QEMU_SOUND ?= $(if $(and $(filter y,$(CONFIG_MODULE_SB16)),$(filter y,$(CONFIG_MODULE_HDA))),both,$(if $(filter y,$(CONFIG_MODULE_SB16)),sb16,$(if $(filter y,$(CONFIG_MODULE_HDA)),hda,)))
else
QEMU_SOUND ?=
endif
AUDIO_REQUIRES := $(if $(and $(filter y,$(CONFIG_BOOT_SELF_TEST)),$(filter y,$(CONFIG_MODULE_SB16)),$(filter sb16 both,$(QEMU_SOUND))),--require 'SB16_MODULE_OK' --require 'SB16_PCM_OK',) $(if $(and $(filter y,$(CONFIG_BOOT_SELF_TEST)),$(filter y,$(CONFIG_MODULE_HDA)),$(filter hda both,$(QEMU_SOUND))),--require 'HDA_MODULE_OK' --require 'HDA_PCM_OK',)
WITH_ROOTFS ?= 0
ROOTFS_SELFTEST ?= 0
ROOTFS_IMG ?= build/rootfs/fat32.img
# Set ROOTFS_BUILD=0 to package an image produced elsewhere (e.g. tools/bench.py).
ROOTFS_BUILD ?= 1
ROOTFS_MODULE := $(if $(filter 1,$(WITH_ROOTFS)),module_path: boot():/rootfs.img,)
CMDLINE ?=
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct 2>/dev/null || echo 0)
export SOURCE_DATE_EPOCH
P5_DIR := build/p5
P5_ROOTFS := $(P5_DIR)/rootfs.img
P5_FAT := $(P5_DIR)/rootfs.fat
P5_ISO := $(P5_DIR)/SpaceOS9-p5.iso
P5_CMDLINE ?= console=ttyS0 root=/dev/nvme0n1 rootfstype=ext4 init=/sbin/systemg
P5_PROFILE ?= release
ISO_DATE := $(shell date -u -d @$(SOURCE_DATE_EPOCH) +%Y%m%d%H%M%S00 2>/dev/null || echo 1970010100000000)
P5_TRUST_KEY ?= $(if $(SPK_REPO_PUBLIC),$(SPK_REPO_PUBLIC),$(if $(SPK_REPO_KEY),$(patsubst %.key,%.pub,$(SPK_REPO_KEY)),build/keys/repo.pub))
export SPK_REPO_KEY
export SPK_REPO_PUBLIC
export SPK_SECURITY

.PHONY: bench desktop desktop-iso installer-iso desktop-spui desktop-uxconf desktop-apps desktop-store desktop-askpass desktop-spime desktop-browser musl-sysroot desktop-rootfs desktop-run release-try all all-packages kernel modules iso rootfs-image busybox run debug test test-single test-modules test-host test-quota-tree test-sched-model test-subsystem-model test-futex-model test-drm-abi test-nouveau-abi linux-uapi check fmt menuconfig defconfig olddefconfig deps limine clean help packages repo image p5-isos
all: release-try

# Packaging needs the musl target, BusyBox/musl sources and a CA bundle.
# `make all` builds the desktop release candidate. P5 package/image
# verification is explicit: `make packages`, `make repo`, `make image`.
# Use `make desktop`, `make iso`, `make kernel` for narrower builds.
all-packages: packages repo

defconfig:
	kconfig-conf --alldefconfig Kconfig

olddefconfig:
	kconfig-conf --olddefconfig Kconfig

menuconfig:
	kconfig-mconf Kconfig

deps:
	rustup component add rust-src
	rustup target add $(TARGET)
	cargo fetch --target $(TARGET)

modules: deps
	@if [ "$(CONFIG_MODULES)" = "y" ]; then \
	  tools/build_modules.sh "$(ARCH)" "$(MODULE_OUT)" "$(MODULE_LIST)"; \
	else \
	  rm -rf "$(MODULE_OUT)"; \
	  echo "modules disabled by Kconfig"; \
	fi

.PHONY: spfs-tools
spfs-tools:
	CARGO_TARGET_DIR="$(CURDIR)/build/spfs-tools/target" cargo build --release --manifest-path tools/spfs/Cargo.toml
	mkdir -p build/spfs-tools/bin
	cp build/spfs-tools/target/release/mkfs-spfs build/spfs-tools/bin/mkfs.spfs
	cp build/spfs-tools/target/release/fsck-spfs build/spfs-tools/bin/fsck.spfs
	cp build/spfs-tools/target/release/spfs-convert build/spfs-tools/bin/spfs-convert

kernel: deps modules
	@mkdir -p build
	@n=$$(cat build/kernel-build 2>/dev/null || echo 0); \
	n=$$((n + 1)); \
	echo $$n > build/kernel-build; \
	touch src/spk.rs; \
	SPK_BUILD_NUMBER="$$n" \
	SPK_BUILD_TIME="$$(date -u '+%Y-%m-%d %H:%M:%S UTC')" \
	SPK_BUILD_COMMIT="$$(git rev-parse --short HEAD 2>/dev/null || echo unknown)" \
	SPK_BUILD_USER="$$(id -un 2>/dev/null || echo unknown)" \
	SPK_BUILD_HOST="$$(hostname 2>/dev/null || echo unknown)" \
	SPK_BUILD_COMPILER="$$(rustc --version 2>/dev/null || echo rustc)" \
	SPK_MODULE_DIR="$$(pwd)/$(MODULE_OUT)" \
	SPK_KERNEL_ARCH="$(ARCH)" \
	cargo build --target $(TARGET) $(CARGO_PROFILE) $(CARGO_FEATURES) $(BUILD_STD)
	@if [ "$(CONFIG_KALLSYMS)" = "y" ]; then \
	  python3 tools/gen_kallsyms.py "$(KERNEL)" $(if $(filter y,$(CONFIG_KALLSYMS_ALL)),--all,); \
	fi

$(LIMINE_ARCHIVE):
	mkdir -p build/downloads
	python3 tools/download_parallel.py '$(LIMINE_URL)' $@ $(LIMINE_SHA256) --jobs $(DOWNLOAD_JOBS)

$(LIMINE_DIR)/.extracted: $(LIMINE_ARCHIVE)
	printf '%s  %s\n' $(LIMINE_SHA256) $(LIMINE_ARCHIVE) | sha256sum -c -
	mkdir -p $(LIMINE_DIR)
	tar -xzf $< -C $(LIMINE_DIR) --strip-components=1
	touch $@

limine: $(LIMINE_DIR)/.extracted
	$(MAKE) -C $(LIMINE_DIR)

$(LINUX_UAPI_ARCHIVE):
	mkdir -p build/downloads
	python3 tools/download_parallel.py '$(LINUX_UAPI_URL)' $@ $(LINUX_UAPI_SHA256) --jobs $(DOWNLOAD_JOBS)

# headers_install needs only the top Makefile, scripts/, include/, usr/ and
# the host architecture's tree. The sub-make runs without this Makefile's
# MAKEFLAGS so command-line variables such as ARCH= do not leak into Kbuild.
$(LINUX_UAPI_DIR)/.installed: $(LINUX_UAPI_ARCHIVE)
	printf '%s  %s\n' $(LINUX_UAPI_SHA256) $(LINUX_UAPI_ARCHIVE) | sha256sum -c -
	rm -rf $(LINUX_UAPI_DIR)
	mkdir -p $(LINUX_UAPI_DIR)/src
	tar -xJf $< -C $(LINUX_UAPI_DIR)/src --strip-components=1 \
	  linux-$(LINUX_UAPI_VERSION)/Makefile linux-$(LINUX_UAPI_VERSION)/scripts \
	  linux-$(LINUX_UAPI_VERSION)/include linux-$(LINUX_UAPI_VERSION)/usr \
	  linux-$(LINUX_UAPI_VERSION)/arch/$(LINUX_UAPI_ARCH)
	env -u MAKEFLAGS -u MAKEOVERRIDES -u MFLAGS -u MAKELEVEL \
	  make -s -C $(LINUX_UAPI_DIR)/src ARCH=$(LINUX_UAPI_ARCH) \
	  INSTALL_HDR_PATH=$(abspath $(LINUX_UAPI_DIR)) headers_install
	rm -rf $(LINUX_UAPI_DIR)/src
	touch $@

linux-uapi: $(LINUX_UAPI_DIR)/.installed

rootfs-image: modules
	WITH_ROOTFS=$(WITH_ROOTFS) ROOTFS_SELFTEST=$(ROOTFS_SELFTEST) python3 tools/build_rootfs.py

busybox:
	tools/build_busybox.sh

packages: desktop-store desktop-askpass desktop-editor desktop-spime
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" tools/build_packages.sh

repo: packages
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" tools/build_repo.sh

image: repo
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" python3 -I tools/build_p5_image.py --repo build/repo/x86_64 --stage $(P5_DIR)/root --ext4 $(P5_ROOTFS) --fat $(P5_FAT) --trust-key $(P5_TRUST_KEY)
	$(MAKE) iso ARCH=$(ARCH) PROFILE=$(P5_PROFILE) WITH_ROOTFS=1 ROOTFS_BUILD=0 ROOTFS_IMG=$(P5_FAT) ISO=$(P5_ISO) CMDLINE="$(P5_CMDLINE)"

p5-isos: image
	$(MAKE) iso ARCH=$(ARCH) PROFILE=$(P5_PROFILE) WITH_ROOTFS=0 ISO_NO_KERNEL=1 CMDLINE="console=ttyS0 root=/dev/nvme0n1 rootfstype=ext4 init=/sbin/spk-p5-test" ISO=$(P5_DIR)/p5-install.iso
	$(MAKE) iso ARCH=$(ARCH) PROFILE=$(P5_PROFILE) WITH_ROOTFS=1 ISO_NO_KERNEL=1 ROOTFS_BUILD=0 ROOTFS_IMG=$(P5_FAT) CMDLINE="console=ttyS0 init=/sbin/spk-p5-test p5.mode=verify" ISO=$(P5_DIR)/p5-verify.iso

ISO_NO_KERNEL ?= 0
iso: $(if $(filter 1,$(ISO_NO_KERNEL)),limine,kernel limine) $(if $(and $(filter 1,$(WITH_ROOTFS)),$(filter 1,$(ROOTFS_BUILD))),rootfs-image)
	rm -rf $(ISO_ROOT)
	mkdir -p $(ISO_ROOT)/EFI/BOOT $(ISO_ROOT)/boot/limine
	cp $(KERNEL) $(ISO_ROOT)/kernel.elf
	cp $(LIMINE_DIR)/$(EFI) $(ISO_ROOT)/EFI/BOOT/$(EFI)
	$(if $(filter 1,$(WITH_ROOTFS)),cp $(ROOTFS_IMG) $(ISO_ROOT)/rootfs.img,)
	cp $(LIMINE_DIR)/limine-bios.sys $(LIMINE_DIR)/limine-bios-cd.bin $(LIMINE_DIR)/limine-uefi-cd.bin $(ISO_ROOT)/boot/limine/
	$(DTB_CMD)
	CMDLINE="$(CMDLINE)" python3 tools/render_limine.py boot/limine.conf.in $(ISO_ROOT)/limine.conf $(if $(filter y,$(CONFIG_KASLR)),yes,no) '$(DTB_LINE)' '$(ROOTFS_MODULE)'
	find $(ISO_ROOT) -exec touch -h -d @$(SOURCE_DATE_EPOCH) {} +
	xorriso -as mkisofs -R -r -J $(if $(filter x86_64,$(ARCH)),-b boot/limine/limine-bios-cd.bin -no-emul-boot -boot-load-size 4 -boot-info-table,) -hfsplus -apm-block-size 2048 --efi-boot boot/limine/limine-uefi-cd.bin -efi-boot-part --efi-boot-image --protective-msdos-label -o $(ISO) $(ISO_ROOT)
	$(if $(filter x86_64,$(ARCH)),$(LIMINE_DIR)/limine bios-install $(ISO),true)
	@printf 'ISO ready: %s\n' '$(ISO)'

# PID 1 chosen in menuconfig (General setup -> Init system).
INIT_SYSTEM := $(if $(filter y,$(CONFIG_INIT_SYSTEMG)),systemg,systemd)
INIT_CMDLINE_systemd := init=/usr/lib/systemd/systemd systemd.show_status=true systemd.log_target=console systemd.log_level=info
INIT_CMDLINE_systemg := init=/sbin/systemg
export INIT_SYSTEM
DESKTOP_CMDLINE ?= console=tty0 console=ttyS0 root=/dev/nvme0n1 $(INIT_CMDLINE_$(INIT_SYSTEM)) splash
AUDIO_BACKEND ?= alsa
AUDIO_CARD ?= 1
AUDIO_CONFIG := $(OUT)/qemu-asound.conf
DESKTOP_IMAGE := build/rootfs/ext4.img
INSTALLER_DIR := build/installer
INSTALLER_ISO ?= $(INSTALLER_DIR)/SpaceOS-9-Installer-x86_64.iso
INSTALLER_PROFILE ?= release
DESKTOP_DISPLAY ?= gtk,gl=on,zoom-to-fit=off
DESKTOP_GPU ?= virtio-gpu-gl-pci,xres=1280,yres=800

desktop-iso:
	$(MAKE) iso CMDLINE="$(DESKTOP_CMDLINE)" WITH_ROOTFS=0

installer-iso:
	@test "$(ARCH)" = x86_64 || { echo 'installer-iso supports x86_64 UEFI only' >&2; exit 1; }
	@for tool in mkfs.vfat mcopy mmd objcopy xorriso pkg-config fc-match cc; do command -v $$tool >/dev/null || { echo "installer-iso: missing $$tool" >&2; exit 1; }; done
	@pkg-config --exists freetype2 || { echo 'installer-iso: FreeType development files required' >&2; exit 1; }
	@test "$(CONFIG_BOOT_SELF_TEST)" != y || { echo 'installer-iso refuses boot self-tests (which write to test disks)' >&2; exit 1; }
	@test "$(CONFIG_MODULES)$(CONFIG_MODULE_SIMPLEFB)$(CONFIG_MODULE_USB)$(CONFIG_DRM)$(CONFIG_FRAMEBUFFER)$(CONFIG_FAT32)$(CONFIG_EXT4_FS)$(CONFIG_USER_SPACE)$(CONFIG_BLOCK)$(CONFIG_INPUT_EVDEV)" = yyyyyyyyyy || { echo 'installer-iso requires modules, simplefb, USB, DRM, framebuffer, FAT32, ext4, user space, block and evdev' >&2; exit 1; }
	$(MAKE) kernel limine desktop-spui desktop-browser PROFILE=$(INSTALLER_PROFILE)
	tools/build_userland.sh --installer
	python3 tools/build_desktop_rootfs.py --init $(INIT_SYSTEM) --installer-payload --stage $(INSTALLER_DIR)/stage --image $(INSTALLER_DIR)/root.img
	python3 tools/build_installer_iso.py --kernel target/$(TARGET)/$(INSTALLER_PROFILE)/spacekernel --limine $(LIMINE_DIR) --modules $(MODULE_OUT) --installer build/userland/bin/installer --rootfs $(INSTALLER_DIR)/root.img --init '$(INIT_CMDLINE_$(INIT_SYSTEM))' --kaslr $(if $(filter y,$(CONFIG_KASLR)),yes,no) --output $(INSTALLER_ISO)

# The shell, the configuration services and the applications are separate programs.
desktop-spui: desktop-uxconf desktop-apps
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/desktop/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

desktop-uxconf:
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/uxconf/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

desktop-apps:
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/apps/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release --workspace

# The input method is its own package too; the image ships no spimed.
desktop-spime:
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/spimed/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

# The store, askpass helper, and SpaceEditor ship as their own packages, not inside the base image.
desktop-store:
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/store/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

desktop-askpass:
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/askpass/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

desktop-editor:
	cd /tmp && RUSTUP_TOOLCHAIN=nightly-2026-05-24 cargo build --manifest-path "$(CURDIR)/user/editor/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

musl-sysroot:
	python3 tools/ensure_musl_sysroot.py

desktop-browser: musl-sysroot
	cd /tmp && \
	CC_x86_64_unknown_linux_musl=clang \
	AR_x86_64_unknown_linux_musl=ar \
	CFLAGS_x86_64_unknown_linux_musl="--target=x86_64-linux-musl --sysroot=$(CURDIR)/build/musl-sysroot -isystem $(CURDIR)/build/musl-sysroot/usr/include -fPIC" \
	RUSTUP_TOOLCHAIN=nightly-2026-05-24 \
	cargo build --manifest-path "$(CURDIR)/user/browser/Cargo.toml" --target x86_64-unknown-linux-musl --target-dir "$(CURDIR)/target" --release

desktop-rootfs: desktop-spui desktop-browser modules
	tools/build_userland.sh
	python3 tools/build_desktop_rootfs.py --init $(INIT_SYSTEM)

desktop: desktop-iso desktop-rootfs

$(AUDIO_CONFIG):
	@mkdir -p $(dir $@)
	@printf 'pcm.!default {\n    type hw\n    card $(AUDIO_CARD)\n    device 0\n}\nctl.!default {\n    type hw\n    card $(AUDIO_CARD)\n}\n' > $@

desktop-run: release-try $(AUDIO_CONFIG)
	ALSA_CONFIG_PATH=$(AUDIO_CONFIG) qemu-system-x86_64 -enable-kvm -cpu host -machine q35 -m 4096 -smp $(CPUS) -serial stdio -monitor none -no-reboot -vga none -display $(DESKTOP_DISPLAY) -device $(DESKTOP_GPU) -device virtio-tablet-pci -device virtio-keyboard-pci -nic $(or $(QEMU_NIC),user,model=e1000e) -drive file=$(DESKTOP_IMAGE),if=none,id=root,format=raw -device nvme,serial=SPROOT,drive=root -drive if=pflash,format=raw,readonly=on,file=$(FIRMWARE) -audiodev $(AUDIO_BACKEND),id=snd0 -device intel-hda -device hda-duplex,audiodev=snd0 -device sb16,audiodev=snd0 -cdrom $(RELEASE_TRY)

# Reproducible release candidate requested by the release checklist.  The ISO
# boots the release kernel; the matching desktop rootfs is build/rootfs/ext4.img.
RELEASE_TRY := build/spacekernel-release-try.iso

release-try: repo
	$(MAKE) desktop PROFILE=release ARCH=x86_64
	SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" python3 -I tools/overlay_p5_packages.py 		--stage build/rootfs/stage 		--local-repo build/repo/x86_64 		--trust-key packages/keys/ed25519:b4280a08406a53c5.pub 		--epoch $(SOURCE_DATE_EPOCH)
	python3 tools/build_desktop_rootfs.py --reuse-stage --image build/rootfs/ext4.img --init $(INIT_SYSTEM)
	cp build/x86_64/release/SpaceKernel-x86_64.iso $(RELEASE_TRY)
	cp build/rootfs/ext4.img build/spacekernel-release-try-rootfs.img
	@printf 'Release image ready: %s\n' '$(RELEASE_TRY)'
	@printf 'Release rootfs ready: build/spacekernel-release-try-rootfs.img\n'

DISK_DIR := build/disks
QEMU_STORAGE_FLAGS := -drive file=$(DISK_DIR)/nvme.img,if=none,id=nvme0,format=raw -device nvme,serial=SKNVME01,drive=nvme0 -device ich9-ahci,id=ahci0 -drive file=$(DISK_DIR)/sata.img,if=none,id=sata0,format=raw -device ide-hd,drive=sata0,bus=ahci0.0 $(if $(filter x86_64,$(ARCH)),-device piix3-ide,id=ide0 -drive file=$(DISK_DIR)/ide.img,if=none,id=pata0,format=raw -device ide-hd,drive=pata0,bus=ide0.0,)

disks:
	mkdir -p $(DISK_DIR)
	@for img in nvme.img sata.img ide.img; do \
	  [ -f $(DISK_DIR)/$$img ] || truncate -s 4M $(DISK_DIR)/$$img; \
	done

run: iso disks
	$(QEMU) $(QEMU_FLAGS) $(QEMU_STORAGE_FLAGS) -display gtk -drive if=pflash,format=raw,readonly=on,file=$(FIRMWARE) -cdrom $(ISO)

debug: iso disks
	$(QEMU) $(QEMU_FLAGS) $(QEMU_STORAGE_FLAGS) -display gtk -S -s -drive if=pflash,format=raw,readonly=on,file=$(FIRMWARE) -cdrom $(ISO)

test-sched-model:
	mkdir -p build
	rustc --edition=2024 --test tools/sched_model_test.rs -o build/sched-model-test
	build/sched-model-test

test-subsystem-model:
	mkdir -p build
	rustc --edition=2024 --test tools/subsystem_model_test.rs -o build/subsystem-model-test
	build/subsystem-model-test

test-futex-model:
	mkdir -p build
	rustc --edition=2024 --test tools/futex_model_test.rs -o build/futex-model-test
	build/futex-model-test

test-drm-abi: $(LINUX_UAPI_DIR)/.installed
	mkdir -p build
	gcc -I$(LINUX_UAPI_DIR)/include tools/drm_abi_probe.c -o build/drm-abi-probe
	build/drm-abi-probe > build/drm-abi-probe.out
	python3 tools/check_drm_abi.py build/drm-abi-probe.out

test-nouveau-abi: $(LINUX_UAPI_DIR)/.installed
	mkdir -p build
	gcc -I$(LINUX_UAPI_DIR)/include tools/nouveau_abi_probe.c -o build/nouveau-abi-probe
	build/nouveau-abi-probe > build/nouveau-abi-probe.out
	python3 tools/check_nouveau_abi.py build/nouveau-abi-probe.out

# Boot a release kernel with spbench as PID 1 and print BENCH results.
bench:
	python3 tools/bench.py --arch $(ARCH) --cpus $(CPUS)

test-quota-tree:
	mkdir -p build
	rustc --edition=2024 --test tools/quota_tree_test.rs -o build/quota-tree-test
	build/quota-tree-test

test-panic-qr:
	mkdir -p build
	rustc --edition=2024 --test tools/panic_qr_test.rs -o build/panic-qr-test
	build/panic-qr-test

# Crash the self-test kernel in every way it has to report.
test-panic: iso
	python3 tools/panic_test.py $(ARCH) $(ISO_ROOT) $(FIRMWARE) --cpus $(CPUS) --memory $(MEMORY_MIB) --machine '$(MACHINE)'

test-host: test-panic-qr test-quota-tree test-sched-model test-subsystem-model test-futex-model test-drm-abi test-nouveau-abi

test-single: iso
	python3 tools/check_no_simd.py $(ARCH) $(KERNEL)
	python3 tools/qemu_test.py $(ARCH) $(ISO) $(FIRMWARE) $(CPUS) $(MEMORY_MIB) --machine '$(MACHINE)' $(if $(strip $(QEMU_CPU)),--cpu $(word 2,$(QEMU_CPU)),) $(if $(filter y,$(CONFIG_BOOT_SELF_TEST)),--require 'SELFTEST_OK' --require 'BOOT_OK',) $(if $(and $(filter y,$(CONFIG_BOOT_SELF_TEST)),$(filter y,$(CONFIG_MODULES)),$(filter y,$(CONFIG_MODULE_HELLO))),--require 'HELLO_MODULE_OK',) $(if $(filter x86_64,$(ARCH)),--gpu venus,) --online-cpus $(CPUS) $(if $(QEMU_NIC),--nic '$(QEMU_NIC)',) $(if $(QEMU_SOUND),--sound '$(QEMU_SOUND)',) $(AUDIO_REQUIRES) $(if $(and $(filter y,$(CONFIG_BOOT_SELF_TEST)),$(filter y,$(CONFIG_MODULE_USB))),--usb,) $(if $(QEMU_RESULT),--result '$(QEMU_RESULT)',)

test-modules: iso
	@if [ "$(CONFIG_MODULES)" != "y" ] || [ "$(CONFIG_MODULE_HELLO)" != "y" ]; then \
	  echo "test-modules requires CONFIG_MODULES=y and CONFIG_MODULE_HELLO=y" >&2; \
	  exit 1; \
	fi
	python3 tools/qemu_test.py $(ARCH) $(ISO) $(FIRMWARE) $(CPUS) $(MEMORY_MIB) --machine '$(MACHINE)' $(if $(strip $(QEMU_CPU)),--cpu $(word 2,$(QEMU_CPU)),) --require 'HELLO_MODULE_OK' --online-cpus $(CPUS) $(if $(QEMU_RESULT),--result '$(QEMU_RESULT)',)

ifeq ($(origin ARCH),command line)
test: test-single
else
test:
	@python3 tools/test_matrix.py
endif

check:
	cargo fmt --all -- --check
	@for target in x86_64-unknown-none aarch64-unknown-none-softfloat riscv64imac-unknown-none-elf; do \
	  rustup target add $$target && cargo check --target $$target --all-features $(BUILD_STD) || exit 1; \
	done

fmt:
	cargo fmt --all

clean:
	cargo clean
	rm -rf build

help:
	@printf '%s\n' \
	  'make menuconfig   Configure architecture, drivers, modules and QEMU' \
	  'make defconfig    Restore checked-in Kconfig defaults' \
	  'make             Desktop release candidate (release-try)' \
	  'make desktop     Build desktop ISO and rootfs only' \
	  'make installer-iso Build native x86_64 UEFI installer ISO (build/installer/)' \
	  'make run         Boot ISO in QEMU' \
	  'make debug       Start QEMU paused with GDB port 1234' \
	  'make test        Host model checks + x86_64/aarch64/riscv64 boot matrix' \
	  'make test ARCH=  Single-architecture boot smoke test' \
	  'make check       Format and check all target architectures' \
	  'make spfs-tools  Build mkfs.spfs, fsck.spfs and the Linux ext4 converter' \
	  'make packages    Build reproducible .spk packages' \
	  'make repo        Build and sign the local repository' \
	  'make image       Build the P5 package/image verification rootfs' \
	  'make release-try Build release desktop ISO at build/spacekernel-release-try.iso'

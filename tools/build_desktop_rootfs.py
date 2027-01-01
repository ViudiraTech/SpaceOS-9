#!/usr/bin/env python3
#
#       tools/build_desktop_rootfs.py
#       Assemble the ext4 desktop root image from Alpine and SpaceOS userland
#
#       2026/10/30 By JiTianYu391
#       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
#

"""Build build/rootfs/ext4.img.

Alpine packages supply the C userland (musl, BusyBox, Xorg and its libraries).
SpaceOS supplies init, session and desktop programs. Packages are fetched at
build time and verified against the repository index, so this repository never
contains third-party binaries. APKINDEX signatures are not re-verified here:
the index comes over HTTPS from the release mirror and pins each package by
its SHA-1 control checksum and size.
"""

import argparse
import base64
import gzip
import hashlib
import io
import json
import os
import pathlib
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
BUILD = ROOT / "build" / "rootfs"
CACHE = ROOT / "build" / "downloads" / "alpine"
ARCH_CACHE = ROOT / "build" / "downloads" / "arch"
STAGE = BUILD / "stage"
IMAGE = BUILD / "ext4.img"
ROOT_FSTAB = "/dev/nvme0n1 / ext4 defaults 0 1\n"
USERLAND = ROOT / "build" / "userland" / "bin"
# PID 1 the image is built for (Kconfig INIT_SYSTEMD / INIT_SYSTEMG).
INIT_SYSTEM = os.environ.get("INIT_SYSTEM", "systemd")

ALPINE_RELEASE = "v3.24"
MIRROR = f"https://dl-cdn.alpinelinux.org/alpine/{ALPINE_RELEASE}"
REPOSITORIES = ("main", "community")

ARCH_REPOS = ("core", "extra")
ARCH_MIRRORS = tuple(
    dict.fromkeys(
        [
            os.environ.get(
                "ARCH_MIRROR", "https://mirrors.tuna.tsinghua.edu.cn/archlinux"
            ).rstrip("/"),
            "https://geo.mirror.pkgbuild.com",
        ]
    )
)
ARCH_PACKAGES = [
    "filesystem",
    "glibc",
    "gcc-libs",
    "bash",
    "coreutils",
    "util-linux",
    "procps-ng",
    "shadow",
    "systemd",
    "systemd-sysvcompat",
    "dbus-broker",
    "dbus-broker-units",
    "kmod",
    "iproute2",
    "iputils",
    "findutils",
    "gawk",
    "grep",
    "sed",
    "gzip",
    "tar",
    "diffutils",
    "less",
    "which",
    "file",
    "nano",
    "sudo",
    "opendoas",
    "tzdata",
    "ca-certificates",
    "pacman",
    "archlinux-keyring",
    "iana-etc",
    "ncurses",
    "readline",
    "zlib",
    "zstd",
    "openssl",
    "psmisc",
    "xorg-server",
    "xf86-input-libinput",
    "xf86-input-evdev",
    "xkeyboard-config",
    "xorg-xkbcomp",
    "xorg-setxkbmap",
    "xorg-fonts-misc",
    "xorg-fonts-alias-misc",
    "xterm",
    "xorg-xrandr",
    "xorg-xdpyinfo",
    "xorg-xset",
    "xorg-xsetroot",
    "xorg-xprop",
    "ttf-dejavu",
    "noto-fonts-cjk",
    "breeze-cursors",
    "mesa",
    "htop",
    "tree",
    "fastfetch",
]
# Optional desktop environments and applications (--extras). GNOME 51 and
# Plasma 6.8 are Wayland-only: mutter and kwin_wayland drive KMS directly and
# take the DRM and evdev devices from logind, so these sets need no Xorg.
EXTRA_SETS = {
    "gnome": [
        "gnome-shell", "gnome-session", "gnome-settings-daemon", "gnome-control-center",
        "gnome-console", "nautilus", "xdg-desktop-portal-gnome", "xorg-xwayland", "gdm",
    ],
    "kde": [
        "plasma-desktop", "plasma-workspace", "kwin", "konsole", "dolphin",
        "xdg-desktop-portal-kde", "breeze", "xorg-xwayland", "sddm",
    ],
    "chromium": ["chromium"],
    "vscode": ["code"],
    "venus": ["vulkan-icd-loader", "vulkan-tools", "libxshmfence", "wayland"],
}
ARCH_PROVIDER_PREFERENCE = {
    "dbus-units": "dbus-broker-units",
    "init-system": "systemd-sysvcompat",
    "sh": "bash",
    "awk": "gawk",
    "libgl": "mesa",
    "opengl-driver": "mesa",
    "ttf-font": "ttf-dejavu",
    "emoji-font": "ttf-dejavu",
    "libudev": "systemd-libs",
    "udev": "systemd",
    "libsystemd": "systemd-libs",
    "libnss_systemd": "systemd",
    "libpam": "pam",
    "ca-certificates-provider": "ca-certificates-utils",
    "cron": "systemd",
    "default-cursors": "breeze-cursors",
    "libdbus-1.so": "dbus",
    "libudev.so": "systemd-libs",
    "libsystemd.so": "systemd-libs",
    # Choices pacman would ask about when pulling in GNOME, Plasma or Electron.
    "phonon-qt6-backend": "phonon-qt6-vlc",
    "qt6-multimedia-backend": "qt6-multimedia-ffmpeg",
    "jack": "pipewire-jack",
    "pipewire-session-manager": "wireplumber",
}
SYSTEMD_MASKED_UNITS = (
    "dev-hugepages.mount",
    "dev-mqueue.mount",
    "sys-kernel-config.mount",
    "sys-kernel-debug.mount",
    "sys-kernel-tracing.mount",
    "sys-fs-fuse-connections.mount",
    "proc-sys-fs-binfmt_misc.automount",
    "systemd-binfmt.service",
    "systemd-modules-load.service",
    "kmod-static-nodes.service",
    "systemd-hwdb-update.service",
    "systemd-firstboot.service",
    "var-lib-machines.mount",
    "dm-event.socket",
)

# Roots of the package closure. libudev-zero provides libudev without a daemon,
# so it replaces eudev-libs as the provider of so:libudev.so.1.
PACKAGES = [
    "alpine-baselayout-data",
    "musl",
    "busybox",
    "busybox-suid",
    "doas",
    "xorg-server",
    "xf86-input-libinput",
    "xf86-input-evdev",
    "xkeyboard-config",
    "xkbcomp",
    "setxkbmap",
    "font-misc-misc",
    "font-cursor-misc",
    "libudev-zero",
    "xterm",
    "xrandr",
    "xdpyinfo",
    "xset",
    "xsetroot",
    "xprop",
    "font-dejavu",
    "font-noto-cjk",
    "breeze-cursors",
    "tzdata",
    "file",
    "htop",
    "nano",
    "tree",
    "fastfetch",
]
WALLPAPERS = (
    (
        "alpine-peaks.jpg",
        "https://images.unsplash.com/photo-1464822759023-fed622ff2c3b?w=1920&h=1200&fit=crop&fm=jpg&q=85",
    ),
    (
        "misty-pines.jpg",
        "https://images.unsplash.com/photo-1506744038136-46273834b3fb?w=1920&h=1200&fit=crop&fm=jpg&q=85",
    ),
    (
        "coastal-horizon.jpg",
        "https://images.unsplash.com/photo-1589969047472-e0a396a46418?w=1920&h=1200&fit=crop&fm=jpg&q=85",
    ),
    (
        "emerald-forest.jpg",
        "https://images.unsplash.com/photo-1690818724100-79eb61f715f6?w=1920&h=1200&fit=crop&fm=jpg&q=85",
    ),
)
BREEZE_ICONS = {
    "terminal": "usr/share/icons/breeze/apps/48/utilities-terminal.svg",
    "files": "usr/share/icons/breeze/apps/48/system-file-manager.svg",
    "editor": "usr/share/icons/breeze/apps/48/accessories-text-editor.svg",
    "settings": "usr/share/icons/breeze/apps/48/preferences-system.svg",
    "calculator": "usr/share/icons/breeze/apps/48/accessories-calculator.svg",
    "monitor": "usr/share/icons/breeze/apps/48/utilities-system-monitor.svg",
    "image-viewer": "usr/share/icons/breeze/apps/48/gwenview.svg",
    "music": "usr/share/icons/breeze/mimetypes/32/audio-mp3.svg",
    "help": "usr/share/icons/breeze/apps/48/help-browser.svg",
    "login": "usr/share/icons/breeze/preferences/32/preferences-system-login.svg",
    "notify": "usr/share/icons/breeze/preferences/32/preferences-desktop-notification-bell.svg",
    "appearance": "usr/share/icons/breeze/preferences/32/preferences-desktop-theme-global.svg",
    "network": "usr/share/icons/breeze/preferences/32/preferences-system-network.svg",
    "network-wired": "usr/share/icons/breeze/status/22/network-wired-activated.svg",
    "network-offline": "usr/share/icons/breeze/status/22/network-wired-disconnected.svg",
    "wallpaper": "usr/share/icons/breeze/preferences/32/preferences-desktop-wallpaper.svg",
    "panel": "usr/share/icons/breeze/preferences/32/preferences-desktop-plasma.svg",
    "windows": "usr/share/icons/breeze/preferences/32/preferences-system-windows.svg",
    "display": "usr/share/icons/breeze/preferences/32/preferences-desktop-display.svg",
    "peripherals": "usr/share/icons/breeze/preferences/32/preferences-desktop-peripherals.svg",
    "applications": "usr/share/icons/breeze/preferences/32/preferences-desktop-default-applications.svg",
    "datetime": "usr/share/icons/breeze/preferences/32/preferences-system-time.svg",
    "about": "usr/share/icons/breeze/actions/32/help-about.svg",
    "folder": "usr/share/icons/breeze/places/32/folder.svg",
    "folder-large": "usr/share/icons/breeze/places/64/folder.svg",
    "user-home": "usr/share/icons/breeze/places/32/user-home.svg",
    "folder-root": "usr/share/icons/breeze/places/32/folder-root.svg",
    "folder-documents": "usr/share/icons/breeze/places/32/folder-documents.svg",
    "folder-temp": "usr/share/icons/breeze/places/32/folder-temp.svg",
    "folder-script": "usr/share/icons/breeze/places/32/folder-script.svg",
    "file-text": "usr/share/icons/breeze/mimetypes/32/text-plain.svg",
    "file-rust": "usr/share/icons/breeze/mimetypes/32/text-x-rust.svg",
    "file-c": "usr/share/icons/breeze/mimetypes/32/text-x-csrc.svg",
    "file-script": "usr/share/icons/breeze/mimetypes/32/text-x-script.svg",
    "file-exec": "usr/share/icons/breeze/mimetypes/32/application-x-executable.svg",
    "file-bin": "usr/share/icons/breeze/mimetypes/32/application-octet-stream.svg",
    "file-image": "usr/share/icons/breeze/mimetypes/32/image-x-generic.svg",
    "search": "usr/share/icons/breeze/actions/22/edit-find.svg",
    "save": "usr/share/icons/breeze/actions/22/document-save.svg",
    "new-file": "usr/share/icons/breeze/actions/22/document-new.svg",
    "new-folder": "usr/share/icons/breeze/actions/22/folder-new.svg",
    "refresh": "usr/share/icons/breeze/actions/22/view-refresh.svg",
    "go-up": "usr/share/icons/breeze/actions/22/go-up.svg",
    "go-back": "usr/share/icons/breeze/actions/22/go-previous.svg",
    "go-home": "usr/share/icons/breeze/actions/22/go-home.svg",
    "logout": "usr/share/icons/breeze/actions/22/system-log-out.svg",
    "shutdown": "usr/share/icons/breeze/actions/22/system-shutdown.svg",
    "bell": "usr/share/icons/breeze/actions/22/notifications.svg",
    "bell-active": "usr/share/icons/breeze/actions/22/notification-active.svg",
    "info": "usr/share/icons/breeze/actions/22/help-about.svg",
    "sound": "usr/share/icons/breeze/preferences/32/preferences-desktop-sound.svg",
    "audio-volume-muted": "usr/share/icons/breeze/status/22/audio-volume-muted.svg",
    "audio-volume-low": "usr/share/icons/breeze/status/22/audio-volume-low.svg",
    "audio-volume-medium": "usr/share/icons/breeze/status/22/audio-volume-medium.svg",
    "audio-volume-high": "usr/share/icons/breeze/status/22/audio-volume-high.svg",
}
PROVIDER_PREFERENCE = {
    "so:libudev.so.1": "libudev-zero",
    "udev": "libudev-zero",
}
# Features the kernel driver supports. dir_index is off because modifying a
# hashed directory is not implemented; see src/vfs/ext4/mod.rs.
EXT4_FEATURES = (
    "has_journal,extent,huge_file,flex_bg,metadata_csum,metadata_csum_seed,64bit,"
    "dir_nlink,extra_isize,^orphan_file,^resize_inode,^dir_index"
)


ROOT_PREFIX: list[str] | None = None


def root_wrapper() -> list[str]:
    """Run image-building helpers with uid 0 without requiring host root."""
    global ROOT_PREFIX
    if ROOT_PREFIX is None:
        if os.geteuid() == 0:
            ROOT_PREFIX = []
        else:
            for candidate in (["fakeroot"], ["unshare", "-r"]):
                if shutil.which(candidate[0]) and subprocess.run(
                    candidate + ["true"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
                ).returncode == 0:
                    ROOT_PREFIX = candidate
                    break
            else:
                raise SystemExit("image ownership requires root, fakeroot or unshare -r")
    return ROOT_PREFIX


def log(message: str) -> None:
    print(f"[rootfs] {message}", flush=True)


def fetch(url: str, path: pathlib.Path) -> None:
    if path.exists():
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".part")
    with urllib.request.urlopen(url, timeout=120) as response, open(temporary, "wb") as out:
        shutil.copyfileobj(response, out)
    temporary.rename(path)


def parse_index(data: bytes, repository: str) -> list[dict]:
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        text = archive.extractfile("APKINDEX").read().decode("utf-8", "replace")
    packages = []
    for block in text.split("\n\n"):
        record = {"repository": repository}
        for line in block.splitlines():
            if line[1:2] == ":":
                record[line[0]] = line[2:]
        if "P" in record:
            packages.append(record)
    return packages


def load_indexes() -> tuple[dict, dict]:
    packages: dict[str, dict] = {}
    providers: dict[str, list[str]] = {}
    for repository in REPOSITORIES:
        path = CACHE / f"APKINDEX-{ALPINE_RELEASE}-{repository}.tar.gz"
        fetch(f"{MIRROR}/{repository}/x86_64/APKINDEX.tar.gz", path)
        for record in parse_index(path.read_bytes(), repository):
            packages[record["P"]] = record
            providers.setdefault(record["P"], []).append(record["P"])
            for item in record.get("p", "").split():
                providers.setdefault(item.split("=")[0], []).append(record["P"])
    return packages, providers


def clean_dependency(name: str) -> str:
    for separator in "<>=~":
        name = name.split(separator)[0]
    return name


def resolve(packages: dict, providers: dict) -> dict[str, dict]:
    selected: dict[str, dict] = {}
    pending = list(PACKAGES)
    while pending:
        name = clean_dependency(pending.pop())
        if name.startswith("!"):
            continue
        preferred = PROVIDER_PREFERENCE.get(name)
        if preferred:
            target = preferred
        elif name in packages:
            target = name
        elif providers.get(name):
            target = sorted(providers[name])[0]
        else:
            raise SystemExit(f"unresolvable dependency: {name}")
        if target in selected:
            continue
        record = packages[target]
        selected[target] = record
        pending.extend(record.get("D", "").split())
    return selected


def download(record: dict) -> pathlib.Path:
    name = f"{record['P']}-{record['V']}.apk"
    path = CACHE / "packages" / name
    fetch(f"{MIRROR}/{record['repository']}/x86_64/{name}", path)
    size = int(record["S"])
    if path.stat().st_size != size:
        path.unlink()
        raise SystemExit(f"{name}: size mismatch")
    # C: is "Q1" + base64(SHA-1 of the control tar segment).
    expected = base64.b64decode(record["C"][2:])
    payload = path.read_bytes()
    segments = split_gzip_members(payload)
    control = segments[1] if len(segments) == 3 else segments[0]
    if hashlib.sha1(control).digest() != expected:
        path.unlink()
        raise SystemExit(f"{name}: control checksum mismatch")
    return path


def split_gzip_members(payload: bytes) -> list[bytes]:
    """Split an apk (concatenated gzip streams) into raw member bytes."""
    import zlib

    members = []
    offset = 0
    while offset < len(payload):
        decompressor = zlib.decompressobj(zlib.MAX_WBITS | 16)
        decompressor.decompress(payload[offset:])
        consumed = len(payload) - offset - len(decompressor.unused_data)
        members.append(payload[offset : offset + consumed])
        offset += consumed
    return members


def safe_member(member: tarfile.TarInfo) -> bool:
    name = member.name
    if name.startswith(".") and "/" not in name:
        return False
    if name.startswith("/") or ".." in pathlib.PurePosixPath(name).parts:
        raise SystemExit(f"unsafe archive member: {name}")
    if member.issym() or member.islnk():
        if member.islnk() and (member.linkname.startswith("/") or ".." in member.linkname):
            raise SystemExit(f"unsafe hard link: {name}")
    return True


def extract(path: pathlib.Path) -> None:
    payload = path.read_bytes()
    data = split_gzip_members(payload)[-1]
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive:
            if not safe_member(member):
                continue
            target = STAGE / member.name
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
                os.chmod(target, member.mode | 0o700)
                continue
            target.parent.mkdir(parents=True, exist_ok=True)
            if target.exists() or target.is_symlink():
                if target.is_dir() and not target.is_symlink():
                    continue
                target.unlink()
            if member.issym():
                os.symlink(member.linkname, target)
            elif member.islnk():
                os.link(STAGE / member.linkname, target)
            elif member.isfile():
                with archive.extractfile(member) as source, open(target, "wb") as out:
                    shutil.copyfileobj(source, out)
                os.chmod(target, (member.mode & 0o7777) | 0o600)
            # Device nodes come from devtmpfs at runtime.


def write(path: str, content: str, mode: int = 0o644) -> None:
    target = STAGE / path.lstrip("/")
    target.parent.mkdir(parents=True, exist_ok=True)
    if target.exists() or target.is_symlink():
        target.unlink()
    target.write_text(content)
    os.chmod(target, mode)


def install_binary(source: pathlib.Path, destination: str, mode: int = 0o755) -> None:
    target = STAGE / destination.lstrip("/")
    target.parent.mkdir(parents=True, exist_ok=True)
    if target.exists() or target.is_symlink():
        target.unlink()
    shutil.copy2(source, target)
    os.chmod(target, mode)


def busybox_links() -> None:
    """Replace apk's post-install trigger: every applet links to BusyBox."""
    binary = STAGE / "bin" / "busybox"
    if not binary.exists():
        return
    os.chmod(binary, 0o755)
    host_list = subprocess.run(
        ["strings", "-n", "2", str(binary)], check=True, capture_output=True, text=True
    ).stdout
    # Applet names are stored in a NUL separated table beginning at "[".
    known = (
        "ash sh cat cp mv rm ls ln mkdir rmdir touch echo printf grep sed awk head tail wc "
        "sort uniq cut tr tee find xargs ps kill sleep usleep uname id whoami date env true false "
        "clear reset stty tty hostname df du free mount umount dmesg top ping ip ifconfig route netstat nslookup wget mknod chmod "
        "chown basename dirname readlink realpath which test expr seq sync vi more less "
        "gzip gunzip tar poweroff reboot halt base64 cmp dd md5sum sha256sum strings nproc diff "
        "login getty nologin su passwd vlock adduser addgroup chpasswd"
    ).split()
    suid = {"su", "passwd"}
    bbsuid = STAGE / "bin" / "bbsuid"
    for name in known:
        if name not in host_list and name not in ("sh", "ash"):
            continue
        link = STAGE / "bin" / name
        if link.exists() or link.is_symlink():
            continue
        if name in suid and bbsuid.exists():
            os.chmod(bbsuid, 0o4755)
            link.symlink_to("/bin/bbsuid")
        else:
            link.symlink_to("/bin/busybox")


def ensure_cached_package(pkg_name: str) -> pathlib.Path:
    matches = sorted((CACHE / "packages").glob(f"{pkg_name}-[0-9]*.apk"))
    if matches:
        return matches[-1]
    packages, _ = load_indexes()
    if pkg_name not in packages:
        raise SystemExit(f"package not found in Alpine index: {pkg_name}")
    return download(packages[pkg_name])


def resolve_tar_symlink(names: dict[str, tarfile.TarInfo], start: str) -> tarfile.TarInfo:
    cur = start
    for _ in range(12):
        member = names.get(cur)
        if member is None:
            raise SystemExit(f"missing breeze icon member: {start} (at {cur})")
        if not member.issym():
            return member
        joined = pathlib.PurePosixPath(cur).parent.joinpath(member.linkname)
        parts: list[str] = []
        for part in joined.parts:
            if part == "..":
                if parts:
                    parts.pop()
            elif part != ".":
                parts.append(part)
        cur = "/".join(parts)
    raise SystemExit(f"symlink loop in breeze-icons: {start}")


WALLPAPER_PALETTES = {
    "alpine-peaks.jpg": ((18, 32, 62), (118, 158, 206), (26, 38, 60)),
    "misty-pines.jpg": ((22, 42, 48), (124, 162, 168), (20, 36, 38)),
    "coastal-horizon.jpg": ((16, 48, 82), (138, 188, 218), (24, 62, 92)),
    "emerald-forest.jpg": ((16, 44, 30), (96, 152, 112), (14, 34, 22)),
}


def generate_fallback_wallpaper(filename: str, dest: pathlib.Path) -> None:
    """Generate a 1920x1200 themed gradient JPEG when remote fetch fails."""
    width, height = 1920, 1200
    top, mid, ridge = WALLPAPER_PALETTES.get(
        filename, ((20, 36, 64), (110, 150, 195), (24, 36, 56))
    )
    temp = dest.with_suffix(".jpg.part")
    try:
        from PIL import Image, ImageDraw

        img = Image.new("RGB", (width, height))
        draw = ImageDraw.Draw(img)
        for y in range(height):
            t = y / (height - 1)
            color = tuple(int(top[i] * (1.0 - t) + mid[i] * t) for i in range(3))
            draw.line([(0, y), (width, y)], fill=color)
        horizon_y = int(height * 0.68)
        points = [
            (0, height),
            (0, horizon_y + 80),
            (int(width * 0.18), horizon_y - 60),
            (int(width * 0.36), horizon_y + 40),
            (int(width * 0.56), horizon_y - 110),
            (int(width * 0.78), horizon_y + 20),
            (width, horizon_y - 45),
            (width, height),
        ]
        draw.polygon(points, fill=ridge)
        img.save(temp, format="JPEG", quality=90)
        temp.rename(dest)
        return
    except ImportError:
        pass

    # Fallback without Pillow: write a PPM gradient and convert via ppmtojpeg or convert.
    ppm_temp = dest.with_suffix(".ppm.part")
    rows = []
    for y in range(height):
        t = y / (height - 1)
        rgb = bytes(int(top[i] * (1.0 - t) + mid[i] * t) for i in range(3))
        rows.append(rgb * width)
    ppm_temp.write_bytes(f"P6\n{width} {height}\n255\n".encode("ascii") + b"".join(rows))
    try:
        if shutil.which("ppmtojpeg"):
            with open(ppm_temp, "rb") as src, open(temp, "wb") as out:
                subprocess.run(["ppmtojpeg", "-quality=90"], stdin=src, stdout=out, check=True)
        elif shutil.which("convert"):
            subprocess.run(["convert", str(ppm_temp), "-quality", "90", str(temp)], check=True)
        else:
            raise SystemExit(
                f"failed to fetch {filename} and no JPEG encoder (PIL, ppmtojpeg, convert) available"
            )
    finally:
        ppm_temp.unlink(missing_ok=True)
    temp.rename(dest)


def fetch_arch(
    rel_url: str, path: pathlib.Path, refresh: bool = False, *, size: int = 0
) -> None:
    if path.exists() and not refresh:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".part")
    last_err: Exception | None = None
    for mirror in ARCH_MIRRORS:
        url = f"{mirror}/{rel_url.lstrip('/')}"
        log(f"downloading {url}")
        try:
            # Limit idle socket time, not the duration of a large transfer.
            with urllib.request.urlopen(url, timeout=45) as response, open(temporary, "wb") as out:
                length = response.headers.get("Content-Length")
                expected = int(length) if length is not None else size
                started = last = time.monotonic()
                # read1 returns available data even on a slow connection.
                while chunk := response.read1(256 * 1024):
                    out.write(chunk)
                    now = time.monotonic()
                    if now - last >= 5:
                        received = out.tell()
                        progress = f"{received / 1048576:.1f} MiB"
                        if expected:
                            progress += f" / {expected / 1048576:.1f} MiB ({received / expected:.0%})"
                        speed = received / (now - started) / 1024
                        log(f"{path.name}: {progress}, {speed:.0f} KiB/s")
                        last = now
                # A mirror that closes early leaves a short file and no error.
                if (length is not None or size) and out.tell() != expected:
                    raise OSError(f"short read: {out.tell()} of {expected} bytes")
            temporary.rename(path)
            return
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            temporary.unlink(missing_ok=True)
            last_err = exc
            log(f"warning: mirror failed for {url}: {exc}")
    raise SystemExit(f"failed to fetch {rel_url} from Arch mirrors: {last_err}")


def parse_arch_desc(text: str, repository: str) -> dict:
    record: dict = {"repository": repository}
    key: str | None = None
    values: list[str] = []
    for line in text.splitlines():
        if line.startswith("%") and line.endswith("%") and len(line) > 2:
            if key is not None:
                record[key] = values
            key = line[1:-1]
            values = []
        elif line == "":
            if key is not None:
                record[key] = values
                key = None
                values = []
        elif key is not None:
            values.append(line)
    if key is not None:
        record[key] = values
    return record


def arch_first(record: dict, key: str, default: str = "") -> str:
    vals = record.get(key)
    return vals[0] if vals else default


def load_arch_indexes(refresh: bool = False) -> tuple[dict[str, dict], dict[str, list[str]]]:
    """Read the repository databases; refresh re-downloads them like pacman -Sy."""
    packages: dict[str, dict] = {}
    providers: dict[str, list[str]] = {}
    for repo in ARCH_REPOS:
        db_path = ARCH_CACHE / f"{repo}.db"
        fetch_arch(f"{repo}/os/x86_64/{repo}.db", db_path, refresh)
        with tarfile.open(db_path, mode="r:*") as archive:
            for member in archive.getmembers():
                if not member.isfile() or not member.name.endswith("/desc"):
                    continue
                f = archive.extractfile(member)
                if f is None:
                    continue
                record = parse_arch_desc(f.read().decode("utf-8", "replace"), repo)
                name = arch_first(record, "NAME")
                if not name or name in packages:
                    continue
                packages[name] = record
                providers.setdefault(name, []).append(name)
                for prov in record.get("PROVIDES", []):
                    providers.setdefault(prov, []).append(name)
                    base = prov.split("=", 1)[0]
                    if base != prov:
                        providers.setdefault(base, []).append(name)
    return packages, providers


def resolve_arch(
    packages: dict[str, dict], providers: dict[str, list[str]], extras: tuple[str, ...] = ()
) -> dict[str, dict]:
    wanted = list(ARCH_PACKAGES) + [pkg for name in extras for pkg in EXTRA_SETS[name]]
    roots = set(wanted)
    selected: dict[str, dict] = {}
    pending = list(wanted)
    while pending:
        raw = pending.pop().strip()
        if not raw or raw.startswith("!"):
            continue
        base = clean_dependency(raw)
        eq_base = raw.split("=", 1)[0]
        preferred = (
            ARCH_PROVIDER_PREFERENCE.get(raw)
            or ARCH_PROVIDER_PREFERENCE.get(eq_base)
            or ARCH_PROVIDER_PREFERENCE.get(base)
        )
        if preferred and preferred in packages:
            target = preferred
        elif base in packages:
            target = base
        else:
            cands = (
                providers.get(raw)
                or providers.get(eq_base)
                or providers.get(base)
                or []
            )
            if not cands:
                raise SystemExit(f"unresolvable Arch dependency: {raw}")
            unique = sorted(set(cands))
            in_selected = [c for c in unique if c in selected]
            in_roots = [c for c in unique if c in roots]
            target = in_selected[0] if in_selected else (in_roots[0] if in_roots else unique[0])
        if target in selected:
            continue
        record = packages[target]
        selected[target] = record
        pending.extend(record.get("DEPENDS", []))
    return selected


def download_arch(record: dict) -> pathlib.Path:
    filename = arch_first(record, "FILENAME")
    repo = record["repository"]
    path = ARCH_CACHE / "packages" / filename
    expected_size = int(arch_first(record, "CSIZE", "0"))
    fetch_arch(f"{repo}/os/x86_64/{filename}", path, size=expected_size)
    if expected_size and path.stat().st_size != expected_size:
        path.unlink()
        raise SystemExit(f"{filename}: size mismatch (expected {expected_size})")
    expected_sha = arch_first(record, "SHA256SUM").lower()
    if expected_sha:
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        if h.hexdigest() != expected_sha:
            path.unlink()
            raise SystemExit(f"{filename}: SHA256 mismatch")
    return path


def _resolve_stage_path(rel_name: str, follow_last: bool = False) -> pathlib.Path:
    stage_root = STAGE.resolve()
    parts = [p for p in pathlib.PurePosixPath(rel_name.lstrip("/")).parts if p not in ("", ".")]
    if ".." in parts:
        raise SystemExit(f"unsafe archive member: {rel_name}")
    cur = stage_root
    idx = 0
    hops = 0
    while idx < len(parts):
        part = parts[idx]
        is_last = idx == len(parts) - 1
        candidate = cur / part
        if candidate.is_symlink() and (follow_last or not is_last):
            hops += 1
            if hops > 32:
                raise SystemExit(f"symlink loop while extracting: {rel_name}")
            link_target = os.readlink(candidate)
            rest = parts[idx + 1 :]
            if link_target.startswith("/"):
                cur = stage_root
                link_parts = [
                    p for p in pathlib.PurePosixPath(link_target).parts if p not in ("", ".")
                ]
            else:
                link_parts = [
                    p for p in pathlib.PurePosixPath(link_target).parts if p not in ("", ".")
                ]
            new_parts: list[str] = []
            # Rebuild relative to stage_root so ".." cannot escape STAGE.
            base_rel = [] if cur == stage_root else list(cur.relative_to(stage_root).parts)
            for p in base_rel + link_parts + rest:
                if p == "..":
                    if new_parts:
                        new_parts.pop()
                elif p not in ("", "."):
                    new_parts.append(p)
            cur = stage_root
            parts = new_parts
            idx = 0
            continue
        cur = candidate
        idx += 1
    return cur


def extract_arch_pkg(path: pathlib.Path) -> list[str]:
    files: list[str] = []
    proc = subprocess.Popen(
        ["zstd", "-dc", str(path)], stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )
    assert proc.stdout is not None
    try:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as archive:
            for member in archive:
                name = member.name
                while name.startswith("./"):
                    name = name[2:]
                name = name.rstrip("/")
                if not name or name == ".":
                    continue
                if name.startswith(".") and "/" not in name:
                    continue
                if name.startswith("/") or ".." in pathlib.PurePosixPath(name).parts:
                    raise SystemExit(f"unsafe archive member: {member.name}")
                if member.islnk() and (
                    member.linkname.startswith("/") or ".." in pathlib.PurePosixPath(member.linkname).parts
                ):
                    raise SystemExit(f"unsafe hard link: {member.name} -> {member.linkname}")

                target = _resolve_stage_path(name, follow_last=False)
                if member.isdir():
                    if target.is_symlink():
                        resolved = _resolve_stage_path(name, follow_last=True)
                        resolved.mkdir(parents=True, exist_ok=True)
                        os.chmod(resolved, (member.mode & 0o7777) | 0o700)
                    else:
                        target.mkdir(parents=True, exist_ok=True)
                        os.chmod(target, (member.mode & 0o7777) | 0o700)
                    files.append(f"{name}/")
                    continue

                target.parent.mkdir(parents=True, exist_ok=True)
                if target.is_symlink() or target.exists():
                    if target.is_dir() and not target.is_symlink():
                        continue
                    target.unlink()

                if member.issym():
                    os.symlink(member.linkname, target)
                    files.append(name)
                elif member.islnk():
                    link_src = _resolve_stage_path(
                        member.linkname.lstrip("./"), follow_last=False
                    )
                    os.link(link_src, target)
                    files.append(name)
                elif member.isfile():
                    source = archive.extractfile(member)
                    if source is not None:
                        with source, open(target, "wb") as out:
                            shutil.copyfileobj(source, out)
                        os.chmod(target, (member.mode & 0o7777) | 0o400)
                        files.append(name)
    finally:
        proc.stdout.close()
        stderr = proc.stderr.read().decode("utf-8", "replace") if proc.stderr else ""
        if proc.stderr:
            proc.stderr.close()
        rc = proc.wait()
        if rc != 0:
            raise SystemExit(f"zstd failed extracting {path.name}: {stderr.strip()}")
    return files


def write_pacman_db(selected: dict[str, dict], pkg_files: dict[str, list[str]]) -> None:
    local_dir = STAGE / "var" / "lib" / "pacman" / "local"
    local_dir.mkdir(parents=True, exist_ok=True)
    (STAGE / "var" / "lib" / "pacman" / "sync").mkdir(parents=True, exist_ok=True)
    write("/var/lib/pacman/local/ALPM_DB_VERSION", "9\n")
    roots = set(ARCH_PACKAGES)
    now = str(int(time.time()))
    for name, record in sorted(selected.items()):
        ver = arch_first(record, "VERSION")
        entry = local_dir / f"{name}-{ver}"
        entry.mkdir(parents=True, exist_ok=True)
        lines: list[str] = []
        for field, val in (
            ("NAME", name),
            ("VERSION", ver),
            ("BASE", arch_first(record, "BASE", name)),
            ("DESC", arch_first(record, "DESC")),
            ("URL", arch_first(record, "URL")),
            ("ARCH", arch_first(record, "ARCH", "x86_64")),
            ("BUILDDATE", arch_first(record, "BUILDDATE", now)),
            ("INSTALLDATE", now),
            ("PACKAGER", arch_first(record, "PACKAGER")),
            ("SIZE", arch_first(record, "ISIZE", "0")),
            ("REASON", "0" if name in roots else "1"),
        ):
            if val:
                lines.append(f"%{field}%\n{val}\n")
        for list_field in ("LICENSE", "PROVIDES", "DEPENDS"):
            items = record.get(list_field, [])
            if items:
                lines.append(f"%{list_field}%\n" + "\n".join(items) + "\n")
        (entry / "desc").write_text("\n".join(lines) + "\n", encoding="utf-8")
        os.chmod(entry / "desc", 0o644)
        flist = pkg_files.get(name, [])
        (entry / "files").write_text(
            "%FILES%\n" + "\n".join(flist) + ("\n" if flist else ""), encoding="utf-8"
        )
        os.chmod(entry / "files", 0o644)
    mirrorlist = "".join(f"Server = {m}/$repo/os/$arch\n" for m in ARCH_MIRRORS)
    write("/etc/pacman.d/mirrorlist", mirrorlist)


def install_spui_assets(arch_packages: dict[str, dict] | None = None) -> None:
    if not (STAGE / "usr/share/icons/breeze_cursors/cursors/left_ptr").exists():
        log("warning: breeze-cursors missing from stage")

    icon_dir = STAGE / "usr/share/spui/icons/breeze"
    icon_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = BUILD / ".breeze-icons-manifest.json"
    expected_manifest = json.dumps(BREEZE_ICONS, sort_keys=True)
    missing_icons = [k for k in BREEZE_ICONS if not (icon_dir / f"{k}.svg").exists()]
    manifest_stale = (
        not manifest_path.exists()
        or manifest_path.read_text(encoding="utf-8") != expected_manifest
    )
    if missing_icons or manifest_stale:
        log(f"extracting {len(BREEZE_ICONS)} curated Breeze SVG icons from Arch breeze-icons")
        if arch_packages is None:
            arch_packages, _ = load_arch_indexes()
        record = arch_packages.get("breeze-icons")
        if record is None:
            raise SystemExit("breeze-icons not found in Arch index")
        pkg_path = download_arch(record)
        with tempfile.TemporaryFile() as tf:
            proc = subprocess.run(
                ["zstd", "-dc", str(pkg_path)], stdout=tf, stderr=subprocess.PIPE, check=True
            )
            _ = proc
            tf.seek(0)
            with tarfile.open(fileobj=tf, mode="r:") as archive:
                names = {m.name.lstrip("./"): m for m in archive.getmembers()}
                for key, member_path in BREEZE_ICONS.items():
                    resolved = resolve_tar_symlink(names, member_path)
                    source = archive.extractfile(resolved)
                    if source is None:
                        raise SystemExit(f"unreadable breeze icon: {member_path}")
                    out_path = icon_dir / f"{key}.svg"
                    out_path.write_bytes(source.read())
                    os.chmod(out_path, 0o644)
        manifest_path.write_text(expected_manifest, encoding="utf-8")
        os.chmod(manifest_path, 0o644)

    wallpaper_cache = ROOT / "build" / "downloads" / "wallpapers"
    wallpaper_cache.mkdir(parents=True, exist_ok=True)
    wp_manifest_path = wallpaper_cache / ".manifest.json"
    try:
        wp_manifest = json.loads(wp_manifest_path.read_text(encoding="utf-8"))
        if not isinstance(wp_manifest, dict):
            wp_manifest = {}
    except (OSError, json.JSONDecodeError):
        wp_manifest = {}

    for filename, url in WALLPAPERS:
        cached = wallpaper_cache / filename
        entry = wp_manifest.get(filename)
        needs_fetch = (
            not cached.exists()
            or not isinstance(entry, dict)
            or entry.get("url") != url
            or entry.get("fallback", True)
        )
        if needs_fetch:
            log(f"fetching wallpaper {filename}")
            req = urllib.request.Request(url, headers={"User-Agent": "SpaceOS-Build/9.0"})
            temp = cached.with_suffix(".jpg.part")
            try:
                with urllib.request.urlopen(req, timeout=15) as resp, open(temp, "wb") as out:
                    shutil.copyfileobj(resp, out)
                with open(temp, "rb") as check_f:
                    magic = check_f.read(3)
                if magic != b"\xff\xd8\xff":
                    raise OSError(f"unexpected JPEG header {magic!r}")
                temp.rename(cached)
                wp_manifest[filename] = {"url": url, "fallback": False}
            except (urllib.error.URLError, TimeoutError, OSError) as exc:
                temp.unlink(missing_ok=True)
                log(f"warning: failed to fetch {filename} ({exc}); generating fallback wallpaper")
                generate_fallback_wallpaper(filename, cached)
                wp_manifest[filename] = {"url": url, "fallback": True}
        install_binary(cached, f"/usr/share/spui/wallpapers/{filename}", 0o644)

    wp_manifest_path.write_text(
        json.dumps(wp_manifest, indent=2, sort_keys=True), encoding="utf-8"
    )

    logo = ROOT / "docs" / "SpaceOS9.png"
    if logo.exists():
        install_binary(logo, "/usr/share/spui/logo.png", 0o644)


def generate_misc_font_index() -> None:
    misc_dir = STAGE / "usr/share/fonts/misc"
    if not misc_dir.is_dir():
        return
    mkfontscale = shutil.which("mkfontscale")
    mkfontdir = shutil.which("mkfontdir")
    if mkfontscale:
        subprocess.run([mkfontscale, str(misc_dir)], check=False)
    if mkfontdir:
        subprocess.run([mkfontdir, str(misc_dir)], check=False)
    fonts_dir = misc_dir / "fonts.dir"
    if not fonts_dir.exists() or fonts_dir.stat().st_size < 16:
        write(
            "/usr/share/fonts/misc/fonts.dir",
            "2\n"
            "cursor.pcf.gz cursor\n"
            "6x13-ISO8859-1.pcf.gz -misc-fixed-medium-r-semicondensed--13-120-75-75-c-60-iso8859-1\n",
        )
    write(
        "/usr/share/fonts/misc/fonts.alias",
        "fixed -misc-fixed-medium-r-semicondensed--13-120-75-75-c-60-iso8859-1\n"
        "cursor cursor\n",
    )


def ensure_ddm_account() -> None:
    passwd_path = STAGE / "etc" / "passwd"
    group_path = STAGE / "etc" / "group"
    shadow_path = STAGE / "etc" / "shadow"
    gshadow_path = STAGE / "etc" / "gshadow"

    passwd_lines = passwd_path.read_text(encoding="utf-8").splitlines() if passwd_path.exists() else []
    group_lines = group_path.read_text(encoding="utf-8").splitlines() if group_path.exists() else []
    shadow_lines = shadow_path.read_text(encoding="utf-8").splitlines() if shadow_path.exists() else []
    gshadow_lines = gshadow_path.read_text(encoding="utf-8").splitlines() if gshadow_path.exists() else []

    # Root is locked: administrators use doas. ROOTFS_OPEN_ROOT=1 leaves the
    # password empty, for debugging over the serial port. Never publish that.
    password = "" if os.environ.get("ROOTFS_OPEN_ROOT") == "1" else "!"
    root_entry = f"root:{password}:0:0:99999:7:::"
    new_shadow = []
    saw_root = False
    for line in shadow_lines:
        if line.startswith("root:"):
            new_shadow.append(root_entry)
            saw_root = True
        else:
            new_shadow.append(line)
    if not saw_root:
        new_shadow.insert(0, root_entry)
    shadow_lines = new_shadow

    has_ddm_user = any(l.startswith("ddm:") for l in passwd_lines)
    has_ddm_group = any(l.startswith("ddm:") for l in group_lines)
    if not has_ddm_user or not has_ddm_group:
        used_uids = set()
        for line in passwd_lines:
            parts = line.split(":")
            if len(parts) >= 3 and parts[2].isdigit():
                used_uids.add(int(parts[2]))
        used_gids = set()
        for line in group_lines:
            parts = line.split(":")
            if len(parts) >= 3 and parts[2].isdigit():
                used_gids.add(int(parts[2]))
        used = used_uids | used_gids
        ddm_id = next((cand for cand in range(969, 899, -1) if cand not in used), None)
        if ddm_id is None:
            raise SystemExit("no free UID/GID in 900..969 for ddm")
        if not has_ddm_group:
            group_lines.append(f"ddm:x:{ddm_id}:")
        if not has_ddm_user:
            passwd_lines.append(
                f"ddm:x:{ddm_id}:{ddm_id}:SpaceOS Display Manager:/var/lib/ddm:/usr/bin/nologin"
            )
    if not any(l.startswith("ddm:") for l in shadow_lines):
        shadow_lines.append("ddm:!:0:0:99999:7:::")
    if not any(l.startswith("ddm:") for l in gshadow_lines):
        gshadow_lines.append("ddm:!::")

    write("/etc/passwd", "\n".join(passwd_lines) + "\n", 0o644)
    write("/etc/group", "\n".join(group_lines) + "\n", 0o644)
    write("/etc/shadow", "\n".join(shadow_lines) + "\n", 0o600)
    write("/etc/gshadow", "\n".join(gshadow_lines) + "\n", 0o600)


def install_font_symlinks() -> None:
    fonts_root = STAGE / "usr" / "share" / "fonts"
    fonts_root.mkdir(parents=True, exist_ok=True)
    dejavu_link = fonts_root / "dejavu"
    if (fonts_root / "TTF").is_dir():
        if dejavu_link.is_symlink() or dejavu_link.exists():
            if dejavu_link.is_dir() and not dejavu_link.is_symlink():
                shutil.rmtree(dejavu_link)
            else:
                dejavu_link.unlink()
        os.symlink("/usr/share/fonts/TTF", dejavu_link)

    noto_cjk_dir = fonts_root / "noto-cjk"
    if noto_cjk_dir.is_dir():
        noto_dir = fonts_root / "noto"
        noto_dir.mkdir(parents=True, exist_ok=True)
        real_files = sorted(p.name for p in noto_cjk_dir.iterdir() if p.is_file())
        mapping = {
            "NotoSansCJK-Regular.ttc": ("NotoSansCJK-Regular.ttc", "NotoSansCJKsc-Regular.otf"),
            "NotoSansCJK-Bold.ttc": ("NotoSansCJK-Bold.ttc", "NotoSansCJKsc-Bold.otf"),
            "NotoSerifCJK-Regular.ttc": ("NotoSerifCJK-Regular.ttc", "NotoSerifCJKsc-Regular.otf"),
            "NotoSerifCJK-Bold.ttc": ("NotoSerifCJK-Bold.ttc", "NotoSerifCJKsc-Bold.otf"),
        }
        for link_name, candidates in mapping.items():
            found = next((c for c in candidates if c in real_files), None)
            if found is None:
                log(f"warning: no noto-cjk match for {link_name} in {real_files[:8]}")
                continue
            link_path = noto_dir / link_name
            if link_path.is_symlink() or link_path.exists():
                link_path.unlink()
            os.symlink(f"/usr/share/fonts/noto-cjk/{found}", link_path)


def restore_systemd_owned_files(arch_packages: dict[str, dict] | None) -> dict[str, dict] | None:
    """Undo what images before the systemd switch wrote over Arch's files.

    A reused stage still carries the musl-era /etc/TZ and /etc/timezone, the
    keyboard layout in 20-input.conf (which would override localed's
    00-keyboard.conf) and a generated /etc/profile in place of Arch's, which
    sources /etc/profile.d. Returns the (possibly loaded) Arch index.
    """
    for relative in ("etc/TZ", "etc/timezone", "etc/X11/xorg.conf.d/20-input.conf"):
        stale = STAGE / relative
        if stale.exists() or stale.is_symlink():
            stale.unlink()
    profile = STAGE / "etc" / "profile"
    if profile.is_file() and "/etc/profile.d" in profile.read_text(errors="replace"):
        return arch_packages
    if arch_packages is None:
        arch_packages, _ = load_arch_indexes()
    record = arch_packages.get("filesystem")
    if record is None:
        raise SystemExit("filesystem not found in Arch index")
    pkg_path = download_arch(record)
    with tempfile.TemporaryFile() as tf:
        subprocess.run(["zstd", "-dc", str(pkg_path)], stdout=tf, stderr=subprocess.PIPE, check=True)
        tf.seek(0)
        with tarfile.open(fileobj=tf, mode="r:") as archive:
            source = archive.extractfile("etc/profile")
            if source is None:
                raise SystemExit("filesystem package has no etc/profile")
            write("/etc/profile", source.read().decode())
    return arch_packages


def configure_systemd_units() -> None:
    etc_systemd = STAGE / "etc" / "systemd" / "system"
    etc_systemd.mkdir(parents=True, exist_ok=True)

    services = pathlib.Path(os.environ.get("SPACEOS_SERVICES", ROOT / "user" / "desktop" / "services"))
    if services.is_dir():
        install_binary(ROOT / "user/desktop/services/load-modules", "/usr/lib/spaceos/load-modules", 0o755)
        for path in sorted(services.iterdir()):
            if path.is_file() and path.suffix in (".service", ".target", ".socket", ".timer"):
                write(f"/etc/systemd/system/{path.name}", path.read_text())

    def link_unit(link_rel: str, target: str) -> None:
        dest = etc_systemd / link_rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        if dest.is_symlink() or dest.exists():
            dest.unlink()
        os.symlink(target, dest)

    link_unit("default.target", "/usr/lib/systemd/system/graphical.target")
    link_unit("sysinit.target.wants/spaceos-modules.service", "/etc/systemd/system/spaceos-modules.service")
    link_unit("multi-user.target.wants/uxconfd.service", "/etc/systemd/system/uxconfd.service")
    link_unit("multi-user.target.wants/NetworkManager.service", "/etc/systemd/system/NetworkManager.service")
    link_unit("graphical.target.wants/ddm.service", "/etc/systemd/system/ddm.service")
    link_unit("getty.target.wants/serial-getty@ttyS0.service", "/usr/lib/systemd/system/serial-getty@.service")
    # Network time for timedated's NTP switch (Settings > Date & time).
    if (STAGE / "usr/lib/systemd/system/systemd-timesyncd.service").exists():
        link_unit("sysinit.target.wants/systemd-timesyncd.service", "/usr/lib/systemd/system/systemd-timesyncd.service")
    # Kernel splash during shutdown (src/tty/fbcon/splash.rs).
    for transaction in ("poweroff", "reboot", "halt"):
        link_unit(
            f"{transaction}.target.wants/spaceos-shutdown-splash@{transaction}.service",
            "/etc/systemd/system/spaceos-shutdown-splash@.service",
        )
    if (STAGE / "usr/lib/systemd/system/dbus-broker.service").exists():
        link_unit("multi-user.target.wants/dbus-broker.service", "/usr/lib/systemd/system/dbus-broker.service")
        if not (etc_systemd / "dbus.service").exists() and not (etc_systemd / "dbus.service").is_symlink():
            link_unit("dbus.service", "/usr/lib/systemd/system/dbus-broker.service")

    for unit in SYSTEMD_MASKED_UNITS:
        link_unit(unit, "/dev/null")


def configure_systemg_units() -> None:
    """Install systemg and give it the desktop's services as /etc/systemg units.

    systemg reads the same [Unit]/[Service] keys from these files and ignores
    the rest, so the desktop units are shared; only what systemd itself would
    have provided (the system bus, the serial console) gets a unit here.
    """
    install_binary(USERLAND / "systemg", "/usr/bin/systemg")
    services = pathlib.Path(os.environ.get("SPACEOS_SERVICES", ROOT / "user" / "desktop" / "services"))
    (STAGE / "etc" / "systemg").mkdir(parents=True, exist_ok=True)
    for path in sorted(services.iterdir()):
        # Template units need systemd's instance expansion.
        if path.is_file() and path.suffix == ".service" and "@" not in path.name:
            write(f"/etc/systemg/{path.name}", path.read_text())
    if (STAGE / "usr/bin/dbus-daemon").exists():
        write("/etc/systemg/dbus.service", (
            "[Unit]\n"
            "Description=D-Bus System Message Bus\n"
            "\n"
            "[Service]\n"
            "Type=simple\n"
            "ExecStart=/usr/bin/dbus-daemon --system --nofork --nopidfile\n"
            # Holds system_bus_socket; tmpfiles makes it under systemd.
            "RuntimeDirectory=dbus\n"
            "Restart=on-failure\n"
        ))
    # systemg runs the unit named "console" in the caller's session so the
    # getty can make the terminal its controlling tty.
    write("/etc/systemg/console.service", (
        "[Unit]\n"
        "Description=Serial Getty on ttyS0\n"
        "\n"
        "[Service]\n"
        "Type=simple\n"
        "ExecStart=/usr/bin/agetty --keep-baud 115200,57600,38400,9600 ttyS0 vt220\n"
        "Restart=always\n"
    ))


def generate_desktop_locales() -> None:
    # Use the target glibc's compiler and locale sources, not host locale data.
    usr = STAGE / "usr"
    lib = usr / "lib"
    i18n = usr / "share/i18n"
    compiler = [lib / "ld-linux-x86-64.so.2", "--library-path", lib, usr / "bin/localedef"]
    env = dict(os.environ, LC_ALL="C", I18NPATH=str(i18n))
    with tempfile.TemporaryDirectory(dir=BUILD) as tmp:
        charmap = pathlib.Path(tmp) / "UTF-8"
        with gzip.open(i18n / "charmaps/UTF-8.gz") as src:
            charmap.write_bytes(src.read())
        for language in ("zh_CN", "zh_TW", "en_US", "en_GB", "ja_JP", "ko_KR", "de_DE", "fr_FR"):
            output = lib / "locale" / f"{language}.utf8"
            subprocess.run([*compiler, "--no-archive", "-i", language, "-f", charmap, output],
                           env=env, check=True)


def configure(arch_packages: dict[str, dict] | None = None) -> None:
    for directory in (
        "dev", "proc", "sys", "tmp", "run", "root", "home", "etc/X11/xorg.conf.d",
        "var/log", "var/log/ddm", "var/lib/xkb", "var/lib/ddm", "var/lib/spaceos",
        "etc/ddm", "usr/share/spui", "usr/share/xsessions", "etc/spui",
        "etc/uxconf/channels", "var/lib/uxconf/channels", "var/cache/fontconfig",
        "var/mail", "run/ddm", "run/user", "run/NetworkManager",
        "etc/NetworkManager/system-connections", "etc/systemd/system",
        "usr/lib/modules/6.0-spk/extra", "usr/lib/firmware/nvidia",
    ):
        (STAGE / directory).mkdir(parents=True, exist_ok=True)
    os.chmod(STAGE / "tmp", 0o1777)
    os.chmod(STAGE / "run" / "ddm", 0o711)
    os.chmod(STAGE / "run" / "user", 0o755)
    os.chmod(STAGE / "run" / "NetworkManager", 0o755)
    os.chmod(STAGE / "etc" / "NetworkManager" / "system-connections", 0o755)
    os.chmod(STAGE / "var" / "lib" / "ddm", 0o700)
    os.chmod(STAGE / "var" / "log" / "ddm", 0o755)
    os.chmod(STAGE / "home", 0o755)
    (STAGE / "var" / "db" / "doas").mkdir(parents=True, exist_ok=True)
    os.chmod(STAGE / "var" / "db" / "doas", 0o700)
    (STAGE / "etc" / "skel").mkdir(parents=True, exist_ok=True)
    if not (STAGE / "var" / "run").exists() and not (STAGE / "var" / "run").is_symlink():
        os.symlink("../run", STAGE / "var" / "run")
    write("/var/log/wtmp", "", 0o664)
    write("/var/log/btmp", "", 0o600)
    write("/var/log/lastlog", "", 0o644)

    for stale_probe in (
        "usr/bin/drmprobe",
        "usr/bin/drm-probe",
        "etc/spui/settings.conf",
        "etc/systemg",
        "home/user",
    ):
        probe_path = STAGE / stale_probe
        if probe_path.is_dir() and not probe_path.is_symlink():
            shutil.rmtree(probe_path)
        elif probe_path.exists() or probe_path.is_symlink():
            probe_path.unlink()

    uxconf_defaults = {
        "appearance": (
            '# uxconf channel: appearance\n'
            '/font/scale = int:100\n'
            '/theme/accent = string:"#5898d8"\n'
            '/theme/id = string:"vortexglass"\n'
            '/theme/mode = string:"light"\n'
            '/theme/style = string:"vortexglass"\n'
        ),
        "desktop": (
            '# uxconf channel: desktop\n'
            '/backdrop/solid-color = string:"#14385c"\n'
            '/backdrop/style = string:"cover"\n'
            '/backdrop/wallpaper = string:"alpine-peaks.jpg"\n'
            '/icons/size = int:40\n'
            '/icons/visible = bool:true\n'
        ),
        "panel": (
            '# uxconf channel: panel\n'
            '/position = string:"bottom"\n'
            '/show-pinned = bool:true\n'
            '/size = int:44\n'
            '/start-fullscreen = bool:false\n'
        ),
        "wm": (
            '# uxconf channel: wm\n'
            '/auto-raise = bool:false\n'
            '/button-layout = string:"right"\n'
            '/compositor-quality = string:"quality"\n'
            '/double-click-action = string:"maximize"\n'
            '/focus-mode = string:"click"\n'
            '/placement = string:"cascade"\n'
        ),
        "display": (
            '# uxconf channel: display\n'
            '/blank-timeout-sec = int:0\n'
            '/resolution = string:"1280x800"\n'
        ),
        "input": (
            '# uxconf channel: input\n'
            '/keyboard/repeat-delay-ms = int:400\n'
            '/keyboard/repeat-enabled = bool:true\n'
            '/keyboard/repeat-rate-hz = int:30\n'
            '/mouse/double-click-ms = int:380\n'
            '/mouse/left-handed = bool:false\n'
            '/mouse/natural-scroll = bool:false\n'
            '/mouse/speed = int:3\n'
        ),
        "terminal": (
            '# uxconf channel: terminal\n'
            '/cursor-style = string:"block"\n'
            '/font-size = int:14\n'
            '/scrollback-lines = int:1000\n'
        ),
        "files": (
            '# uxconf channel: files\n'
            '/folders-first = bool:true\n'
            '/show-hidden = bool:false\n'
            '/single-click-open = bool:false\n'
        ),
        "editor": (
            '# uxconf channel: editor\n'
            '/font-size = int:14\n'
            '/highlight-active-line = bool:true\n'
            '/show-line-numbers = bool:true\n'
            '/tab-width = int:4\n'
        ),
        "datetime": (
            '# uxconf channel: datetime\n'
            '/clock-24h = bool:true\n'
            '/clock-seconds = bool:false\n'
            '/clock-show-date = bool:true\n'
            '/timezone = string:"UTC"\n'
        ),
        "network": (
            '# uxconf channel: network\n'
            '/address = string:"10.0.2.15"\n'
            '/apply-serial = int:0\n'
            '/dns = string:"10.0.2.3"\n'
            '/enabled = bool:true\n'
            '/gateway = string:"10.0.2.2"\n'
            '/mode = string:"dhcp"\n'
            '/prefixlen = int:24\n'
        ),
    }
    for channel_name, channel_body in uxconf_defaults.items():
        write(f"/etc/uxconf/channels/{channel_name}.conf", channel_body)

    write("/etc/hostname", "spaceos\n")
    # Empty: systemd makes an ID for this machine when it first starts.
    write("/etc/machine-id", "", 0o444)
    write("/usr/bin/bootlog", "#!/bin/sh\nif [ -t 1 ]; then exec /usr/bin/less -FX /proc/bootlog; fi\nexec /usr/bin/cat /proc/bootlog\n", 0o755)
    ensure_ddm_account()
    # Extraction bypasses Arch's 20-systemd-sysusers.hook. Populate the
    # image from the installed sysusers.d files before the first boot.
    subprocess.run([*root_wrapper(), "systemd-sysusers", f"--root={STAGE}"], check=True)
    arch_packages = restore_systemd_owned_files(arch_packages)
    # Arch's /etc/profile sets PATH and sources /etc/profile.d (locale.sh
    # reads /etc/locale.conf, which localed owns); add only SpaceOS's part.
    write(
        "/etc/profile.d/spaceos.sh",
        "export TERM=${TERM:-xterm-256color}\n"
        "export COLORTERM=truecolor\n"
        "export XMODIFIERS=@im=spime\n",
    )
    write(
        "/usr/lib/os-release",
        'NAME="SpaceOS"\n'
        'PRETTY_NAME="SpaceOS"\n'
        'ID=spaceos9\n'
        'ID_LIKE=arch\n'
        'VERSION="9"\n'
        'VERSION_ID="9"\n'
        'ANSI_COLOR="38;2;23;147;209"\n'
        'HOME_URL="https://github.com/ViudiraTech/SpaceOS-9"\n',
    )
    os_release_link = STAGE / "etc" / "os-release"
    if os_release_link.exists() or os_release_link.is_symlink():
        os_release_link.unlink()
    os.symlink("../usr/lib/os-release", os_release_link)
    write("/etc/fstab", ROOT_FSTAB)
    write(
        "/etc/motd",
        "SpaceOS (Arch Linux userland, systemd PID 1, ext4 + jbd2)\n"
        "Graphical login is provided by DDM; root graphical login is disabled.\n",
    )
    # systemd's own configuration: localed owns locale.conf/vconsole.conf,
    # timedated owns the /etc/localtime link (no /etc/TZ or /etc/timezone).
    write("/etc/locale.conf", "LANG=C.UTF-8\n")
    write("/etc/vconsole.conf", "KEYMAP=us\n")
    localtime = STAGE / "etc" / "localtime"
    if localtime.exists() or localtime.is_symlink():
        localtime.unlink()
    os.symlink("/usr/share/zoneinfo/UTC", localtime)

    ddm_dir = ROOT / "user" / "desktop" / "assets" / "ddm"
    if (ddm_dir / "ddm.conf").is_file():
        install_binary(ddm_dir / "ddm.conf", "/etc/ddm/ddm.conf", 0o644)
    if (ddm_dir / "doas.conf").is_file():
        install_binary(ddm_dir / "doas.conf", "/etc/doas.conf", 0o440)
    if (STAGE / "usr/bin/sudo").is_file():
        write("/etc/sudoers.d/spaceos-wheel", "%wheel ALL=(ALL:ALL) ALL\n", 0o440)
    xsessions = ROOT / "user" / "desktop" / "assets" / "xsessions"
    if xsessions.is_dir():
        for path in sorted(xsessions.iterdir()):
            if path.is_file():
                install_binary(path, f"/usr/share/xsessions/{path.name}", 0o644)

    # Prefer Glamor/GLX on virtio-gpu's render node; modesetting falls back to
    # ShadowFB/swrast when only the 2D device is available.
    write("/etc/X11/xorg.conf.d/10-spaceos.conf", """Section "ServerFlags"
    Option "AutoAddGPU" "false"
    Option "DontVTSwitch" "true"
    Option "BlankTime" "0"
    Option "StandbyTime" "0"
    Option "SuspendTime" "0"
    Option "OffTime" "0"
EndSection

Section "Monitor"
    Identifier "Virtual-1"
    Modeline "1920x1080" 173.00 1920 2048 2248 2576 1080 1083 1088 1120 -hsync +vsync
    Modeline "1600x900"  118.25 1600 1696 1856 2112  900  903  908  934 -hsync +vsync
    Modeline "1440x900"  106.50 1440 1528 1672 1904  900  903  909  934 -hsync +vsync
    Modeline "1280x800"   83.50 1280 1352 1480 1680  800  803  809  831 -hsync +vsync
    Modeline "1024x768"   63.50 1024 1072 1176 1328  768  771  775  798 -hsync +vsync
    Option "PreferredMode" "1280x800"
EndSection

Section "Device"
    Identifier "virtio"
    Driver "modesetting"
    Option "AccelMethod" "glamor"
    Option "PageFlip" "false"
    Option "SWcursor" "true"
    Option "Monitor-Virtual-1" "Virtual-1"
EndSection

Section "Screen"
    Identifier "DefaultScreen"
    Device "virtio"
    Monitor "Virtual-1"
    DefaultDepth 24
    SubSection "Display"
        Depth 24
        Virtual 1920 1200
    EndSubSection
EndSection

Section "Extensions"
    Option "XVideo" "Disable"
EndSection
""")
    # The layout is localed's (localectl set-x11-keymap rewrites this file);
    # the image has no xf86-input-libinput 40-libinput.conf, so provide one.
    write("/etc/X11/xorg.conf.d/00-keyboard.conf", """Section "InputClass"
    Identifier "system-keyboard"
    MatchIsKeyboard "on"
    Option "XkbLayout" "us"
EndSection
""")
    write("/etc/X11/xorg.conf.d/40-libinput.conf", """Section "InputClass"
    Identifier "libinput keyboard"
    MatchIsKeyboard "on"
    Driver "libinput"
EndSection

Section "InputClass"
    Identifier "libinput pointer"
    MatchIsPointer "on"
    Driver "libinput"
EndSection

Section "InputClass"
    Identifier "libinput tablet"
    MatchIsTablet "on"
    Driver "libinput"
EndSection
""")

    configure_systemd_units()
    if any((STAGE / f"usr/share/wayland-sessions/{name}").exists() for name in ("gnome.desktop", "plasma.desktop")):
        install_binary(ROOT / "user/desktop/wayland-session", "/usr/lib/spaceos/wayland-session", 0o755)
    if INIT_SYSTEM == "systemg":
        configure_systemg_units()

    for name in ("hello", "mp3play", "wavplay", "spk-livepatch"):
        source = USERLAND / name
        if source.exists():
            install_binary(source, f"/usr/bin/{name}")

    module_dir = ROOT / "build" / "modules" / "x86_64"
    if module_dir.is_dir():
        module_names = []
        for ko in sorted(module_dir.glob("*.ko")):
            install_binary(ko, f"/usr/lib/modules/{ko.name}", 0o644)
            install_binary(ko, f"/usr/lib/modules/6.0-spk/extra/{ko.name}", 0o644)
            # The ISA SB16 driver probes fixed ports and requires explicit opt-in.
            if ko.stem != "sb16":
                module_names.append(ko.stem)
        write("/etc/modules", "".join(f"{name}\n" for name in module_names))

    nv_fw_dir = ROOT / "build" / "firmware" / "nvidia"
    if nv_fw_dir.is_dir():
        for fw in sorted(nv_fw_dir.glob("*-570.190.bin")):
            install_binary(fw, f"/usr/lib/firmware/nvidia/{fw.name}", 0o644)

    spui = ROOT / "target" / "x86_64-unknown-linux-musl" / os.environ.get("SPUI_PROFILE", "release")
    if spui.is_dir():
        # One program per crate in user/apps, named after its directory.
        programs = {f"spui-{crate.parent.name}" for crate in (ROOT / "user/apps").glob("*/Cargo.toml")}
        programs |= {"spui", "space-browser", "uxconfd", "uxconf-query", "NetworkManager", "nmcli"}
        for path in sorted(spui.iterdir()):
            if path.is_file() and os.access(path, os.X_OK) and path.name in programs:
                install_binary(path, f"/usr/bin/{path.name}")
        for entry in sorted([*(ROOT / "user/apps").glob("*/*.desktop"), *(ROOT / "user/browser").glob("*.desktop")]):
            install_binary(entry, f"/usr/share/applications/{entry.name}", 0o644)
        if (STAGE / "usr/bin/spui").exists():
            # spimed and spui-askpass ship as their own packages; remove any
            # legacy symlinks baked into older images.
            for legacy in ("spimed", "spui-askpass"):
                path = STAGE / "usr/bin" / legacy
                if path.is_symlink():
                    path.unlink()
    music_dir = ROOT / "user" / "assets" / "music"
    if music_dir.is_dir():
        for track in sorted(music_dir.glob("*.mp3")):
            install_binary(track, f"/usr/share/music/{track.name}", 0o644)
    sounds_dir = ROOT / "user" / "assets" / "sounds"
    if sounds_dir.is_dir():
        for wav in sorted(sounds_dir.glob("*.wav")):
            install_binary(wav, f"/usr/share/sounds/spui/{wav.name}", 0o644)
    assets = ROOT / "user" / "desktop" / "assets"
    if assets.is_dir():
        for path in assets.rglob("*"):
            if path.is_file():
                install_binary(path, f"/usr/share/spui/{path.relative_to(assets)}", 0o644)
    session_script = STAGE / "usr" / "share" / "spui" / "session.sh"
    if session_script.is_file():
        os.chmod(session_script, 0o755)

    install_spui_assets(arch_packages)
    generate_desktop_locales()
    generate_misc_font_index()
    install_font_symlinks()

    # Autotools-style module search needs this directory even when empty.
    (STAGE / "usr" / "share" / "fonts").mkdir(parents=True, exist_ok=True)
    # The Xorg wrapper needs a setuid helper; root starts the server directly.
    if (STAGE / "usr" / "lib" / "Xorg").exists():
        wrapper = STAGE / "usr" / "bin" / "Xorg"
        if wrapper.exists() or wrapper.is_symlink():
            wrapper.unlink()
        os.symlink("/usr/lib/Xorg", wrapper)

    ldconfig = shutil.which("ldconfig")
    if ldconfig:
        subprocess.run([ldconfig, "-r", str(STAGE)], check=False)


def make_image(size_mib: int) -> None:
    log(f"building {size_mib} MiB ext4 image: {IMAGE}")
    for root, _, filenames in os.walk(STAGE):
        for fname in filenames:
            fpath = os.path.join(root, fname)
            if os.path.islink(fpath):
                continue
            st = os.lstat(fpath)
            if stat.S_ISREG(st.st_mode) and not (st.st_mode & stat.S_IRUSR):
                os.chmod(fpath, (st.st_mode & 0o7777) | 0o400)
    if IMAGE.exists():
        IMAGE.unlink()
    with open(IMAGE, "wb") as image:
        image.truncate(size_mib * 1024 * 1024)
    # fakeroot or a user namespace gives every file owner 0:0.
    subprocess.run(
        [
            *root_wrapper(), "/usr/sbin/mke2fs", "-q", "-F", "-t", "ext4", "-b", "4096",
            "-O", EXT4_FEATURES, "-E", "lazy_itable_init=0,lazy_journal_init=0",
            "-J", "size=64", "-L", "SPACEROOT", "-d", str(STAGE), str(IMAGE),
        ],
        check=True,
    )
    log(f"checking ext4 image: {IMAGE}")
    subprocess.run(["/usr/sbin/e2fsck", "-fn", str(IMAGE)], check=True, stdout=subprocess.DEVNULL)


def main() -> int:
    global INIT_SYSTEM, ROOT_FSTAB
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--size-mib", type=int, default=3072)
    parser.add_argument("--installer-payload", action="store_true",
                        help="Build an image whose root device is selected by the bootloader")
    parser.add_argument("--reuse-stage", action="store_true",
                        help="Skip package extraction and only refresh SpaceOS files")
    parser.add_argument("--image", type=pathlib.Path,
                        help="Write the ext4 image here instead of build/rootfs/ext4.img")
    parser.add_argument("--extras", default=os.environ.get("DESKTOP_EXTRAS", ""),
                        help="Comma-separated optional sets: " + ",".join(EXTRA_SETS))
    parser.add_argument("--refresh-index", action="store_true",
                        help="Re-download the Arch repository databases (pacman -Sy)")
    parser.add_argument("--stage", type=pathlib.Path,
                        help="Assemble the tree here instead of build/rootfs/stage")
    parser.add_argument("--init", choices=("systemd", "systemg"), default=INIT_SYSTEM,
                        help="Init system the image boots (default: $INIT_SYSTEM or systemd)")
    arguments = parser.parse_args()
    INIT_SYSTEM = arguments.init
    if arguments.installer_payload:
        ROOT_FSTAB = "# SpaceKernel mounts the installed root before starting PID 1.\n"
        os.environ.pop("ROOTFS_OPEN_ROOT", None)
    extras = tuple(name for name in arguments.extras.replace(" ", "").split(",") if name)
    unknown = [name for name in extras if name not in EXTRA_SETS]
    if unknown:
        parser.error(f"unknown --extras: {','.join(unknown)}")
    venus = ROOT / "build" / "venus"
    if "venus" in extras and not all(
        (venus / name).is_file() for name in ("libvulkan_virtio.so", "virtio_icd.json")
    ):
        parser.error("build the Venus ICD first with bash tools/build_venus.sh")
    if arguments.stage:
        global STAGE
        STAGE = arguments.stage.resolve()
    if arguments.image:
        global IMAGE
        IMAGE = arguments.image.resolve()
        IMAGE.parent.mkdir(parents=True, exist_ok=True)

    BUILD.mkdir(parents=True, exist_ok=True)
    arch_packages: dict[str, dict] | None = None
    if not arguments.reuse_stage or not STAGE.exists():
        arch_packages, providers = load_arch_indexes(arguments.refresh_index)
        selected = resolve_arch(arch_packages, providers, extras)
        total = sum(int(arch_first(record, "ISIZE", "0")) for record in selected.values())
        log(f"Arch Linux: {len(selected)} packages, {total / 1048576:.0f} MiB installed")
        if STAGE.exists():
            shutil.rmtree(STAGE)
        STAGE.mkdir(parents=True)
        pkg_files: dict[str, list[str]] = {}
        order = ["filesystem"] + [n for n in sorted(selected) if n != "filesystem"]
        for name in order:
            if name not in selected:
                continue
            pkg_path = download_arch(selected[name])
            log(f"extracting {name} {arch_first(selected[name], 'VERSION')}")
            pkg_files[name] = extract_arch_pkg(pkg_path)
        log("writing pacman database")
        write_pacman_db(selected, pkg_files)
        (BUILD / "packages.txt").write_text(
            "".join(f"{name} {arch_first(selected[name], 'VERSION')}\n" for name in sorted(selected))
        )
    log("configuring desktop files")
    configure(arch_packages)
    if "venus" in extras:
        install_binary(venus / "libvulkan_virtio.so", "/usr/lib/libvulkan_virtio.so")
        install_binary(venus / "virtio_icd.json", "/usr/share/vulkan/icd.d/virtio_icd.json", 0o644)
    if arguments.installer_payload:
        if not (STAGE / "usr/bin/spui").is_file():
            parser.error("installer payload requires the SPUI desktop and first-boot OOBE")
        # OOBE creates the first user; do not install a completed setup marker.
        (STAGE / "var/lib/spaceos/oobe-complete").unlink(missing_ok=True)
    make_image(arguments.size_mib)
    log(f"image ready: {IMAGE}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

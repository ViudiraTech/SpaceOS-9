#!/usr/bin/env python3
"""Package the native UEFI SpaceOS installer and its offline ext4 payload."""

import argparse
import ctypes
import ctypes.util
import pathlib
import shutil
import shlex
import struct
import subprocess
import tempfile
import zlib


ROOT = pathlib.Path(__file__).resolve().parent.parent
SECTOR = 512
CHUNK = 1024**2
MAX_MODULE_BYTES = 1024**3


def run(*args):
    subprocess.run(args, check=True)


def make_payload(path, esp, rootfs, lz4):
    sizes = [src.stat().st_size for src in (esp, rootfs)]
    if any(not size or size % SECTOR for size in sizes) or sum(sizes) >= 2**63 - CHUNK:
        raise ValueError("invalid installer partition image sizes")
    compress = lz4.LZ4_compress_default
    compress.argtypes = (ctypes.c_char_p, ctypes.c_void_p, ctypes.c_int, ctypes.c_int)
    compress.restype = ctypes.c_int
    compressed = ctypes.create_string_buffer(CHUNK)
    with path.open("wb") as output:
        output.write(struct.pack("<8sQQ", b"SPKINST2", *sizes).ljust(SECTOR, b"\0"))
        # Each partition is an independent sequence of <=1 MiB LZ4 blocks.
        # Store incompressible blocks raw; equal input/output lengths mark raw data.
        for image, size in zip((esp, rootfs), sizes):
            with image.open("rb") as stream:
                for offset in range(0, size, CHUNK):
                    length = min(CHUNK, size - offset)
                    raw = stream.read(length)
                    if len(raw) != length:
                        raise ValueError(f"installer image truncated: {image}")
                    encoded = compress(raw, compressed, length, length - 1)
                    data = compressed[:encoded] if encoded else raw
                    output.write(struct.pack("<II", len(data), zlib.crc32(raw)).ljust(SECTOR, b"\0"))
                    output.write(data)
                    # Keep each block's data sector-aligned for direct block I/O.
                    output.write(b"\0" * (-output.tell() % SECTOR))
                    if output.tell() > MAX_MODULE_BYTES:
                        raise ValueError("compressed installer payload exceeds the 1 GiB boot budget")


def installed_config(init, kaslr):
    entries = []
    for name, option in (("SpaceOS 9 (safe graphics)", " module_blacklist=xjgpu"),
                         ("SpaceOS 9 (experimental GPU acceleration)", "")):
        entries.append(f"/{name}\nprotocol: limine\npath: boot():/kernel.elf\nkaslr: {kaslr}\n"
                       f"cmdline: console=tty0 console=ttyS0 root=limine-boot-disk {init}{option}\n")
    return "timeout: 5\n\n" + "\n".join(entries)


def make_fat(path, mib, label):
    with path.open("wb") as stream:
        stream.truncate(mib * 1024**2)
    run("mkfs.vfat", "-F", "32", "-n", label, path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("kernel", "limine", "modules", "installer", "rootfs", "output"):
        parser.add_argument(f"--{name}", type=pathlib.Path, required=True)
    parser.add_argument("--init", required=True)
    parser.add_argument("--kaslr", choices=("yes", "no"), required=True)
    args = parser.parse_args()
    for tool in ("mkfs.vfat", "mmd", "mcopy", "objcopy", "xorriso", "pkg-config", "fc-match", "cc"):
        if not shutil.which(tool):
            parser.error(f"missing {tool} (install dosfstools, mtools, binutils and xorriso)")

    try:
        lz4 = ctypes.CDLL(ctypes.util.find_library("lz4") or "liblz4.so.1")
    except OSError:
        parser.error("install the LZ4 shared library (liblz4-1 on Debian/Ubuntu)")

    ft_flags = shlex.split(subprocess.check_output(["pkg-config", "--cflags", "--libs", "freetype2"], text=True))
    family, face, index = subprocess.check_output(
        ["fc-match", "-f", "%{family}\n%{file}\n%{index}", "Noto Sans CJK SC"], text=True
    ).splitlines()
    if "Noto Sans CJK SC" not in family:
        parser.error("install the Noto Sans CJK SC fonts")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="installer-", dir=args.output.parent) as directory:
        work = pathlib.Path(directory)
        iso = work / "iso"
        boot = iso / "boot"
        efi = iso / "EFI/BOOT"
        boot.mkdir(parents=True)
        efi.mkdir(parents=True)
        loader = args.limine / "BOOTX64.EFI"
        shutil.copyfile(loader, efi / loader.name)
        kernel = iso / "kernel.elf"
        run("objcopy", "--strip-debug", args.kernel, kernel)
        shutil.copyfile(args.limine / "limine-uefi-cd.bin", boot / "limine-uefi-cd.bin")
        (iso / "limine.conf").write_text(
            "timeout: 2\ninterface_branding: SpaceOS Setup\n\n/Install SpaceOS 9\n"
            "if_fw_type: UEFI\nprotocol: limine\npath: boot():/kernel.elf\nresolution: 1024x768\n"
            f"kaslr: {args.kaslr}\ncmdline: console=tty0 console=ttyS0 init=/bin/installer module_blacklist=xjgpu\n"
            "module_path: boot():/boot/rootfs.img\nmodule_path: boot():/boot/install.pack\n"
            "module_string: block:install-image\n",
            encoding="ascii",
        )
        live = boot / "rootfs.img"
        make_fat(live, 40, "SPKSETUP")
        run("mmd", "-i", live, "::/bin", "::/dev", "::/proc", "::/sys", "::/tmp", "::/run")
        run("mcopy", "-i", live, args.installer, "::/bin/installer")
        run("mcopy", "-i", live, args.modules / "simplefb.ko", "::/simplefb.ko")
        usb = args.modules / "usb.ko"
        if usb.is_file():
            run("mcopy", "-i", live, usb, "::/usb.ko")
        font_tool, font = work / "font-tool", work / "font.bin"
        run("cc", "-O2", ROOT / "tools/build_installer_font.c", "-o", font_tool, *ft_flags)
        run(font_tool, face, index, ROOT / "user/installer/installer.c", font)
        run("mcopy", "-i", live, font, "::/font.bin")
        run("mcopy", "-i", live, ROOT / "src/tty/fbcon/assets/splash_os_logo.rgb", "::/logo.rgb")

        config = work / "limine.conf"
        config.write_text(installed_config(args.init, args.kaslr), encoding="ascii")
        esp = work / "esp.img"
        kernel_mib = (kernel.stat().st_size + 1024**2 - 1) // 1024**2
        make_fat(esp, max(64, kernel_mib + 16), "SPACEBOOT")
        run("mmd", "-i", esp, "::/EFI", "::/EFI/BOOT")
        run("mcopy", "-i", esp, loader, config, "::/EFI/BOOT/")
        run("mcopy", "-i", esp, kernel, "::/kernel.elf")
        make_payload(boot / "install.pack", esp, args.rootfs, lz4)

        result = work / "installer.iso"
        run("xorriso", "-as", "mkisofs", "-R", "-r", "-J", "-V", "SPACEOS_SETUP",
            "--efi-boot", "boot/limine-uefi-cd.bin", "-efi-boot-part", "--efi-boot-image",
            "--protective-msdos-label", "-o", result, iso)
        result.replace(args.output)
    print(f"Installer ISO ready: {args.output}")


if __name__ == "__main__":
    main()

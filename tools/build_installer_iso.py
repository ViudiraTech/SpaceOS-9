#!/usr/bin/env python3
"""Package the native UEFI SpaceOS installer and its offline ext4 payload."""

import argparse
import gzip
import pathlib
import shutil
import shlex
import struct
import subprocess
import tempfile


ROOT = pathlib.Path(__file__).resolve().parent.parent
SECTOR = 512
GIB = 1024**3


def run(*args):
    subprocess.run(args, check=True)


def copy_into(output, source):
    with source.open("rb") as stream:
        shutil.copyfileobj(stream, output, 1024 * 1024)


def make_payload(path, esp, rootfs):
    sizes = [src.stat().st_size for src in (esp, rootfs)]
    if any(not size or size % SECTOR for size in sizes):
        raise ValueError("payload images must be nonempty and sector-aligned")
    # A single Limine allocation holds the whole uncompressed payload.
    if sum(sizes) > 4 * GIB - SECTOR:
        raise ValueError("installer payload exceeds the 4 GiB boot-module limit")
    with path.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0, compresslevel=3) as stream:
        stream.write(struct.pack("<8sQQ", b"SPKINST1", *sizes).ljust(SECTOR, b"\0"))
        copy_into(stream, esp)
        copy_into(stream, rootfs)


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
            "module_path: boot():/boot/rootfs.img\nmodule_path: $boot():/boot/install.img.gz\n"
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
        make_payload(boot / "install.img.gz", esp, args.rootfs)

        result = work / "installer.iso"
        run("xorriso", "-as", "mkisofs", "-R", "-r", "-J", "-V", "SPACEOS_SETUP",
            "--efi-boot", "boot/limine-uefi-cd.bin", "-efi-boot-part", "--efi-boot-image",
            "--protective-msdos-label", "-o", result, iso)
        result.replace(args.output)
    print(f"Installer ISO ready: {args.output}")


if __name__ == "__main__":
    main()

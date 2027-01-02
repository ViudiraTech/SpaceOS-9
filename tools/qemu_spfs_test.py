#!/usr/bin/env python3

"""Boot only the SPFS kernel suites; force-stop QEMU between commit and replay."""

import argparse
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


DISK_SERIAL = "SPFS-QEMU-TEST"
DISK_COOKIE = b"SPFS5-QEMU-TEST!"


def boot(args, work, suite, marker, disk=None):
    esp = work / "esp"
    (esp / "limine.conf").write_text(
        "timeout: 0\n\n/SpaceKernel\nprotocol: limine\n"
        "path: boot():/kernel.elf\nkaslr: no\n"
        f"kernel_cmdline: console=ttyS0 selftest={suite}\n",
        encoding="ascii",
    )
    serial = work / f"{suite}.serial.log"
    log = work / f"{suite}.qemu.log"
    cmd = [
        args.qemu, "-machine", "q35,accel=tcg", "-cpu", "max",
        "-m", "384", "-smp", "1", "-display", "none", "-monitor", "none",
        "-nic", "none", "-no-reboot", "-serial", f"file:{serial}", "-nodefaults",
        "-drive", f"if=pflash,format=raw,readonly=on,file={args.firmware.resolve()}",
        "-device", "qemu-xhci,id=xhci",
        "-drive", f"if=none,id=esp,format=raw,file=fat:rw:{esp}",
        "-device", "usb-storage,bus=xhci.0,drive=esp",
    ]
    if disk is not None:
        cmd += [
            "-drive", f"if=none,id=spfs,format=raw,cache=writeback,file={disk}",
            "-device", f"ide-hd,bus=ide.0,drive=spfs,serial={DISK_SERIAL}",
        ]
    with log.open("wb") as output, subprocess.Popen(
        cmd, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT
    ) as qemu:
        deadline = time.monotonic() + args.timeout
        try:
            while time.monotonic() < deadline:
                text = serial.read_text(errors="replace") if serial.exists() else ""
                if "Kernel panic" in text:
                    raise RuntimeError(f"{suite}: kernel panic ({serial})")
                if marker in text:
                    if suite != "spfs-disk-write" and "BOOT_OK" not in text:
                        time.sleep(0.1)
                        continue
                    if qemu.poll() is not None:
                        raise RuntimeError(f"{suite}: QEMU exited before it could be stopped ({log})")
                    print(f"{suite}: {marker}", flush=True)
                    return
                if qemu.poll() is not None:
                    raise RuntimeError(f"{suite}: QEMU exited with {qemu.returncode} ({log})")
                time.sleep(0.1)
            raise RuntimeError(f"{suite}: timeout ({serial}, {log})")
        finally:
            if qemu.poll() is None:
                qemu.kill()
            qemu.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kernel", type=Path, help="x86_64 kernel built with boot-self-test")
    parser.add_argument("boot_efi", type=Path, help="Limine BOOTX64.EFI")
    parser.add_argument("firmware", type=Path, help="OVMF CODE image")
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--work-dir", type=Path, default=Path("build"))
    parser.add_argument("--timeout", type=float, default=90, help="seconds per boot")
    parser.add_argument("--module", action="store_true", help="also require SPFS mount/unload integration")
    parser.add_argument("--module-only", action="store_true", help="run only SPFS mount/unload integration")
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    args.work_dir.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="spfs-qemu-", dir=args.work_dir)).resolve()
    print(f"SPFS QEMU logs: {work}", flush=True)
    try:
        boot_dir = work / "esp" / "EFI" / "BOOT"
        boot_dir.mkdir(parents=True)
        shutil.copyfile(args.boot_efi, boot_dir / "BOOTX64.EFI")
        shutil.copyfile(args.kernel, work / "esp" / "kernel.elf")
        if args.module or args.module_only:
            boot(args, work, "spfs-module", "SELFTEST_OK suite=spfs-module")
        if args.module_only:
            return 0
        boot(args, work, "spfs-core", "SELFTEST_OK suite=spfs-core")
        disk = work / "spfs.img"
        with disk.open("xb") as scratch:
            scratch.write(DISK_COOKIE)
            # Make the allocator use an internal node as well as bitmaps.
            scratch.truncate(256 << 20)
        boot(args, work, "spfs-disk-write", "SPFS_DISK_COMMITTED generation=2 checkpoint=1", disk)
        boot(args, work, "spfs-disk-recover", "SELFTEST_OK suite=spfs-disk-recover", disk)
    except (OSError, RuntimeError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

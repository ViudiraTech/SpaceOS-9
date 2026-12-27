#!/usr/bin/env python3
"""Boot a self-test kernel once for each deliberate crash and check its report.

The ISO tree is reused with another kernel command line for each case. The
pictures of the screens stay in build/panic-<arch>/.
"""
import argparse
import concurrent.futures
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
# What each kind of crash has to print, on all architectures or on one.
STOPPED = "(0 still running)"
CASES = {
    "panic": ["deliberate panic at src/panic/self_test.rs", STOPPED, "panic::self_test::run+"],
    "null": ["0x10", STOPPED, "panic::self_test::crash_null+"],
    "nested": ["deliberate panic with a broken report", "panic: step 5 failed", STOPPED],
    "overflow": [STOPPED, "panic::self_test::crash_overflow+"],
    "stuck": ["deliberate panic while a CPU is stuck", "panic::self_test::run+"],
}


def run(args, kind):
    out = Path("build") / f"panic-{args.arch}"
    tree = out / kind
    shutil.rmtree(tree, ignore_errors=True)
    shutil.copytree(args.tree, tree)
    config = tree / "limine.conf"
    text, count = re.subn(r"(?m)^(\s*(?:kernel_)?cmdline:).*$",
                          rf"\1 console=tty0 console=ttyS0 selftest=crash-{kind}", config.read_text())
    if not count:
        raise SystemExit("no command line in limine.conf")
    config.write_text(text)
    iso = out / f"{kind}.iso"
    bios = ["-b", "boot/limine/limine-bios-cd.bin", "-no-emul-boot", "-boot-load-size", "4",
            "-boot-info-table"] if args.arch == "x86_64" else []
    subprocess.run(["xorriso", "-as", "mkisofs", "-R", "-r", "-J", *bios, "-hfsplus",
                    "-apm-block-size", "2048", "--efi-boot", "boot/limine/limine-uefi-cd.bin",
                    "-efi-boot-part", "--efi-boot-image", "--protective-msdos-label",
                    "-o", iso, tree], check=True, capture_output=True)
    shutil.rmtree(tree)
    require = list(CASES[kind])
    if kind == "stuck":
        # Only x86 has an NMI that reaches a CPU with interrupts off.
        require.append(STOPPED if args.arch == "x86_64" else "(1 still running)")
    command = [sys.executable, HERE / "qemu_test.py", args.arch, iso, args.firmware, args.cpus,
               args.memory, "--machine", args.machine, "--panic", out / f"{kind}.png"]
    for marker in require:
        command += ["--require", marker]
    result = subprocess.run(command, capture_output=True, text=True)
    iso.unlink()
    return kind, result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arch", choices=["x86_64", "aarch64", "riscv64"])
    parser.add_argument("tree", type=Path, help="ISO tree of a kernel with CONFIG_BOOT_SELF_TEST")
    parser.add_argument("firmware")
    parser.add_argument("--cpus", default="4")
    parser.add_argument("--memory", default="512")
    parser.add_argument("--machine", required=True)
    parser.add_argument("--only", choices=CASES, action="append")
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    failed = 0
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        for kind, result in pool.map(lambda kind: run(args, kind), args.only or CASES):
            if result.returncode:
                failed += 1
                print(f"FAIL: {args.arch} {kind}\n{result.stderr[-4000:]}")
            else:
                print(result.stdout.strip())
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

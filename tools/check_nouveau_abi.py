#!/usr/bin/env python3
"""Compare src/drm/nouveau/abi.rs ioctl table against tools/nouveau_abi_probe."""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DIRECTIONS = {"rw": 3, "READ": 1, "WRITE": 2, "0": 0, "READ | WRITE": 3}


def nouveau_table():
    text = (ROOT / "src/drm/nouveau/abi.rs").read_text()
    body = text[text.index("pub fn ioctl_descriptor"):]
    body = body[:body.index("\n}\n")]
    return {
        int(nr, 16): (int(size), DIRECTIONS[d])
        for nr, size, d in re.findall(r"(0x[0-9a-f]+) => \((\d+), (\w+)\)", body)
    }


def main():
    table = nouveau_table()
    failures = 0
    seen = 0
    for line in Path(sys.argv[1]).read_text().splitlines():
        m = re.match(r"0x([0-9a-f]+) => Some\(\((\d+), (\d+)\)\), // (\w+)", line)
        if not m:
            continue
        seen += 1
        nr, size, direction, name = int(m[1], 16), int(m[2]), int(m[3]), m[4]
        got = table.get(nr)
        if got is None:
            print(f"missing: {name} (nr {nr:#04x})")
            failures += 1
        elif got[1] != direction or got[0] < size:
            print(f"mismatch: {name} nr {nr:#04x}: linux ({size}, {direction}), kernel {got}")
            failures += 1
    if failures:
        print(f"Nouveau ABI check: {failures} problem(s)")
        return 1
    print(f"Nouveau ABI check: {seen} nouveau ioctls match Linux UAPI")
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Run alternate scheduler ISOs sequentially and capture host cgroup deltas."""
import argparse
import csv
from pathlib import Path
import re
import subprocess
import sys


def host():
    fields = {}
    for line in Path("/sys/fs/cgroup/cpu.stat").read_text().splitlines():
        key, value = line.split()
        if key in ("nr_periods", "nr_throttled", "throttled_usec", "usage_usec"):
            fields[key] = int(value)
    return fields


def run(image, vcpus):
    cmd = ["bash", "tools/vfs_latency_qemu.sh", image, *args.qemu]
    import os
    env = dict(os.environ, LATENCY_ONLY="1", VCPUS=str(vcpus))
    rows = []
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True, errors="replace", env=env) as guest:
        for line in guest.stdout:
            if line.startswith("BEGIN mode="):
                before = host()
            if line.startswith("LAT mode="):
                after = host()
                row = {k: int(v) for k, v in re.findall(r"(\w+)=(-?\d+)", line)}
                assert row["mode"] == len(rows) and row["activations"] > 0
                row.update({"host_" + k: v - before[k] for k, v in after.items()})
                rows.append(row)
            if "FAIL" in line or "panic" in line:
                print(line, file=sys.stderr)
        if guest.wait() or len(rows) != 5:
            raise RuntimeError("Incomplete guest run: " + image)
    return rows


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--cpus", nargs="+", type=int, default=[2])
    parser.add_argument("--images", required=True, nargs="+", metavar="NAME=ISO")
    parser.add_argument("qemu", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.qemu[:1] == ["--"]:
        args.qemu.pop(0)
    images = [pair.split("=", 1) for pair in args.images]
    writer = None
    for n in args.cpus:
        for i in range(args.rounds):
            for name, iso in images[i % len(images):] + images[:i % len(images)]:
                for metrics in run(iso, n):
                    row = dict(vcpus=n, variant=name, trial=i + 1, **metrics)
                    if writer is None:
                        writer = csv.DictWriter(sys.stdout, fieldnames=list(row))
                        writer.writeheader()
                    writer.writerow(row)
                sys.stdout.flush()

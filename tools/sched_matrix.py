#!/usr/bin/env python3
"""Run alternate scheduler ISOs sequentially and capture host cgroup deltas."""
import argparse
import csv
import os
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
    env = dict(os.environ, LATENCY_ONLY="1", VCPUS=str(vcpus))
    rows = []
    before = None
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True, errors="replace", env=env) as guest:
        for line in guest.stdout:
            if args.verbose:
                print(line.rstrip(), file=sys.stderr)
            if line.startswith("BEGIN mode="):
                if before is not None or line.strip() != f"BEGIN mode={len(rows)}":
                    raise RuntimeError("Unexpected marker " + line)
                before = host()
            if line.startswith("LAT mode="):
                after = host()
                row = {k: int(v) for k, v in re.findall(r"(\w+)=(-?\d+)", line)}
                expected = {"mode", "n", "p50", "p95", "p99", "max", "missed",
                            "runqueue_us", "wake_us", "activations", "late_us",
                            "dispatch_us", "schedule_us"}
                if (before is None or row.keys() != expected
                        or row["mode"] != len(rows) or row["activations"] <= 0
                        or row["n"] != 400):
                    raise RuntimeError("Invalid sample " + line)
                row.update({"host_" + k: v - before[k] for k, v in after.items()})
                row.update(cpu_batches=0, memory_batches=0, sync_batches=0)
                rows.append(row)
                before = None
            if line.startswith("WORK mode="):
                work = {k: int(v) for k, v in re.findall(r"(\w+)=(-?\d+)", line)}
                name = ("cpu_batches", "memory_batches", "sync_batches")[work["mode"] - 1]
                rows[-1][name] += work["batches"]
            if "FAIL" in line or "panic" in line:
                print(line, file=sys.stderr)
        if guest.wait() or len(rows) != 5:
            raise RuntimeError("Incomplete guest run: " + image)
    for row, demand in zip(rows, ("", "c", "m", "s", "cms")):
        for key in ("cpu_batches", "memory_batches", "sync_batches"):
            if (row[key] > 0) != (key[0] in demand):
                raise RuntimeError(f"Inconsistent throughput {row}")
    return rows


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--verbose", action="store_true")
    parser.add_argument("--start", type=int, default=1)
    parser.add_argument("--cpus", nargs="+", type=int, default=[2])
    parser.add_argument("--images", required=True, nargs="+", metavar="NAME=ISO")
    parser.add_argument("qemu", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.qemu[:1] == ["--"]:
        args.qemu.pop(0)
    images = [pair.split("=", 1) for pair in args.images]
    writer = None
    for n in args.cpus:
        for i in range(args.start - 1, args.rounds):
            for name, iso in images[i % len(images):] + images[:i % len(images)]:
                for metrics in run(iso, n):
                    row = dict(vcpus=n, variant=name, trial=i + 1, **metrics)
                    if writer is None:
                        writer = csv.DictWriter(sys.stdout, fieldnames=list(row))
                        writer.writeheader()
                    writer.writerow(row)
                sys.stdout.flush()

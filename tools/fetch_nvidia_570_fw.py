#!/usr/bin/env python3
"""Fetch and verify the exact R570.190 Turing/TU117 (GTX 1650) firmware blobs
expected by modules/xjgpu/nvidia/probe.cpp and firmware.h.

Outputs flat files into <output>/ (default: build/firmware/nvidia):
  - tu102-bootloader-570.190.bin  (4196 bytes)
  - tu116-booter-load-570.190.bin (59016 bytes)
  - tu102-sec2-loader-570.190.bin (768 bytes)
  - tu102-gsp-570.190.bin         (28910680 bytes, ELF .fwversion == "570.190")
"""

import argparse
import gzip
import pathlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import urllib.request

VERSION = "570.190"
RAW_BASE = (
    f"https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/{VERSION}"
    "/src/nvidia/generated"
)
DRIVER_URL = (
    f"https://download.nvidia.com/XFree86/Linux-x86_64/{VERSION}"
    f"/NVIDIA-Linux-x86_64-{VERSION}.run"
)
EXPECTED_SIZES = {
    f"tu102-bootloader-{VERSION}.bin": 4196,
    f"tu116-booter-load-{VERSION}.bin": 59016,
    f"tu102-sec2-loader-{VERSION}.bin": 768,
    f"tu102-gsp-{VERSION}.bin": 28910680,
}


def round_up(val: int, base: int = 256) -> int:
    return val + (-val % base)


def fetch_text(url: str) -> str:
    with urllib.request.urlopen(url, timeout=60) as resp:
        return resp.read().decode("utf-8")


def parse_bindata(source: str, array_name: str) -> bytes:
    compressed = False
    data_size = None
    comp_size = None
    lines = source.splitlines()
    start = None
    for i, line in enumerate(lines):
        if "COMPRESSION: NO" in line:
            compressed = False
        elif "COMPRESSION: YES" in line:
            compressed = True
        m = re.search(r"DATA SIZE \(bytes\): (\d+)", line)
        if m:
            data_size = int(m.group(1))
        m = re.search(r"COMPRESSED SIZE \(bytes\): (\d+)", line)
        if m:
            comp_size = int(m.group(1))
        if f"static BINDATA_CONST NvU8 {array_name}" in line:
            start = i + 1
            break
    if start is None or data_size is None:
        raise RuntimeError(f"array {array_name} not found")
    raw = bytearray()
    for line in lines[start:]:
        if "};" in line:
            break
        raw.extend(int(b, 16) for b in re.findall(r"0x[0-9a-fA-F]{2}", line))
    if compressed:
        if comp_size is not None and len(raw) != comp_size:
            raise RuntimeError(f"{array_name}: compressed {len(raw)} != {comp_size}")
        hdr = struct.pack("<4BL2B", 0x1F, 0x8B, 8, 0, 0, 0, 3)
        out = gzip.decompress(hdr + bytes(raw))
    else:
        out = bytes(raw)
    if len(out) != data_size:
        raise RuntimeError(f"{array_name}: decoded {len(out)} != {data_size}")
    return out


def build_tu102_bootloader(src: str) -> bytes:
    fw = parse_bindata(src, "kgspBinArchiveGspRmBoot_TU102_ucode_image_data")
    desc = parse_bindata(src, "kgspBinArchiveGspRmBoot_TU102_ucode_desc_data")
    total = round_up(24 + len(fw) + len(desc), 256)
    return struct.pack("<6L", 0x10DE, 1, total, 24, 24 + len(desc), len(fw)) + desc + fw


def build_tu116_booter_load(src: str) -> bytes:
    fw = parse_bindata(src, "kgspBinArchiveBooterLoadUcode_TU116_image_prod_data")
    sigs = parse_bindata(src, "kgspBinArchiveBooterLoadUcode_TU116_sig_prod_data")
    patch_loc = struct.unpack("<L", parse_bindata(src, "kgspBinArchiveBooterLoadUcode_TU116_patch_loc_data"))[0]
    fuse_ver, engine_id, ucode_id = struct.unpack(
        "<LLL", parse_bindata(src, "kgspBinArchiveBooterLoadUcode_TU116_patch_meta_data")
    )
    desc = parse_bindata(src, "kgspBinArchiveBooterLoadUcode_TU116_header_prod_data")
    sig_size = len(sigs)
    if sig_size % 16 != 0 or sig_size < 16:
        raise RuntimeError(f"bad TU116 signature size: {sig_size}")
    num_sigs = sig_size // 16
    total = round_up(120 + sig_size + len(fw), 256)
    fw_off = 120 + sig_size
    patch_loc_off = 60 + sig_size
    patch_sig_off = patch_loc_off + 4
    meta_off = patch_sig_off + 4
    num_sig_off = meta_off + 12
    hdr_off = num_sig_off + 4
    return (
        struct.pack("<6L", 0x10DE, 1, total, 24, fw_off, len(fw))
        + struct.pack(
            "<9L",
            60, sig_size, patch_loc_off, patch_sig_off, meta_off, 12,
            num_sig_off, hdr_off, 36,
        )
        + sigs
        + struct.pack("<6L", patch_loc, 0, fuse_ver, engine_id, ucode_id, num_sigs)
        + desc
        + fw
    )


def verify_gsp_elf_version(path: pathlib.Path) -> None:
    data = path.read_bytes()
    if data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
        raise RuntimeError(f"{path.name}: not ELF64-LE")
    shoff = struct.unpack_from("<Q", data, 40)[0]
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 58)
    str_off, str_sz = struct.unpack_from("<QQ", data, shoff + shstrndx * shentsize + 24)
    strtab = data[str_off:str_off + str_sz]
    for i in range(shnum):
        ent = shoff + i * shentsize
        name_off = struct.unpack_from("<I", data, ent)[0]
        end = strtab.index(b"\x00", name_off)
        if strtab[name_off:end] == b".fwversion":
            off, sz = struct.unpack_from("<QQ", data, ent + 24)
            ver = data[off:off + sz]
            if ver != VERSION.encode() + b"\x00":
                raise RuntimeError(f"{path.name}: .fwversion={ver!r}, expected {VERSION}")
            return
    raise RuntimeError(f"{path.name}: missing .fwversion section")


def extract_gsp_from_run(run_path: pathlib.Path, out_file: pathlib.Path, tmpdir: pathlib.Path) -> None:
    extract_dir = tmpdir / "nv-extract"
    subprocess.run(
        ["sh", str(run_path), "--extract-only", "--target", str(extract_dir)],
        check=True,
        stdout=subprocess.DEVNULL,
    )
    src = extract_dir / "firmware" / "gsp_tu10x.bin"
    if not src.exists():
        raise RuntimeError(f"gsp_tu10x.bin not found in {extract_dir}")
    shutil.copy2(src, out_file)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "-o", "--output", type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parent.parent / "build" / "firmware" / "nvidia",
    )
    parser.add_argument("--driver", type=pathlib.Path, help="Local NVIDIA-Linux-x86_64-570.190.run")
    parser.add_argument("--skip-gsp", action="store_true", help="Only fetch the 3 MIT OpenRM boot blobs")
    parser.add_argument("--tmpdir", type=pathlib.Path, default=pathlib.Path("/tmp"))
    args = parser.parse_args()

    args.output.mkdir(parents=True, exist_ok=True)

    print(f"Fetching R{VERSION} Turing/TU117 MIT boot blobs...")
    boot_src = fetch_text(f"{RAW_BASE}/g_bindata_kgspGetBinArchiveGspRmBoot_TU102.c")
    booter_src = fetch_text(f"{RAW_BASE}/g_bindata_kgspGetBinArchiveBooterLoadUcode_TU116.c")
    loader_src = fetch_text(f"{RAW_BASE}/g_bindata_ksec2GetBinArchiveBlUcode_TU102.c")

    outputs = {
        f"tu102-bootloader-{VERSION}.bin": build_tu102_bootloader(boot_src),
        f"tu116-booter-load-{VERSION}.bin": build_tu116_booter_load(booter_src),
        f"tu102-sec2-loader-{VERSION}.bin": parse_bindata(
            loader_src, "ksec2BinArchiveBlUcode_TU102_ucode_image_data"
        ),
    }
    for name, blob in outputs.items():
        want = EXPECTED_SIZES[name]
        if len(blob) != want:
            raise RuntimeError(f"{name}: size {len(blob)} != expected {want}")
        dest = args.output / name
        dest.write_bytes(blob)
        print(f"  wrote {dest} ({len(blob)} bytes)")

    gsp_name = f"tu102-gsp-{VERSION}.bin"
    gsp_dest = args.output / gsp_name
    if not args.skip_gsp:
        with tempfile.TemporaryDirectory(prefix="nv570-", dir=args.tmpdir) as td:
            tmpdir = pathlib.Path(td)
            if args.driver:
                run_path = args.driver.resolve()
            else:
                run_path = tmpdir / f"NVIDIA-Linux-x86_64-{VERSION}.run"
                print(f"Downloading {DRIVER_URL} into {run_path}...")
                subprocess.run(
                    ["curl", "-fL", "--retry", "3", "-o", str(run_path), DRIVER_URL],
                    check=True,
                )
            extract_gsp_from_run(run_path, gsp_dest, tmpdir)
        size = gsp_dest.stat().st_size
        if size != EXPECTED_SIZES[gsp_name]:
            raise RuntimeError(f"{gsp_name}: size {size} != expected {EXPECTED_SIZES[gsp_name]}")
        verify_gsp_elf_version(gsp_dest)
        print(f"  wrote {gsp_dest} ({size} bytes, .fwversion={VERSION})")

    print("Done.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
#
# modules/xjgpu/build_ko.sh
# Build the XJ380m-gpu SpaceKernel loadable module (xjgpu.ko).
#
# Usage: modules/xjgpu/build_ko.sh <arch> <out-ko>

set -eu

ARCH=${1:?usage: build_ko.sh <arch> <out-ko>}
OUT_KO=${2:?usage: build_ko.sh <arch> <out-ko>}

if [ "$ARCH" != "x86_64" ]; then
    printf 'xjgpu: x86_64-only bare-metal GPU module; skipping for %s\n' "$ARCH" >&2
    exit 0
fi

DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
ROOT=$(CDPATH= cd -- "$DIR/../.." && pwd -P)
CC=${CC:-clang}
CXX=${CXX:-clang++}
LD_CMD=${LD:-ld}
LD_FLAGS="-r -T $DIR/xjgpu.ld"
if "$LD_CMD" --help 2>/dev/null | grep -q -- '--force-group-allocation'; then
    LD_FLAGS="-r --force-group-allocation -T $DIR/xjgpu.ld"
fi

VERMAGIC="6.0-spk $ARCH SMP"

CFLAGS="-target x86_64-unknown-none -mcmodel=kernel -mno-red-zone \
 -mno-sse -mno-mmx -mno-80387 -mno-avx \
 -ffreestanding -fno-builtin -fno-pic -fno-pie -fno-common \
 -fno-stack-protector -fno-asynchronous-unwind-tables -fno-unwind-tables \
 -O2 -Wall -Wextra -Werror -I$ROOT/modules/include"

CXXFLAGS="-target x86_64-unknown-none -mcmodel=kernel -mno-red-zone \
 -mno-sse -mno-mmx -mno-80387 -mno-avx \
 -ffreestanding -fno-builtin -fno-pic -fno-pie -fno-common \
 -fno-stack-protector -fno-asynchronous-unwind-tables -fno-unwind-tables \
 -fno-exceptions -fno-rtti -fno-threadsafe-statics -fno-use-cxa-atexit \
 -std=c++20 -O2 \
 -I$ROOT/modules/include -I$DIR/include -I$DIR/compat"

SOURCES="
amd/probe.cpp
amd/vega10_backend.cpp
amd/vega10_compute_test.cpp
amd/vega10_copy_test.cpp
amd/vega10_firmware.cpp
amd/vega10_mec.cpp
amd/vega10_memory.cpp
amd/vega10_psp.cpp
amd/vega10_sdma.cpp
amd/vega_io.cpp
intel/intel_backend.cpp
intel/intel_command.cpp
intel/intel_compute.cpp
intel/intel_device.cpp
intel/intel_display.cpp
intel/intel_memory.cpp
intel/intel_render_ring.cpp
intel/intel_ring.cpp
intel/intel_skylake_backend.cpp
intel/intel_skylake_compute.cpp
intel/intel_skylake_cursor.cpp
intel/intel_skylake_device.cpp
intel/intel_skylake_display.cpp
intel/intel_skylake_render.cpp
intel/intel_skylake_ring.cpp
nvidia/boot.cpp
nvidia/compute_engine.cpp
nvidia/copy_backend.cpp
nvidia/copy_channel.cpp
nvidia/copy_engine.cpp
nvidia/copy_probe.cpp
nvidia/falcon.cpp
nvidia/firmware.cpp
nvidia/gr_channel.cpp
nvidia/gr_probe.cpp
nvidia/gsp_queue.cpp
nvidia/nouveau_hw.cpp
nvidia/probe.cpp
nvidia/scanout.cpp
svga/svga_command.cpp
svga/svga_dx_pixel.cpp
svga/svga_fifo.cpp
svga/svga_guest.cpp
svga/svga_io.cpp
svga/svga_memory.cpp
svga/svga_selftest.cpp
svga/vmware_backend.cpp
svga/vmware_svga.cpp
module.cpp
spk_xjgpu.cpp
"

TMPDIR=$(mktemp -d "${TMPDIR:-/tmp}/xjgpu-build.XXXXXX")
trap 'rm -rf "$TMPDIR"' EXIT

JOBS=$(nproc 2>/dev/null || echo 4)
"$CC" $CFLAGS -DSPK_VERMAGIC="\"$VERMAGIC\"" -c "$DIR/spk_hal_c.c" -o "$TMPDIR/spk_hal_c.o"
OBJS="$TMPDIR/spk_hal_c.o"
PIDS=""
ACTIVE=0

compile_one() {
    src=$1
    obj=$2
    "$CXX" $CXXFLAGS -DSPK_VERMAGIC="\"$VERMAGIC\"" -c "$DIR/$src" -o "$obj"
}

for src in $SOURCES; do
    rel=$(printf '%s' "$src" | tr '/' '_')
    obj="$TMPDIR/${rel%.cpp}.o"
    OBJS="$OBJS $obj"
    compile_one "$src" "$obj" &
    PIDS="$PIDS $!"
    ACTIVE=$((ACTIVE + 1))
    if [ "$ACTIVE" -ge "$JOBS" ]; then
        for pid in $PIDS; do
            wait "$pid"
        done
        PIDS=""
        ACTIVE=0
    fi
done

for pid in $PIDS; do
    wait "$pid"
done

mkdir -p "$(dirname -- "$OUT_KO")"
"$LD_CMD" $LD_FLAGS -o "$OUT_KO" $OBJS
printf 'module: xjgpu -> %s\n' "$OUT_KO"

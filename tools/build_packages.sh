#!/bin/sh
#       tools/build_packages.sh
#       Reproducibly build the SpaceOS base, hello and sudo packages
#
#       2026/11/23 By JiTianYu391
#       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BUILD=${BUILD:-$ROOT/build}
REPO=${REPO:-$ROOT/build/repo/x86_64}
ARCH=${ARCH:-x86_64}
HOST_BIN=${HOST_BIN:-$ROOT/target/release/spk-host}
MUSL_TARGET=x86_64-unknown-linux-musl
TOOLCHAIN=${RUSTUP_TOOLCHAIN:-nightly-2026-05-24}

if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then
    SOURCE_DATE_EPOCH=$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || echo 0)
fi
export SOURCE_DATE_EPOCH
export RUSTUP_TOOLCHAIN="$TOOLCHAIN"
export CC_x86_64_unknown_linux_musl=${CC_x86_64_unknown_linux_musl:-clang}
export AR_x86_64_unknown_linux_musl=${AR_x86_64_unknown_linux_musl:-ar}

if [ ! -f "$ROOT/build/userland/libsplibc.a" ]; then
    "$ROOT/tools/build_userland.sh"
fi
if [ ! -x "$ROOT/build/userland/busybox" ]; then
    "$ROOT/tools/build_busybox.sh"
fi

( cd /tmp && cargo build \
    --manifest-path "$ROOT/user/spk/Cargo.toml" \
    -p spk --bins --release --target "$MUSL_TARGET" \
    --target-dir "$ROOT/target" ) 
( cd /tmp && cargo build \
    --manifest-path "$ROOT/user/spk/Cargo.toml" \
    -p spk --release --target-dir "$ROOT/target" )
( cd /tmp && cargo build \
    --manifest-path "$ROOT/user/spk/Cargo.toml" \
    -p spk-host --release --target-dir "$ROOT/target" )
( cd /tmp && cargo build \
    --manifest-path "$ROOT/user/sudo/Cargo.toml" \
    --bins --release --target "$MUSL_TARGET" \
    --target-dir "$ROOT/target" )

"$ROOT/packages/space-store/build.sh" "$BUILD/packages/space-store"
"$ROOT/packages/spime/build.sh" "$BUILD/packages/spime"
"$ROOT/packages/font-hack/build.sh" "$BUILD/packages/font-hack"
"$ROOT/packages/font-carlito/build.sh" "$BUILD/packages/font-carlito"
"$ROOT/packages/font-croscore/build.sh" "$BUILD/packages/font-croscore"
"$ROOT/packages/spui-askpass/build.sh" "$BUILD/packages/spui-askpass"
"$ROOT/packages/space-editor/build.sh" "$BUILD/packages/space-editor"
"$ROOT/packages/hello/build.sh" 0.1.0 "$BUILD/packages/hello-0.1.0"
"$ROOT/packages/hello/build.sh" 0.2.0 "$BUILD/packages/hello-0.2.0"
"$ROOT/packages/sudo/build.sh" "$BUILD/packages/sudo"
"$ROOT/packages/theme-winxp/build.sh" "$BUILD/packages/theme-winxp"
"$ROOT/packages/theme-aqua/build.sh" "$BUILD/packages/theme-aqua"
"$ROOT/packages/theme-ambiance/build.sh" "$BUILD/packages/theme-ambiance"
"$ROOT/packages/base-core/build.sh" "$BUILD/packages/base-core"
"$ROOT/packages/base/build.sh" "$BUILD/packages/base"
"$ROOT/packages/spk-runtime/build.sh" "$BUILD/packages/spk-runtime"

rm -rf "$BUILD/packages/meta" "$REPO"
install -d -m 0755 "$BUILD/packages/meta" "$REPO"

write_buildinfo() {
    name=$1
    version=$2
    directory=$3
    {
        printf 'format = 1\n'
        printf 'package = "%s"\n' "$name"
        printf 'version = "%s"\n' "$version"
        printf 'arch = "%s"\n' "$ARCH"
        printf 'abi = "spaceos-1"\n'
        printf 'source_date_epoch = %s\n' "$SOURCE_DATE_EPOCH"
        printf 'builder = "SpaceOS reproducible packages"\n'
    } > "$directory/.BUILDINFO"
    chmod 0644 "$directory/.BUILDINFO"
}

pack_one() {
    name=$1
    version=$2
    manifest=$3
    staging=$4
    meta=$BUILD/packages/meta/$name
    install -d -m 0755 "$meta"
    cp "$manifest" "$meta/manifest.toml"
    write_buildinfo "$name" "$version" "$meta"
    "$HOST_BIN" pack \
        --manifest "$meta/manifest.toml" \
        --root "$staging" \
        --output "$REPO" \
        --level 19
}

pack_one space-store 1.0.0-7 "$ROOT/packages/space-store/manifest.toml" "$BUILD/packages/space-store"
pack_one spui-askpass 1.0.0-1 "$ROOT/packages/spui-askpass/manifest.toml" "$BUILD/packages/spui-askpass"
pack_one space-editor 1.0.0-4 "$ROOT/packages/space-editor/manifest.toml" "$BUILD/packages/space-editor"
pack_one font-hack 1.0.0-1 "$ROOT/packages/font-hack/manifest.toml" "$BUILD/packages/font-hack"
pack_one font-carlito 1.0.0-1 "$ROOT/packages/font-carlito/manifest.toml" "$BUILD/packages/font-carlito"
pack_one font-croscore 1.0.0-2 "$ROOT/packages/font-croscore/manifest.toml" "$BUILD/packages/font-croscore"
pack_one spime 1.0.0-1 "$ROOT/packages/spime/manifest.toml" "$BUILD/packages/spime"
pack_one hello 0.1.0-2 "$ROOT/packages/hello/manifest.toml" "$BUILD/packages/hello-0.1.0"
pack_one hello 0.2.0-2 "$ROOT/packages/hello/manifest-0.2.0.toml" "$BUILD/packages/hello-0.2.0"
pack_one sudo 0.1.0-5 "$ROOT/packages/sudo/manifest.toml" "$BUILD/packages/sudo"
pack_one base-core 1.0.0-12 "$ROOT/packages/base-core/manifest.toml" "$BUILD/packages/base-core"
pack_one base 1.0.0-7 "$ROOT/packages/base/manifest.toml" "$BUILD/packages/base"
pack_one theme-winxp 1.0.0-9 "$ROOT/packages/theme-winxp/manifest.toml" "$BUILD/packages/theme-winxp"
pack_one theme-aqua 1.0.0-6 "$ROOT/packages/theme-aqua/manifest.toml" "$BUILD/packages/theme-aqua"
pack_one theme-ambiance 1.0.0-6 "$ROOT/packages/theme-ambiance/manifest.toml" "$BUILD/packages/theme-ambiance"
pack_one spk-runtime 1.0.0-10 "$ROOT/packages/spk-runtime/manifest.toml" "$BUILD/packages/spk-runtime"

printf 'reproducible packages in %s\n' "$REPO"

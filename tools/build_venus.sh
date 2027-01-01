#!/usr/bin/env bash
# Build only the SpaceOS x86-64 Mesa Venus ICD. Requires Meson, Ninja, the
# Mesa Python build dependencies and development packages for libdrm,
# X11/XCB (DRI3, Present, sync, xshmfence), Wayland, zlib and zstd.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p build/downloads
work=$(mktemp -d "$PWD/build/venus-build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

fetch() {
    local url=$1 archive=$2 digest=$3
    if [[ ! -f $archive ]]; then
        curl -fLSs --retry 3 "$url" -o "$work/download"
        printf '%s  %s\n' "$digest" "$work/download" | sha256sum -c -
        mv "$work/download" "$archive"
    else
        printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
    fi
}

mesa=build/downloads/mesa-26.3.3.tar.xz
protocol=build/downloads/venus-protocol-1.1.3.tar.gz
fetch https://archive.mesa3d.org/mesa-26.3.3.tar.xz "$mesa" \
    36d5dd6f96244ceb3ab27e93cd20da63c8c57800151d032955d4d7adc81df025
fetch https://deb.debian.org/debian/pool/main/v/venus-protocol/venus-protocol_1.1.3.orig.tar.gz "$protocol" \
    783be597c8442b40577aea9e17ecf144158bcf124b6e10ff65c94254fc51e067

tar -xf "$mesa" -C "$work"
src="$work/mesa-26.3.3"
mkdir "$src/subprojects/venus-protocol-1.1.3"
tar -xf "$protocol" --strip-components=1 -C "$src/subprojects/venus-protocol-1.1.3"
patch --batch --fuzz=0 -d "$src" -p1 <tools/mesa-venus-prime.patch
meson setup "$work/out" "$src" --wrap-mode=nodownload --prefix=/usr --libdir=lib \
    -Dbuildtype=release -Dplatforms=x11,wayland -Dvulkan-drivers=virtio \
    -Dgallium-drivers= -Dglx=disabled -Degl=disabled -Dgbm=disabled \
    -Dllvm=disabled -Dopengl=false -Dgles1=disabled -Dgles2=disabled \
    -Dvideo-codecs= -Dglvnd=disabled -Dtools= -Dbuild-tests=false
ninja -C "$work/out" src/virtio/vulkan/libvulkan_virtio.so src/virtio/vulkan/virtio_icd.x86_64.json
meson install -C "$work/out" --destdir "$work/install" --no-rebuild --strip
mkdir -p build/venus
mv "$work/install/usr/lib/libvulkan_virtio.so" build/venus/
mv "$work/install/usr/share/vulkan/icd.d/virtio_icd.x86_64.json" build/venus/virtio_icd.json

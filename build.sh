#!/usr/bin/env bash
# Builds the images of the agent and the server: static programs on Alpine.
# With FEATURES=s3 the server can keep its records on S3.
# With ARCH=arm64 they are for 64-bit Arm. This needs no Arm machine.
# Usage: ./build.sh [tag]   (needs docker, wasm-bindgen, and musl-tools with g++, or for arm64
#        "pip install -r .github/arm64-requirements.txt")
set -euo pipefail
cd "$(dirname "$0")"

arch=${ARCH:-amd64}
case $arch in
    amd64) target=x86_64-unknown-linux-musl build=build ;;
    arm64) target=aarch64-unknown-linux-musl build=zigbuild ;;
    *) echo "ARCH must be amd64 or arm64" >&2; exit 1 ;;
esac
out=${CARGO_TARGET_DIR:-target}/$target/release
rustup target add "$target" wasm32-unknown-unknown
web/build.sh

# musl-tools has no C++ compiler. The one C++ file in the build uses only C headers.
if [ "$arch" = amd64 ] && [ -z "${CXX_x86_64_unknown_linux_musl:-}" ]; then
    # A fixed path, because a changed one makes cargo rebuild.
    export CXX_x86_64_unknown_linux_musl="${XDG_CACHE_HOME:-$HOME/.cache}/minobserve-musl-g++"
    mkdir -p "$(dirname "$CXX_x86_64_unknown_linux_musl")"
    printf '#!/bin/sh\nexec g++ -specs /usr/lib/x86_64-linux-musl/musl-gcc.specs -fno-exceptions -fno-rtti "$@"\n' \
        >"$CXX_x86_64_unknown_linux_musl"
    chmod +x "$CXX_x86_64_unknown_linux_musl"
fi
export CXXSTDLIB_x86_64_unknown_linux_musl=""
cargo "$build" --locked --release --target "$target" -p minobserve-agent
cargo "$build" --locked --release --target "$target" -p minobserve-server --features "${FEATURES:-}"
mkdir -p "$out/data"
for part in agent server; do
    mkdir -p "$out/licenses-$part"
    cp LICENSE "$out/licenses-$part/"
    features=
    if [ $part = server ] && [ -n "${FEATURES:-}" ]; then features=minobserve-server/$FEATURES; fi
    ./licenses.py $part "$target" "$out/licenses-$part/THIRD-PARTY.txt" "$out/packages-$part.cdx.json" "$features"
    gzip -9nf "$out/licenses-$part/THIRD-PARTY.txt"
done
[ -z "${NO_IMAGES:-}" ] || exit 0

for part in agent server; do
    # Docker would also use a base image that it has for another platform.
    base=$(sed -n 's/^FROM //p' $part/Dockerfile)
    if [ "$(docker image inspect --format '{{.Architecture}}' "$base" 2>/dev/null)" != "$arch" ]; then
        docker pull --platform "linux/$arch" "$base"
    fi
    docker build --platform "linux/$arch" -t "minobserve-$part:${1:-latest}" -f $part/Dockerfile "$out"
done

#!/bin/bash
# Builds the UI into web/dist, from where the build of the server takes it. Needs the
# wasm32-unknown-unknown target of Rust, and wasm-bindgen-cli in the version of Cargo.lock.
set -euo pipefail
cd "$(dirname "$0")"

dist=dist
target=${CARGO_TARGET_DIR:-target}
version=$(grep -A1 '^name = "wasm-bindgen"$' Cargo.lock | sed -n 's/^version = "\(.*\)"/\1/p')
if [ "$(wasm-bindgen --version 2>/dev/null)" != "wasm-bindgen $version" ]; then
  echo "Run: cargo install --locked wasm-bindgen-cli --version $version" >&2
  exit 1
fi

# the UI links to the source of exactly this version
commit=$(git rev-parse HEAD 2>/dev/null || true)
[ -z "$commit" ] || export MINOBSERVE_SOURCE=${MINOBSERVE_SOURCE:-https://github.com/minobserve/minobserve/tree/$commit}
cargo build --locked --release --target wasm32-unknown-unknown
rm -rf "$dist"
mkdir -p "$dist/assets"
wasm-bindgen --target web --no-typescript --remove-name-section --remove-producers-section --out-dir "$dist/assets" \
  "$target/wasm32-unknown-unknown/release/minobserve_web.wasm"
cp style.css theme.js "$dist/assets/"

# The server lets browsers keep assets/ forever, so a new version needs new names.
add_hash() {
  local hash
  hash=$(sha256sum "$dist/assets/$1" | cut -c1-12)
  mv "$dist/assets/$1" "$dist/assets/${1%.*}-$hash.${1##*.}"
  echo "${1%.*}-$hash.${1##*.}"
}
wasm=$(add_hash minobserve_web_bg.wasm)
script=$(add_hash minobserve_web.js)
style=$(add_hash style.css)
theme=$(add_hash theme.js)
sed -e "s/SCRIPT/$script/" -e "s/WASM/$wasm/" start.js > "$dist/assets/start.js"
start=$(add_hash start.js)
sed -e "s/STYLE/$style/" -e "s/THEME/$theme/" -e "s/START/$start/" index.html > "$dist/index.html"
du -sh "$dist"

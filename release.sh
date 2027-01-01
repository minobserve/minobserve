#!/usr/bin/env bash
# Puts what build.sh has made into the archives of a release.
# Usage: ./release.sh VERSION NAME BUILD OUT   such as ./release.sh 0.1.0 linux-amd64 target/.../release out
set -euo pipefail
version=$1 name=$2 build=$3 out=$4
cd "$(dirname "$0")"
for part in agent server; do
    found=$(sed -n 's/^version = "\(.*\)"/\1/p' $part/Cargo.toml)
    [ "$found" = "$version" ] || { echo "$part has the version $found, not $version" >&2; exit 1; }
done
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for part in agent server; do
    full=minobserve-$part-$version-$name
    mkdir "$work/$full"
    cp "$build/minobserve-$part" $part/README.md CHANGELOG.md "$build/licenses-$part/"* "$work/$full/"
    if [ $part = agent ]; then cp deploy/service/* "$work/$full/"; fi
    chmod -R u=rwX,go=rX "$work/$full"
    # the same content gives the same archive
    tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$(git log -1 --format=%ct)" \
        -C "$work" -cf - "$full" | gzip -9n >"$out/$full.tar.gz"
    cp "$build/packages-$part.cdx.json" "$out/$full.cdx.json"
done

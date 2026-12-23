#!/usr/bin/env bash
# Packages a release build as dist/overture-tiles-<target>.tar.gz with a .sha256 checksum file.
#
#   tools/package.sh <target>   # e.g. aarch64-apple-darwin, after cargo build --release --target <target>
set -euo pipefail

target=${1:?usage: tools/package.sh <target>}
cd "$(dirname "$0")/.."
mkdir -p dist
name="overture-tiles-$target"
tar -czf "dist/$name.tar.gz" -C "target/$target/release" overture-tiles
(cd dist && if command -v sha256sum > /dev/null; then sha256sum "$name.tar.gz"; else shasum -a 256 "$name.tar.gz"; fi > "$name.tar.gz.sha256")
echo "dist/$name.tar.gz"

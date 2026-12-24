#!/usr/bin/env bash
# Builds static GEOS libraries with geos-jts-parity.patch applied, so polygon repair behaves like the JTS
# version in Planetiler, and geos-speed.patch, which speeds up polygon repair without changing its results.
# Needs curl, a C++ compiler and cmake. JOBS sets the build parallelism, CXXFLAGS adds compiler flags.
#
#   tools/build-geos.sh [install prefix, default: target/geos]
#   GEOS_LIB_DIR=target/geos/lib GEOS_VERSION=3.15.0 cargo build --release
set -euo pipefail

version=3.15.0
here="$(cd "$(dirname "$0")" && pwd)"
prefix="${1:-$here/../target/geos}"
mkdir -p "$prefix"
prefix="$(cd "$prefix" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

curl -sSfL "https://download.osgeo.org/geos/geos-$version.tar.bz2" | tar xj -C "$work"
cd "$work/geos-$version"
patch -p1 < "$here/geos-jts-parity.patch"
patch -p1 < "$here/geos-speed.patch"
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTING=OFF \
  -DBUILD_BENCHMARKS=OFF -DBUILD_GEOSOP=OFF -DBUILD_DOCUMENTATION=OFF -DCMAKE_INSTALL_PREFIX="$prefix" \
  -DCMAKE_INSTALL_LIBDIR=lib -DCMAKE_POSITION_INDEPENDENT_CODE=ON
cmake --build build --parallel "${JOBS:-$(getconf _NPROCESSORS_ONLN)}"
cmake --install build > /dev/null

echo "built patched GEOS $version into $prefix"
echo "build with: GEOS_LIB_DIR=$prefix/lib GEOS_VERSION=$version cargo build --release"

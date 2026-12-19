#!/bin/sh
# Installs a built libmfdk with mfdk.h, mfdk.pc and the CMake package
# mfdk under a prefix:
#   install.sh <path to libmfdk_c.so> <prefix>
set -eu

here=$(cd "$(dirname "$0")" && pwd)
lib=$1
prefix=$2
major=$(sed -n 's/^#define MFDK_ABI_MAJOR //p' "$here/include/mfdk.h")
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/../../Cargo.toml" | head -n 1)
subst() { sed -e "s/@version@/$version/" -e "s/@major@/$major/" "$1" > "$2"; }

mkdir -p "$prefix/include" "$prefix/lib/pkgconfig" "$prefix/lib/cmake/mfdk"
install -m 0755 "$lib" "$prefix/lib/libmfdk.so.$major"
ln -sf "libmfdk.so.$major" "$prefix/lib/libmfdk.so"
install -m 0644 "$here/include/mfdk.h" "$prefix/include/mfdk.h"
subst "$here/pkg/mfdk.pc.in" "$prefix/lib/pkgconfig/mfdk.pc"
subst "$here/pkg/mfdkConfig.cmake.in" "$prefix/lib/cmake/mfdk/mfdkConfig.cmake"
subst "$here/pkg/mfdkConfigVersion.cmake.in" "$prefix/lib/cmake/mfdk/mfdkConfigVersion.cmake"

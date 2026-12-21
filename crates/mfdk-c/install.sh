#!/bin/sh
# Installs the C libraries cargo built into a profile directory, such as
# target/release after
#   cargo build --release -p mfdk-c -p mfdk-libm -p mfdk-c-harness
# under a prefix: libmfdk.so with mfdk.h, the libm archive, the harness
# archive with mfdk_harness.h, mfdk-libm-check, and the pkg-config
# modules and CMake package mfdk, the libm crate's licence, and the
# licence and notice of the AMWA models libmfdk.so embeds.
#   install.sh <profile dir> <prefix>
set -eu

here=$(cd "$(dirname "$0")" && pwd)
built=$1
prefix=$2
major=$(sed -n 's/^#define MFDK_ABI_MAJOR //p' "$here/include/mfdk.h")
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/../../Cargo.toml" | head -n 1)
# What a Rust static library needs from the system on linux-gnu.
native='-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc'
# Floating point a C function is built with: no contraction to FMA,
# which only some CPUs have, and no fast math.
fp='-ffp-contract=off -fno-fast-math'
# The libm archive's functions, which the compiler must not replace.
nobuiltin=$(sed 's/^/-fno-builtin-/' "$here/../mfdk-libm/functions.txt" | tr '\n' ' ')
subst() {
    sed -e "s/@version@/$version/" -e "s/@major@/$major/" -e "s/@native@/$native/" \
        -e "s/@fp@/$fp/" -e "s/@nobuiltin@/$nobuiltin/" "$1" > "$2"
}

mkdir -p "$prefix/bin" "$prefix/include" "$prefix/lib/pkgconfig" "$prefix/lib/cmake/mfdk" \
    "$prefix/share/doc/mfdk"
install -m 0755 "$built/libmfdk_c.so" "$prefix/lib/libmfdk.so.$major"
ln -sf "libmfdk.so.$major" "$prefix/lib/libmfdk.so"
install -m 0644 "$built/libmfdk_libm.a" "$built/libmfdk_harness.a" "$prefix/lib/"
install -m 0644 "$here/include/mfdk.h" "$here/../mfdk-c-harness/include/mfdk_harness.h" \
    "$prefix/include/"
install -m 0755 "$here/libm-check.sh" "$prefix/bin/mfdk-libm-check"
# Both archives hold the libm crate's code, so its MIT notice goes with
# them, from the source cargo built.
libm=$(awk '/^name = "libm"$/ { getline; gsub(/"/, "", $3); print $3 }' "$here/../../Cargo.lock")
set -- "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"libm-$libm"/LICENSE.txt
install -m 0644 "$1" "$prefix/share/doc/mfdk/libm-LICENSE.txt"
# libmfdk.so embeds the AMWA models of mfdk-nmos.
for f in LICENSE NOTICE; do
    install -m 0644 "$here/../mfdk-nmos/models/$f" "$prefix/share/doc/mfdk/nmos-models-$f"
done
for pc in mfdk mfdk-libm mfdk-harness; do
    subst "$here/pkg/$pc.pc.in" "$prefix/lib/pkgconfig/$pc.pc"
done
subst "$here/pkg/mfdkConfig.cmake.in" "$prefix/lib/cmake/mfdk/mfdkConfig.cmake"
subst "$here/pkg/mfdkConfigVersion.cmake.in" "$prefix/lib/cmake/mfdk/mfdkConfigVersion.cmake"

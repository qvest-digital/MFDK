#!/bin/sh
# Prints the domain runtime key for libmxl commit $1 and the library
# directory $2: dr-<first 8 hex of the commit>-<first 12 hex of a sha256>.
# The sha256 is taken over the sha256sum lines of the regular files named
# libmxl.so* in $2, sorted by name; symbolic links do not count.
set -eu

commit=$1 dir=$2

files=$(cd "$dir" && find . -maxdepth 1 -type f -name 'libmxl.so*' -printf '%P\n' | LC_ALL=C sort)
if [ -z "$files" ]; then
    echo "no libmxl.so* file in $dir" >&2
    exit 1
fi

# An assignment, not a pipe, so a file sha256sum cannot read stops the script.
# shellcheck disable=SC2086 # file names are words without spaces
lines=$(cd "$dir" && sha256sum $files)
sum=$(printf '%s\n' "$lines" | sha256sum)
printf 'dr-%.8s-%.12s\n' "$commit" "$sum"

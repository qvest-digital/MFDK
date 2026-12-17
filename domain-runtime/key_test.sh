#!/bin/sh
# Tests key.sh: the key covers the bytes and names of the regular libmxl.so*
# files and nothing else.
set -eu

key=$(dirname "$0")/key.sh
commit=0123456789abcdef0123456789abcdef01234567
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

printf 'library' > "$dir/libmxl.so.1.1"
ln -s libmxl.so.1.1 "$dir/libmxl.so.1"
ln -s libmxl.so.1 "$dir/libmxl.so"
printf 'other' > "$dir/libother.so"

# sha256 of the line "<sha256 of 'library'>  libmxl.so.1.1".
want=dr-01234567-2a2bf8e8b47b
got=$("$key" "$commit" "$dir")
[ "$got" = "$want" ] || fail "key $got, want $want"

rm "$dir/libmxl.so" "$dir/libother.so"
[ "$("$key" "$commit" "$dir")" = "$want" ] || fail "a symlink or another library changed the key"

printf 'library2' > "$dir/libmxl.so.1.1"
[ "$("$key" "$commit" "$dir")" != "$want" ] || fail "changed bytes kept the key"

printf 'library' > "$dir/libmxl.so.1.1"
mv "$dir/libmxl.so.1.1" "$dir/libmxl.so.1.2"
[ "$("$key" "$commit" "$dir")" != "$want" ] || fail "a renamed file kept the key"

chmod 000 "$dir/libmxl.so.1.2"
[ ! -r "$dir/libmxl.so.1.2" ] || fail "mode 000 left the library readable; run as a user other than root"
if "$key" "$commit" "$dir" >/dev/null 2>&1; then fail "an unreadable library has a key"; fi

rm "$dir"/libmxl.so*
if "$key" "$commit" "$dir" 2>/dev/null; then fail "a directory without libmxl has a key"; fi

echo "key.sh: ok"

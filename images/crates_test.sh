#!/bin/sh
# Tests images/crates.sh on binaries carrying a hand-made .dep-v0
# section for mfdk-c: it lists the crates both in the section and in
# cargo tree, leaving out one only the section lists and build-time and
# workspace crates and the trees of packages resolved alongside, lists a
# crate once however many binaries hold it, writes an SPDX expression
# for a licence written with '/', and takes the texts in images/licenses
# for a crate that publishes none, and adds those of the AMWA models
# mfdk-nmos embeds. It fails on a binary whose section
# lacks a crate of the tree and on one without the section. Runs in the
# workspace after a build, offline.
# usage: crates_test.sh TRIPLE
set -eu

triple=$1
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

cargo tree --locked --offline -p mfdk-c --target "$triple" -e normal,no-proc-macro \
    --prefix none --format '{p}' | grep -v ' (/' | awk '{ sub(/^v/, "", $2); print $1, $2 }' |
    sort -u > "$tmp/tree"
for c in maplit openraft; do
    grep -q "^$c " "$tmp/tree" || fail "mfdk-c no longer depends on $c, which the test needs"
done
cargo metadata --locked --offline --format-version 1 --filter-platform "$triple" |
    jq -r '.packages[] | select(.source != null) | "\(.name) \(.version)"' | sort -u > "$tmp/registry"
extra=$(comm -13 "$tmp/tree" "$tmp/registry" | head -n 1)
[ -n "$extra" ] || fail "every registry crate is in mfdk-c's tree"

# list FILE: the crates in FILE as .dep-v0 packages.
list() { jq -R 'split(" ") | {name: .[0], version: .[1], source: "crates.io"}' "$1" | jq -s -c '.'; }
# bin NAME PACKAGES: a program whose .dep-v0 lists the JSON array PACKAGES.
bin() {
    printf '{"packages":%s}' "$2" |
        python3 -I -c 'import sys, zlib; sys.stdout.buffer.write(zlib.compress(sys.stdin.buffer.read()))' \
        > "$tmp/$1.dep"
    printf 'int main(void) { return 0; }\n' | cc -x c - -o "$tmp/$1"
    objcopy --add-section ".dep-v0=$tmp/$1.dep" "$tmp/$1"
}

echo "$extra" > "$tmp/extra"
list "$tmp/extra" > "$tmp/extra.json"
bin a "$(list "$tmp/tree" | jq -c --slurpfile e "$tmp/extra.json" '. + $e[0] + [
    {name: "mfdk-c", version: "0.0.0", source: "local", root: true},
    {name: "proc-macro2", version: "1.0.0", source: "crates.io", kind: "build"}]')"
# mfdk-libm's tree holds a crate mfdk-c's does not, which a's list lacks.
"$here/crates.sh" "$triple" "$tmp/notices" "$tmp/a:mfdk-c,mfdk-libm" "$tmp/a:mfdk-c" \
    > "$tmp/sbom.json" ||
    fail "crates.sh failed"
jq -r '.components[] | "\(.name) \(.version)"' "$tmp/sbom.json" | sort > "$tmp/got"
cmp -s "$tmp/got" "$tmp/tree" || fail "the SBOM does not list mfdk-c's tree: $(diff "$tmp/tree" "$tmp/got")"
jq -e '.components[] | select(.name == "maplit") | .licenses == [{expression: "MIT OR Apache-2.0"}]' \
    "$tmp/sbom.json" > /dev/null || fail "maplit's licence is not MIT OR Apache-2.0"
while read -r name version; do
    grep -q "^$name $version (" "$tmp/notices" || fail "the notices lack $name $version"
done < "$tmp/tree"
[ "$(grep -c '^AMWA MS-05-02 ' "$tmp/notices")" = 1 ] ||
    fail "the notices do not name the AMWA models once"
grep -qF 'THIS AMWA SPECIFICATION IS BEING OFFERED' "$tmp/notices" ||
    fail "the notices lack the AMWA NOTICE"

lacking=$(head -n 1 "$tmp/tree")
sed 1d "$tmp/tree" > "$tmp/short"
bin b "$(list "$tmp/short")"
! "$here/crates.sh" "$triple" "$tmp/notices" "$tmp/b:mfdk-c" > /dev/null 2> "$tmp/err" ||
    fail "a binary whose list lacks $lacking passed"
grep -qF "lacks $lacking" "$tmp/err" || fail "the lacking crate is not named: $(cat "$tmp/err")"

printf 'int main(void) { return 0; }\n' | cc -x c - -o "$tmp/plain"
! "$here/crates.sh" "$triple" "$tmp/notices" "$tmp/plain:mfdk-c" > /dev/null 2> "$tmp/err" ||
    fail "a binary without a crate list passed"
grep -q 'carries no crate list' "$tmp/err" || fail "no reason given: $(cat "$tmp/err")"
echo "crates.sh: ok"

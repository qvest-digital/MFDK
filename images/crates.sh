#!/bin/sh
# Prints the crates BINARY... link as a CycloneDX fragment and writes
# their licence texts to NOTICES. A binary's crates are those both in
# the list cargo-auditable embeds in its .dep-v0 section and in cargo
# tree's normal dependencies, without proc macros, of ROOT for TRIPLE,
# with PACKAGE... resolved alongside it as the build that made the
# binary did; the workspace's own crates are left out. The list holds
# the optional dependencies of the resolve, built or not, so it alone
# lists too many; a crate of the tree it lacks fails. Licences and
# sources come from cargo metadata. A crate whose source holds no
# licence text takes the texts in images/licenses/<crate>-<version>/,
# from its repository at its tag. A binary whose tree holds mfdk-nmos
# embeds the AMWA models of its models/ directory, whose LICENSE and
# NOTICE follow the crates' texts. A binary without the section and a
# crate without licence texts fail. Runs offline, after the build.
# usage: crates.sh TRIPLE NOTICES BINARY:ROOT[,PACKAGE...]...
set -eu

if [ $# -lt 3 ]; then
    echo "usage: $0 TRIPLE NOTICES BINARY:ROOT[,PACKAGE...]..." >&2
    exit 2
fi
triple=$1 notices=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
: > "$tmp/crates"
for arg in "$@"; do
    bin=${arg%:*} packages=${arg##*:}
    root=${packages%%,*}
    objcopy --dump-section ".dep-v0=$tmp/dep" "$bin" 2> /dev/null
    if [ ! -s "$tmp/dep" ]; then
        echo "$bin carries no crate list" >&2
        exit 1
    fi
    # The section is zlib-compressed JSON. The tree holds neither
    # build-time nor workspace crates, so the intersection drops them.
    python3 -I -c '
import json, sys, zlib
with open(sys.argv[1], "rb") as f:
    for p in json.loads(zlib.decompress(f.read()))["packages"]:
        print(p["name"], p["version"])
' "$tmp/dep" | sort -u > "$tmp/listed"
    rm "$tmp/dep"
    # --prefix depth starts each line with its depth; the lines from one
    # root at depth 0 to the next are that root's tree.
    # shellcheck disable=SC2046
    cargo tree --locked --offline $(printf ' -p %s' $(echo "$packages" | tr , ' ')) \
        --target "$triple" -e normal,no-proc-macro --prefix depth --format '{p}' > "$tmp/all"
    awk -v root="$root" '
        /^0/ { in_root = ($1 == "0" root) }
        in_root && $1 ~ /^[0-9]+mfdk-nmos$/ { gsub(/[()]/, "", $3); print $3 "/models" }
    ' "$tmp/all" >> "$tmp/models"
    awk -v root="$root" '
        /^0/ { in_root = ($1 == "0" root) }
        in_root && /^[1-9]/ && !/ \(\// { sub(/^[0-9]+/, ""); sub(/^v/, "", $2); print $1, $2 }
    ' "$tmp/all" | sort -u > "$tmp/tree"
    if [ ! -s "$tmp/tree" ]; then
        echo "$bin: cargo tree lists no crate for $root" >&2
        exit 1
    fi
    comm -23 "$tmp/tree" "$tmp/listed" > "$tmp/lacking"
    if [ -s "$tmp/lacking" ]; then
        sed "s|^|$bin lacks |" "$tmp/lacking" >&2
        exit 1
    fi
    comm -12 "$tmp/tree" "$tmp/listed" >> "$tmp/crates"
done
sort -u -o "$tmp/crates" "$tmp/crates"

cargo metadata --locked --offline --format-version 1 --filter-platform "$triple" > "$tmp/metadata"
jq -R 'split(" ") | {name: .[0], version: .[1]}' "$tmp/crates" | jq -s --slurpfile m "$tmp/metadata" '
    [.[] as $c | $m[0].packages[] | select(.name == $c.name and .version == $c.version and .source != null)]
    | map(.license |= (if . then gsub(" */ *"; " OR ") else . end))
' > "$tmp/packages"

: > "$notices"
jq -r '.[] | [.name, .version, (.license // "NOASSERTION"), (.manifest_path | rtrimstr("/Cargo.toml")),
    (.license_file // "")] | @tsv' "$tmp/packages" |
    while IFS="$(printf '\t')" read -r name version licence dir file; do
        if [ -n "$file" ]; then
            texts="$dir/$file"
        else
            texts=$(find "$dir" -maxdepth 1 -type f \
                \( -iname 'licen[cs]e*' -o -iname 'copying*' -o -iname 'notice*' \) | sort)
        fi
        if [ -z "$texts" ] && [ -d "$here/licenses/$name-$version" ]; then
            texts=$(find "$here/licenses/$name-$version" -type f | sort)
        fi
        if [ -z "$texts" ]; then
            echo "$name $version: no licence text in $dir or $here/licenses/$name-$version" >&2
            echo "$name" >> "$tmp/missing"
            continue
        fi
        printf '%s %s (%s)\n\n' "$name" "$version" "$licence"
        for t in $texts; do
            cat "$t"
            echo
        done
        printf '%s\n\n' '----------------------------------------------------------------------'
    done >> "$notices"
sort -u "$tmp/models" | while read -r dir; do
    printf 'AMWA MS-05-02 and NMOS control feature set models (Apache-2.0)\n\n'
    cat "$dir/LICENSE"
    echo
    cat "$dir/NOTICE"
    printf '\n%s\n\n' '----------------------------------------------------------------------'
done >> "$notices"
[ ! -s "$tmp/missing" ] || exit 1

jq '{bomFormat: "CycloneDX", specVersion: "1.6", components: [.[] | {
        type: "library", name, version, purl: "pkg:cargo/\(.name)@\(.version)"
    } + (if .license then {licenses: [{expression: .license}]} else {} end)]}' "$tmp/packages"

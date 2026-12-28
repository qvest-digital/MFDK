#!/bin/bash
# Checks that images/Dockerfile locks its cache mounts, that every RUN
# that builds into a shared /target cache touches its sources first, and
# that the two make cargo build each checkout's own sources: a tree whose
# files are older than the output in such a cache, as a checkout of an
# older commit is, and two trees built at once. Needs docker buildx.
set -eu
dockerfile=$(dirname "$0")/Dockerfile
touch_line='find . -type f -exec touch {} +'
fail() { echo "FAIL: $*"; exit 1; }

# Each RUN instruction on one line, its continuation lines joined.
runs=$(awk '/^RUN /{r=1; i=""} r{l=$0; sub(/\\$/, "", l); i=i l; if ($0 !~ /\\$/) {print i; r=0}}' "$dockerfile")
cached=$(grep -c 'target=/target' <<< "$runs" || true)
[ "$cached" -gt 0 ] || fail "no RUN builds into a /target cache"
touched=$(grep 'target=/target' <<< "$runs" | grep -cF "$touch_line" || true)
[ "$touched" = "$cached" ] || fail "$((cached - touched)) of $cached RUNs into a /target cache do not touch the sources"
echo "ok: the $cached RUNs into a /target cache touch the sources"
unlocked=$(grep -- '--mount=type=cache' "$dockerfile" | grep -v 'sharing=locked' || true)
[ -z "$unlocked" ] || fail "cache mounts without sharing=locked: $unlocked"
echo "ok: every cache mount is locked"

base=$(sed -n 's/^FROM \(rust:[^ ]*\) AS build$/\1/p' "$dockerfile")
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

# tree NAME PAUSE: a package that prints NAME, built into the cache mount
# PAUSE seconds after the touch.
tree() {
    mkdir -p "$t/$1/src"
    printf '[package]\nname = "tool"\nversion = "0.1.0"\nedition = "2024"\n' > "$t/$1/Cargo.toml"
    printf 'fn main() { println!("%s"); }\n' "$1" > "$t/$1/src/main.rs"
    # A file of this run's own, so the RUN is not taken from the layer
    # cache; --no-cache would empty the cache mount as well.
    echo "$t $1" > "$t/$1/run"
    cat > "$t/$1/Dockerfile" <<EOF
FROM $base
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=mfdk-cache-test,target=/target,sharing=locked \\
    $touch_line \\
 && sleep $2 \\
 && CARGO_TARGET_DIR=/target cargo build -q \\
 && test "\$(/target/debug/tool)" = $1
EOF
}
build() {
    docker buildx build --progress=plain --output type=cacheonly "$t/$1" > "$t/$1.log" 2>&1 \
        || fail "the $1 tree built the other's output: $(tail -n 5 "$t/$1.log")"
}

tree new 0
tree old 0
find "$t/old" -exec touch -d '2 days ago' {} +
build new
build old
echo "ok: an older tree rebuilds over a newer one's output"

# The pause is there for both to touch before either builds, which the
# lock prevents.
tree one 10
tree two 10
build one & one=$!
build two & two=$!
rc=0
wait "$one" || rc=1
wait "$two" || rc=1
[ "$rc" = 0 ] || exit 1
echo "ok: of two trees built at once each builds its own output"

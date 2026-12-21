#!/bin/bash
# Checks that every RUN of images/Dockerfile that builds into a shared
# /target cache touches its sources first, and that the same touch makes
# cargo rebuild a tree whose files are older than the output in such a
# cache, as a checkout of an older commit is. Needs docker buildx.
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

# The same package twice into one cache mount: a newer tree, then an
# older one whose files keep times from before the newer one's build.
base=$(sed -n 's/^FROM \(rust:[^ ]*\) AS build$/\1/p' "$dockerfile")
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
for v in new old; do
    mkdir -p "$t/$v/src"
    printf '[package]\nname = "tool"\nversion = "0.1.0"\nedition = "2024"\n' > "$t/$v/Cargo.toml"
    printf 'fn main() { println!("%s"); }\n' "$v" > "$t/$v/src/main.rs"
    # A file of this run's own, so the RUN is not taken from the layer
    # cache; --no-cache would empty the cache mount as well.
    echo "$t $v" > "$t/$v/run"
    cat > "$t/$v/Dockerfile" <<EOF
FROM $base
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=mfdk-cache-test,target=/target \\
    $touch_line \\
 && CARGO_TARGET_DIR=/target cargo build -q \\
 && test "\$(/target/debug/tool)" = $v
EOF
done
find "$t/old" -exec touch -d '2 days ago' {} +
for v in new old; do
    docker buildx build --progress=plain --output type=cacheonly "$t/$v" > "$t/$v.log" 2>&1 \
        || fail "the $v tree built the other's output: $(tail -n 5 "$t/$v.log")"
done
echo "ok: an older tree rebuilds over a newer one's output"

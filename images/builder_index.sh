#!/bin/bash
# Older scaffolds pin the builder by commit. Both tags must resolve to
# the same index so one signature covers both references.
set -euo pipefail
image=$1 version=$2 commit=$3
shift 3
docker buildx imagetools create -t "$image:$version" -t "$image:$commit" "$@"
digest() {
    docker buildx imagetools inspect "$image:$1" --format '{{json .Manifest}}' | jq -er .digest
}
released=$(digest "$version")
pinned=$(digest "$commit")
if [ "$released" != "$pinned" ]; then
    echo "$image:$version is $released but $image:$commit is $pinned" >&2
    exit 1
fi

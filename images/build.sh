#!/bin/sh
# Builds a target of images/Dockerfile natively for the arch of the Docker
# daemon over DOMAIN_RUNTIME, the /opt/mxl tree domain-runtime/build.sh
# exports, and writes the in-image BOM: bom/bom.yaml with the arch, the
# MFDK version, the domain runtime key and the sha256 of its libmxl. Needs Docker with buildx and
# yq 4. Further arguments go to buildx.
set -eu

if [ $# -lt 2 ]; then
    echo "usage: $0 TARGET DOMAIN_RUNTIME [buildx argument...]" >&2
    exit 2
fi
target=$1 runtime=$2
shift 2

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")

# The builder's mfdk names the commit it is built from, so it is built
# from that commit's tree alone.
rev=$(git -C "$repo" rev-parse HEAD)
if { [ "$target" = builder ] || [ "$target" = builder-host ]; } \
    && [ -n "$(git -C "$repo" status --porcelain)" ]; then
    echo "$0: the builder names commit $rev; build it from a clean tree" >&2
    exit 1
fi

host=$(docker info --format '{{.Architecture}}')
case $host in
    x86_64) arch=amd64 other=aarch64 ;;
    aarch64) arch=arm64 other=x86_64 ;;
    *) echo "MFDK builds no image for this Docker daemon's arch" >&2; exit 1 ;;
esac

key=$(cat "$runtime/share/mfdk/domain-runtime-key")
sha=$(sha256sum "$(readlink -f "$runtime/lib/libmxl.so.1")")
sha=${sha%% *}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
meta=$(mktemp -d)
trap 'rm -rf "$meta"' EXIT
# builder-host is the builder over DOMAIN_RUNTIME for the host's arch
# alone, with no domain runtime for the other.
if [ "$target" = builder-host ]; then
    mkdir "$meta/none"
    set -- --build-context "domain-runtime-$host=$runtime" \
        --build-context "domain-runtime-$other=$meta/none" \
        --build-arg TRIPLES="$host-unknown-linux-gnu" "$@"
    target=builder
fi
ARCH=$arch VERSION=$version KEY=$key SHA=$sha yq -e -o=json -I=0 \
    '. + {"arch": strenv(ARCH), "mfdkVersion": strenv(VERSION), "domainRuntime": strenv(KEY), "libmxlSha256": strenv(SHA)}' \
    "$repo/bom/bom.yaml" > "$meta/bom.json"

docker buildx build "$repo" \
    --file "$here/Dockerfile" \
    --platform "linux/$arch" \
    --target "$target" \
    --build-context domain-runtime="$runtime" \
    --build-context meta="$meta" \
    --build-arg DOMAIN_RUNTIME="$key" \
    --build-arg MFDK_SOURCE_REV="$rev" \
    "$@"

#!/bin/sh
# Builds a target of domain-runtime/Dockerfile natively for the arch of the
# Docker daemon, with the pins of bom/bom.yaml, and exports it to DEST.
# Needs Docker with buildx and yq 4. Further arguments go to buildx.
set -eu

if [ $# -lt 2 ]; then
    echo "usage: $0 runtime|bindings DEST [buildx argument...]" >&2
    exit 2
fi
target=$1 dest=$2
shift 2

here=$(dirname "$0")
bom=$here/../bom/bom.yaml

case $(docker info --format '{{.Architecture}}') in
    x86_64) arch=amd64 ;;
    aarch64) arch=arm64 ;;
    *) echo "the BOM has no baseline for this Docker daemon's arch" >&2; exit 1 ;;
esac

# One assignment per pin, so a key missing from the BOM stops the script.
repository=$(yq -e .libmxl.repository "$bom")
tag=$(yq -e .libmxl.tag "$bom")
commit=$(yq -e .libmxl.commit "$bom")
monitoring_repository=$(yq -e .libmxlMonitoring.repository "$bom")
monitoring_tag=$(yq -e .libmxlMonitoring.tag "$bom")
monitoring_commit=$(yq -e .libmxlMonitoring.commit "$bom")
baseline=$(yq -e ".baselines.$arch" "$bom")

docker buildx build "$here" \
    --platform "linux/$arch" \
    --target "$target" \
    --output "type=local,dest=$dest" \
    --build-arg LIBMXL_REPOSITORY="$repository" \
    --build-arg LIBMXL_TAG="$tag" \
    --build-arg LIBMXL_COMMIT="$commit" \
    --build-arg LIBMXL_MONITORING_REPOSITORY="$monitoring_repository" \
    --build-arg LIBMXL_MONITORING_TAG="$monitoring_tag" \
    --build-arg LIBMXL_MONITORING_COMMIT="$monitoring_commit" \
    --build-arg MXL_TARGET_ARCH="$baseline" \
    "$@"

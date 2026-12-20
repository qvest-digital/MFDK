#!/bin/bash
# Runs the setup and publish scripts of function-release.yml on the cases
# each must refuse, and on one it must pass, against the registry at
# $REGISTRY. Needs crane, jq, yq and docker buildx.
set -eu
wf=$(dirname "$0")/../.github/workflows/function-release.yml
step() { yq -r ".jobs.$1.steps[] | select(.id == \"$2\") | .run" "$wf"; }
plan=$(step setup plan)
merge=$(step publish merge)
t=$(mktemp -d)
fail() { echo "FAIL: $*"; exit 1; }

# refuses NAME MESSAGE SCRIPT [env...]: the script exits non-zero, prints
# MESSAGE and writes no output.
refuses() {
  local name=$1 message=$2 script=$3
  shift 3
  : > "$t/out"
  if env "$@" GITHUB_OUTPUT="$t/out" bash -c "$script" > "$t/log" 2>&1; then
    fail "$name: accepted"
  fi
  grep -qF "$message" "$t/log" || fail "$name: $(cat "$t/log")"
  [ ! -s "$t/out" ] || fail "$name: wrote $(cat "$t/out")"
  echo "ok: $name"
}

# A platform without a runner.
mkdir -p "$t/fn"
echo '{"function":{"name":"x"},"platforms":{"values":["linux/riscv64"]}}' > "$t/fn/mfdk.descriptor.json"
echo 'ARG BUILDER=b' > "$t/fn/Dockerfile"
(cd "$t/fn" && refuses "a platform without a runner" "no runner for linux/riscv64" "$plan" \
  IMAGE= BUILDER= VERSION=1 LOCAL=true GITHUB_REPOSITORY=o/r GITHUB_REF_TYPE=branch GITHUB_REF_NAME=main)

# An image repository the workflow does not sign in to.
echo '{"function":{"name":"x"},"platforms":{"values":["linux/amd64"]}}' > "$t/fn/mfdk.descriptor.json"
(cd "$t/fn" && refuses "an image outside ghcr.io" "registry.example.com/x is not on ghcr.io" "$plan" \
  IMAGE=registry.example.com/x BUILDER= VERSION=1 LOCAL=false GITHUB_REPOSITORY=o/r GITHUB_REF_TYPE=branch GITHUB_REF_NAME=main)

# One image per arch, built by crane.
tar -cf "$t/empty.tar" -T /dev/null
for arch in amd64 arm64; do
  crane append -f "$t/empty.tar" -t "$REGISTRY/base:$arch" > /dev/null
  crane mutate --set-platform "linux/$arch" -t "$REGISTRY/base:$arch" "$REGISTRY/base:$arch" > /dev/null
  crane pull "$REGISTRY/base:$arch" "$t/image-$arch.tar"
done
both='["linux/amd64","linux/arm64"]'
case_dir() { rm -rf "$t/images"; mkdir -p "$t/images"; }
untagged() { ! crane ls "$REGISTRY/$1" 2> /dev/null | grep -q . || fail "$1 was tagged"; }

case_dir
cp "$t/image-amd64.tar" "$t/images/"
refuses "a missing image" "no image for linux/arm64" "$merge" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/missing" VERSION=1 PLATFORMS="$both"
untagged missing

case_dir
cp "$t/image-amd64.tar" "$t/images/image-amd64.tar"
cp "$t/image-amd64.tar" "$t/images/image-arm64.tar"
refuses "an image of another platform" "the image for linux/arm64 is linux/amd64" "$merge" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/mismatch" VERSION=1 PLATFORMS="$both"
untagged mismatch

case_dir
cp "$t/image-amd64.tar" "$t/image-arm64.tar" "$t/images/"
: > "$t/out"
RUNNER_TEMP="$t" IMAGE="$REGISTRY/ok" VERSION=1 PLATFORMS="$both" GITHUB_OUTPUT="$t/out" bash -c "$merge" > "$t/log" 2>&1 \
  || fail "the good case: $(cat "$t/log")"
grep -q "^index=$REGISTRY/ok@sha256:" "$t/out" || fail "the good case wrote $(cat "$t/out")"
[ "$(crane ls "$REGISTRY/ok")" = 1 ] || fail "the good case tags $(crane ls "$REGISTRY/ok")"
echo "ok: the index of both platforms, tagged 1 only"

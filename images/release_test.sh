#!/bin/bash
# Runs the setup and publish scripts of function-release.yml on the cases
# each must refuse, and on one it must pass, against the registry at
# $REGISTRY, and the comparison with the previous release in the builder
# image $BUILDER. Needs crane, jq, yq, git and docker buildx.
set -eu
wf=$(dirname "$0")/../.github/workflows/function-release.yml
step() { yq -r ".jobs.$1.steps[] | select(.id == \"$2\") | .run" "$wf"; }
plan=$(step setup plan)
merge=$(step publish merge)
change=$(step publish change)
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

# Exercise the CI verifier even on runs that issue no attestations.
verify=$(yq -r '.jobs.release-kind.steps[] | select(.id == "verify") | .run' \
  "$(dirname "$wf")/ci.yml")
(
  export GITHUB_REPOSITORY=o/r GITHUB_REF=refs/tags/v1 GITHUB_SHA=source GITHUB_WORKFLOW_SHA=signer
  export INDEX=demo@sha256:abc CHART=oci://demo/charts/demo@sha256:def
  gh() {
    local subject=${3#oci://}
    local workflow=o/r/.github/workflows/function-release.yml
    local expected="attestation verify $3 --repo o/r --signer-workflow $workflow"
    expected+=" --signer-digest signer --source-ref refs/tags/v1 --source-digest source"
    [[ $* == "$expected --format json" ]] || return 1
    case ${swap:-} in
      index) subject=demo/charts/demo@${subject##*@} ;;
      name) subject=demo@${subject##*@} ;;
      digest) subject=${subject%@*}@sha256:abc ;;
    esac
    printf '[{"verificationResult":{"statement":{"subject":[{"name":"%s","digest":{"sha256":"%s"}}]}}}]\n' \
      "${subject%@*}" "${subject##*@sha256:}"
  }
  export -f gh
  bash -c "$verify" || fail "distinct signer and source commits"
  if GITHUB_WORKFLOW_SHA=other bash -c "$verify"; then fail "wrong signer commit"; fi
  if GITHUB_REF=refs/tags/v2 bash -c "$verify"; then fail "wrong source tag"; fi
  if GITHUB_SHA=other bash -c "$verify"; then fail "wrong source commit"; fi
  if swap=index bash -c "$verify"; then fail "chart name for index"; fi
  if swap=name bash -c "$verify"; then fail "index name for chart"; fi
  if swap=digest bash -c "$verify"; then fail "index digest for chart"; fi
)
echo "ok: signer revision, source ref and commit, and distinct subjects"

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

# release DIR TAG COMMANDS: commits a descriptor declaring COMMANDS, a
# JSON object's members, and tags it.
release() {
  mkdir -p "$1"
  [ -d "$1/.git" ] || git -C "$1" init -q
  printf '{"function":{"name":"x"},"components":[{"profile":{"values":["singleton"],"default":"singleton"},"commands":{%s}}]}\n' \
    "$3" > "$1/mfdk.descriptor.json"
  git -C "$1" add -A
  GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com \
    git -C "$1" commit -qm "$2"
  git -C "$1" tag "$2"
}
compare_env=(RUNNER_TEMP="$t" GITHUB_STEP_SUMMARY="$t/summary" BUILDER="$BUILDER")

release "$t/first" v1.0.0 '"hold":{}'
: > "$t/out"
(cd "$t/first" && env "${compare_env[@]}" VERSION=1.0.0 GITHUB_OUTPUT="$t/out" bash -c "$change") > "$t/log" 2>&1 \
  || fail "the first release: $(cat "$t/log")"
grep -q "No previous release" "$t/log" || fail "the first release: $(cat "$t/log")"
echo "ok: the first release compares with nothing"

release "$t/minor" v1.0.0 '"hold":{},"reset":{}'
release "$t/minor" v1.1.0 '"reset":{}'
(cd "$t/minor" && refuses "a dropped command without a major version" "1.1.0: the command hold was removed since 1.0.0" "$change" \
  "${compare_env[@]}" VERSION=1.1.0)

release "$t/major" v1.0.0 '"hold":{},"reset":{}'
release "$t/major" v2.0.0 '"reset":{}'
: > "$t/out"
(cd "$t/major" && env "${compare_env[@]}" VERSION=2.0.0 GITHUB_OUTPUT="$t/out" bash -c "$change") > "$t/log" 2>&1 \
  || fail "the major version: $(cat "$t/log")"
[ "$(cat "$t/out")" = "change=roll" ] || fail "the major version wrote $(cat "$t/out")"
echo "ok: a major version drops a command, change roll"

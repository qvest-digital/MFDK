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

# A self-check alone cannot qualify an image, even with row files present.
replay=$(step build replay)
(
  docker() {
    case $1 in
      image) echo fixed-id ;;
      run) echo "$*" >> "$RUNNER_TEMP/runs" ;;
      save) printf '%s' "$2" > "$4" ;;
    esac
  }
  export -f docker
  mkdir -p "$t/empty/tests/golden"
  cd "$t/empty"
  echo '[]' > tests/golden/count.rows.json
  export RUNNER_TEMP="$t" ARCH=amd64 BUILDER=b
  export GITHUB_OUTPUT="$t/replayed"
  refuses "no scenarios" "no golden scenarios" "$replay"
  : > "$t/runs"
  touch tests/golden/{first,last}.json
  bash -c "$replay"
  grep -q 'fixed-id --mfdk-selfcheck' "$t/runs" || fail "self-check image"
  for name in first last; do
    grep -q "fixed-id --mfdk-golden /input/$name.json " "$t/runs" || fail "replay $name"
    grep -q "mfdk-image-golden $name /out/result.json /history/$name.rows.json" "$t/runs" || fail "compare $name"
  done
  grep -Fx "image=fixed-id" "$t/replayed" || fail "lost replay identity"
  [ "$(cat "$t/image-amd64.tar")" = fixed-id ] || fail "saved a different image"
)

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
echo original > "$t/payload"
tar -C "$t" -cf "$t/data.tar" payload
for arch in amd64 arm64; do
  crane append -f "$t/empty.tar" -t "$REGISTRY/base:$arch" > /dev/null
  crane append -b "$REGISTRY/base:$arch" -f "$t/data.tar" -t "$REGISTRY/base:$arch" > /dev/null
  crane mutate --set-platform "linux/$arch" -t "$REGISTRY/base:$arch" "$REGISTRY/base:$arch" > /dev/null
  crane pull "$REGISTRY/base:$arch" "$t/image-$arch.tar"
done
both='["linux/amd64","linux/arm64"]'
bind=$(step build export)
for arch in amd64 arm64; do
  archive=$t/image-$arch.tar
  config=$(tar -xOf "$archive" manifest.json | jq -r '.[0].Config')
  hash=$(tar -xOf "$archive" "$config" | sha256sum)
  REPLAYED=sha256:${hash%% *} ARCH=$arch RUNNER_TEMP="$t" GITHUB_OUTPUT="$t/digests" bash -c "$bind"
done
if REPLAYED=sha256:${hash%% *} ARCH=amd64 RUNNER_TEMP="$t" GITHUB_OUTPUT="$t/out" bash -c "$bind" > "$t/log" 2>&1; then
  fail "accepted an export from a different image"
fi
# Keep the config and replay ID intact while changing only layer bytes.
mkdir "$t/changed"
tar -xf "$archive" -C "$t/changed"
mkdir "$t/tampered"
for edit in reverse '.[1:]'; do
  jq ".[0].Layers |= $edit" "$t/changed/manifest.json" > "$t/manifest.json"
  (cd "$t/changed" && tar -cf "$t/tampered/image-$arch.tar" --exclude=manifest.json * &&
    tar -rf "$t/tampered/image-$arch.tar" -C "$t" manifest.json)
  reason="layer digest differs"
  if [ "$edit" != reverse ]; then reason="layer count differs"; fi
  refuses "layer list $edit" "$reason" "$bind" \
    REPLAYED=sha256:${hash%% *} ARCH="$arch" RUNNER_TEMP="$t/tampered"
done
layer=$(jq -r '.[0].Layers[0]' "$t/changed/manifest.json")
echo changed > "$t/payload"
tar -C "$t" -czf "$t/changed/$layer" payload
(cd "$t/changed" && tar -cf "$t/tampered/image-$arch.tar" *)
refuses "changed layer with original config" "layer digest differs" "$bind" \
  REPLAYED=sha256:${hash%% *} ARCH="$arch" RUNNER_TEMP="$t/tampered"

DIGESTS=$(jq -Rn '[inputs | split("=") | {(.[0]): .[1]}] | add' < "$t/digests")
export DIGESTS
case_dir() { rm -rf "$t/images"; mkdir -p "$t/images/"{amd64,arm64}; }
untagged() { ! crane ls "$REGISTRY/$1" 2> /dev/null | grep -q . || fail "$1 was tagged"; }

case_dir
amd=$t/images/amd64/image-amd64.tar
arm=$t/images/arm64/image-arm64.tar
cp "$t/image-amd64.tar" "$amd"
refuses "a missing image" "no image for linux/arm64" "$merge" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/missing" VERSION=1 PLATFORMS="$both"
untagged missing

cp "$amd" "$arm"
refuses "an image of another platform" "the image for linux/arm64 is linux/amd64" "$merge" \
  DIGESTS="$(jq -c '.arm64=.amd64' <<< "$DIGESTS")" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/mismatch" VERSION=1 PLATFORMS="$both"
untagged mismatch

cp "$t/image-arm64.tar" "$arm"
crane mutate --label changed=yes -t "$REGISTRY/base:other" "$REGISTRY/base:amd64" > /dev/null
crane pull "$REGISTRY/base:other" "$amd"
sha256sum < "$amd" > "$amd.sha256"
refuses "same-platform archive and checksum replaced" "archive changed after replay for linux/amd64" "$merge" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/replaced" VERSION=1 PLATFORMS="$both"
untagged replaced
other=$(crane digest --tarball "$amd")
refuses "export changed after config check" "published config differs from replay" "$merge" \
  DIGESTS="$(jq -c --arg d "$other" '.amd64 |= sub("^[^@]+"; $d)' <<< "$DIGESTS")" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/config" VERSION=1 PLATFORMS="$both"
mv "$amd" "$t/other.tar"
cp "$t/image-amd64.tar" "$amd"

(
  crane() {
    case "${race:-}:$1" in
      late:push)
        cp "$RUNNER_TEMP/other.tar" "$2"
        echo "$3" > "$RUNNER_TEMP/destination"
        ;;
      child:manifest)
        command crane "$@" | jq 'if .manifests then .manifests[0].digest = .manifests[1].digest else . end'
        return ;;
      tag:tag)
        command crane "$@" || return 1
        echo "$2" > "$RUNNER_TEMP/created"
        command crane tag "$IMAGE@$(jq -r '.amd64 | split("@")[0]' <<< "$DIGESTS")" "$VERSION"
        return ;;
    esac
    command crane "$@"
  }
  export -f crane
  export RUNNER_TEMP="$t" VERSION=1 PLATFORMS="$both"
  if race=late IMAGE="$REGISTRY/late" GITHUB_OUTPUT="$t/out" bash -c "$merge" > "$t/log" 2>&1; then
    fail "archive replaced after verification"
  fi
  grep -Fx "$REGISTRY/late@$(jq -r '.amd64 | split("@")[0]' <<< "$DIGESTS")" "$t/destination" || fail "lost expected digest"
  cmp "$amd" "$t/other.tar" || fail "late replacement never ran"
  untagged late
  cp "$t/image-amd64.tar" "$amd"
  refuses "substituted index child" "index differs from replayed images" "$merge" race=child IMAGE="$REGISTRY/child"
  untagged child
  race=tag IMAGE="$REGISTRY/moved" GITHUB_OUTPUT="$t/moved" bash -c "$merge" > "$t/log" 2>&1 || fail "$(cat "$t/log")"
  grep -Fx "index=$(cat "$t/created")" "$t/moved" || fail "followed a moved tag"
  grep -Fx "digest=$(cut -d@ -f2 "$t/created")" "$t/moved" || fail "attested a moved tag"
)
: > "$t/out"
RUNNER_TEMP="$t" IMAGE="$REGISTRY/ok" VERSION=1 PLATFORMS="$both" GITHUB_OUTPUT="$t/out" bash -c "$merge" > "$t/log" 2>&1 \
  || fail "the good case: $(cat "$t/log")"
grep -q "^index=$REGISTRY/ok@sha256:" "$t/out" || fail "the good case wrote $(cat "$t/out")"
[ "$(crane ls "$REGISTRY/ok")" = 1 ] || fail "the good case tags $(crane ls "$REGISTRY/ok")"
for arch in amd64 arm64; do
  expected=$(crane digest --tarball "$t/image-$arch.tar")
  got=$(crane digest --platform "linux/$arch" "$REGISTRY/ok:1")
  [ "$got" = "$expected" ] || fail "index substitutes $got for $expected"
done
echo "ok: the index of both checked digests, tagged 1 only"

# A version is published once: the same index passes, another one and an
# answer that cannot tell are refused, and the tag stays.
held=$(crane digest "$REGISTRY/ok:1")
RUNNER_TEMP="$t" IMAGE="$REGISTRY/ok" VERSION=1 PLATFORMS="$both" GITHUB_OUTPUT="$t/out" bash -c "$merge" > "$t/log" 2>&1 \
  || fail "the same image again: $(cat "$t/log")"
crane copy "$REGISTRY/base:amd64" "$REGISTRY/taken:1" > /dev/null 2>&1
taken=$(crane digest "$REGISTRY/taken:1")
refuses "another image of a published version" "taken:1 is already published as $taken" "$merge" \
  RUNNER_TEMP="$t" IMAGE="$REGISTRY/taken" VERSION=1 PLATFORMS="$both"
[ "$(crane digest "$REGISTRY/taken:1")" = "$taken" ] || fail "the published image moved"

chart=$(step publish chart)
mkdir "$t/chart-fn"
cp "$(dirname "$0")/../examples/timecode/mfdk.descriptor.json" "$t/chart-fn/"
# publish_chart INDEX: the chart step in a runner of its own.
publish_chart() {
  rm -rf "$t/runner"
  mkdir "$t/runner"
  : > "$t/out"
  (cd "$t/chart-fn" && RUNNER_TEMP="$t/runner" IMAGE="$REGISTRY/ok" VERSION=1.0.0 FUNCTION=tcgen \
    INDEX="$1" BUILDER="$BUILDER" TOKEN= LOCAL=true GITHUB_ACTOR=t GITHUB_OUTPUT="$t/out" bash -c "$chart") > "$t/log" 2>&1
}
publish_chart "$REGISTRY/ok@$held" || fail "the first chart: $(cat "$t/log")"
first=$(cat "$t/out")
sleep 1
publish_chart "$REGISTRY/ok@$held" || fail "the same chart again: $(cat "$t/log")"
[ "$(cat "$t/out")" = "$first" ] || fail "the same chart again wrote $(cat "$t/out")"
if publish_chart "$REGISTRY/ok@$taken"; then fail "another chart of a published version: accepted"; fi
grep -q "the chart 1.0.0 is already published" "$t/log" || fail "another chart: $(cat "$t/log")"
[ "digest=$(crane digest "$REGISTRY/ok/charts/tcgen:1.0.0")" = "$(head -n 1 <<< "$first")" ] || fail "the published chart moved"
(
  crane() { [ "$1" != digest ] || [ "$2" = --tarball ] || { echo "Error: 503 Service Unavailable" >&2; return 1; }; command crane "$@"; }
  export -f crane
  refuses "an image version that cannot be told" "cannot tell whether" "$merge" \
    RUNNER_TEMP="$t" IMAGE="$REGISTRY/ok" VERSION=1 PLATFORMS="$both"
  if publish_chart "$REGISTRY/ok@$held"; then fail "a chart version that cannot be told: accepted"; fi
  grep -q "cannot tell whether" "$t/log" || fail "a chart version that cannot be told: $(cat "$t/log")"
)
echo "ok: a published version keeps its image and chart"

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

# The candidate lacks the command too, so only v1.0.0 shows the drop.
release "$t/minor" v1.0.0-rc.1 '"reset":{}'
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

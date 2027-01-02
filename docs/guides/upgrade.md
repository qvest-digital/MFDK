# Upgrade the MFDK

This guide moves a function that [`mfdk new`](../reference/new.md)
wrote from the MFDK commit it pins to a newer one: the files that name
the commit, the descriptor and the lock, the golden rows,
[`mfdk check`](../reference/check.md) and the function's image. It
needs the scaffold `demo` of
[Start a function](install.md#5-start-a-function) in `../functions`,
beside the MFDK checkout, `jq`, and the machine that guide sets up.
Step 6 also takes the shell function `mfdk_bless` that
[Check the golden rows](first-function.md#3-check-the-golden-rows)
defines.

## Release updates

Renovate takes both commits and all four image defaults from one
release tag for a `deps(mfdk)` pull request. The tag can appear before
the images. Wait for both images before accepting the change, even
on a refreshed branch. The six-update minimum only guards creation.

For an older scaffold, append `"github>qvest-digital/MFDK:mfdk"` to
`extends` in `renovate.json`. Use this exact spacing and key order,
substituting the current release commit and version. Keep both comments
in sync with the commits, including in customized release workflows.
The bot moves only an `mfdk` entry of this form: on its branch, set the
`rev` of another one, such as a dev-dependency with `features`, by hand,
with its version comment if it has one, and commit it.

```toml
mfdk = { git = "https://github.com/qvest-digital/MFDK", rev = "<40 hex digits>" } # v1.2.3
```

```yaml
    uses: qvest-digital/MFDK/.github/workflows/function-release.yml@<40 hex digits> # v1.2.3
```

Check out the proposed branch in `../functions/demo`. Start on a clean
branch in the MFDK checkout. In place of step 1's initial commands,
read the old pin from the function's merge base and the target from
the proposal. Keep this shell open.

```sh
checkout=$PWD
original=$(git branch --show-current)
fn=../functions/demo
pin() {
  git -C "$fn" show "$1:Cargo.toml" |
    sed -n 's/^mfdk = .*rev = "\([0-9a-f]\{40\}\)".*/\1/p' | sort -u
}
git -C "$fn" fetch origin refs/heads/main:refs/remotes/origin/main &&
  base=$(git -C "$fn" merge-base HEAD refs/remotes/origin/main) &&
  old=$(pin "$base") && new=$(pin HEAD)
version=$(sed -n 's/^mfdk = .* # v\([0-9a-z.-]*\)$/\1/p' "$fn/Cargo.toml" | sort -u)
```

Stop on any error, empty value, value of two lines or unchanged pin.
Fetch the proposed release tag in the MFDK checkout. Require its commit on both lines and
its version in both image arguments and both CI jobs.

```sh
images=ghcr.io/qvest-digital
git fetch origin "refs/tags/v$version" &&
  test "$(git rev-parse --verify 'FETCH_HEAD^{commit}')" = "$new" &&
  grep -Fx "    uses: qvest-digital/MFDK/.github/workflows/function-release.yml@$new # v$version" "$fn/.github/workflows/release.yml" &&
  grep -Fx "ARG BUILDER=$images/mfdk-builder:$version" "$fn/Dockerfile" &&
  grep -Fx "ARG RUNTIME=$images/mfdk-runtime:$version" "$fn/Dockerfile" &&
  test "$(grep -Fxc "    container: \${{ vars.MFDK_BUILDER || '$images/mfdk-builder:$version' }}" "$fn/.github/workflows/ci.yml")" = 2 &&
  docker buildx imagetools inspect "$images/mfdk-builder:$version" &&
  docker buildx imagetools inspect "$images/mfdk-runtime:$version"
```

Stop if the chain fails. Inspect the diff for overrides and confirm
the two containers belong to `check` and `ci`. Resume step 1 at
`git rev-parse --verify "$new^{commit}"`, including the detached
checkout. Run steps 2 and 3 to build the images, install the target
CLI, carry template changes and run `mfdk skills sync`.

The commits already moved. Replace step 4 with the following lock
refresh in the new builder (use the builder tag from step 2).

```sh
cd "$fn"
docker run --rm -v "$PWD:/w" -w /w -e OWNER="$(id -u):$(id -g)" \
  mfdk-builder:host sh -euc '
  s=0 && cargo update -p mfdk || s=$?
  chown "$OWNER" Cargo.lock
  exit $s'
git diff -- Cargo.lock
```

Review the lock, then follow steps 5 through 7 on the proposed branch.
Commit only additional changes. The bot does not sync skills, bless
golden rows or run the builder checks.

## What names the commit

`mfdk new` pins the commit its own binary was built from, and writes
the scaffold from the MFDK at that commit:

| file | from the MFDK at the commit |
|---|---|
| `Cargo.toml` | a template; the `mfdk` dependency is by git at the commit |
| `Cargo.lock` | the MFDK's own, settled by cargo; each package from the MFDK's repository names the commit as its source |
| `Dockerfile` | the builder and runtime tags default to the MFDK version. Step 7 overrides both with local images. |
| `.github/workflows/ci.yml` | both jobs use the builder at that version unless `MFDK_BUILDER` overrides it |
| `rust-toolchain.toml` | the MFDK's own |
| `compute/clippy.toml` | `crates/mfdk-lint/compute/clippy.toml`, the compute crate's deny list |
| `.agents/skills/`, `.mfdk-skills.json` | the project [skills](../reference/skills.md) the `mfdk` of the commit ships |
| the other files but the blessed ones | templates |
| `mfdk.descriptor.json`, `mfdk.lock.json` | the declarations, as the MFDK renders them |
| `tests/golden/*.rows.json` | the scenarios, as the MFDK computes and hashes them |

A move takes each of them to the new commit:

```mermaid
flowchart LR
  checkout["MFDK checkout at the new commit"] --> images["domain runtime, builder, runtime image"]
  checkout --> templates["git diff of the templates"]
  templates --> pin["the function: templates, pin, Cargo.lock"]
  pin --> test["cargo test: descriptor and lock"]
  test --> check["mfdk check in the builder: golden rows"]
  images --> check
  check --> commit["git commit"]
  commit --> image["docker build"]
```

## 1. Check out the new commit

Start on a branch in the MFDK checkout. Keep this shell open.
Cargo needs the target commit on GitHub.

```sh
checkout=$PWD
original=$(git branch --show-current)
old=$(sed -n 's/^mfdk = .*rev = "\([0-9a-f]*\)".*/\1/p' ../functions/demo/Cargo.toml | sort -u)
new=
git fetch origin 'refs/tags/v*:refs/tags/v*' &&
  release=$(git -c versionsort.suffix=- tag -l 'v[0-9]*' --sort=-v:refname | head -n 1) &&
  new=$(git rev-parse --verify "$release^{commit}")
echo "$release"
```

The target is the newest [release](../reference/images.md#release), which can
be a candidate, `-rc.N`. To stay on final releases, set `release` to the
newest tag without one and run the `new=$(...)` command again.

Stop if the fetch or lookup fails. If HTTPS turns into SSH, retry with
[Install's per-command workaround](install.md#1-get-the-source).
Keep the normal Git configuration for commits.

For a commit that is no release, run `git fetch origin main` and set `new=`
to the full commit ID. Verify that the target ships the skills for
step 3.

```sh
git rev-parse --verify "$new^{commit}"
git cat-file -e "${new}:skills/mfdk-check/SKILL.md"
echo "$old -> $new"
```

Stop if verification fails, the target ships no skills, or either ID is
missing. If the IDs match,
the function already pins the target. Stop here, still on the branch.
Otherwise check that the target holds the commit the function pins:

```sh
git merge-base --is-ancestor "$old" "$new"; echo "exit $?"
```

`exit 0` means that it does. `exit 1` means that the move goes back, as for a
pin that is newer than the last release or on a branch the target does not
hold. `git log --oneline "$new..$old"` lists the commits it leaves out. Stop
there, unless you mean to leave them out.

Check out the verified commit.

```sh
git checkout --detach "$new"
```

`docs/guides/upgrade.md` in this checkout is now the target's own version of
this guide. Where it differs from the page you read, follow it from here on.

List the commits between the two, then the breaking ones, whose
subjects carry `!`:

```sh
git log --oneline "$old..$new"
git log --oneline "$old..$new" | grep '!:'
```

The examples below use an earlier upgrade from `5f465a85` to
`fc3415b4`. Commit counts and output depend on the pins.

`git show -s <commit>` prints a commit's message, which says what it
changed. Step 5 shows whether the function still builds.

## 2. Build the images and the command line

The build replaces the two `host` tags. To save the old images, set
`builder_id` and `runtime_id` to the full image IDs (`sha256:...`)
recorded when building `$old`. A tag or domain runtime key alone
cannot prove the source commit. If either ID is unknown, skip the
backup and cleanup. Use [unused build tags](install.md) in place of
`:host` throughout, including in steps 6 and 7.

Use only tags you control. Keep this shell open through step 7.
The checks below require both source IDs to match and both destination
tags to be free before saving either image.

```sh
saved_builder=
saved_runtime=
save_images() {
  test -n "$old" && test -n "$builder_id" && test -n "$runtime_id" || return 1
  for image in mfdk-builder mfdk-runtime; do
    taken=$(docker image ls -q "${image}:$old") || return 1
    test -z "$taken" || return 1
  done
  test "$(docker image inspect -f '{{.Id}}' mfdk-builder:host)" = "$builder_id" &&
  test "$(docker image inspect -f '{{.Id}}' mfdk-runtime:host)" = "$runtime_id" &&
  docker tag "$builder_id" "mfdk-builder:$old" &&
  saved_builder="mfdk-builder:$old" &&
  docker tag "$runtime_id" "mfdk-runtime:$old" &&
  saved_runtime="mfdk-runtime:$old"
}
save_images || { echo "Backup failed. Stop before building." >&2; false; }
```

Stop on any failure. Step 7 can also clean up a partial backup.
Where `$new` is the commit of a [release](../reference/images.md#release),
take its published images with the commands of
[Start a function](install.md#5-start-a-function) and skip the build below.
Else, from the clean checkout, build the new images as in
[Install](install.md#3-build-the-domain-runtime).

```sh
rm -rf target/domain-runtime
domain-runtime/build.sh runtime target/domain-runtime
images/build.sh builder-host target/domain-runtime/opt/mxl \
  --load -t mfdk-builder:host
images/build.sh runtime target/domain-runtime/opt/mxl \
  --load -t mfdk-runtime:host
```

The `host` tags now name the images of the new commit. The builder's
`mfdk` pins that commit, and `mfdk check` there refuses with exit 3 a
function whose skills differ from that commit's, and fails MFDK-PIN-001
on one that pins another commit: `the function pins the MFDK at <old>,
this mfdk is built from <new>: run the builder image of <old>`.

The `mfdk` that [Install the command line](install.md#2-install-the-command-line)
put in `~/.cargo/bin` is built from the old commit. Install it from the
new one the same way:

```sh
MFDK_SOURCE_REV="$(git rev-parse HEAD)" \
  cargo install --locked --path crates/mfdk-cli
```

cargo builds what changed since the old commit and replaces the one in
`~/.cargo/bin`, with a `Replacing` and a `Replaced package` line. It is
the `mfdk` a shell finds outside the builder; step 3 runs it to write
the skills.

## 3. Carry the template changes

The MFDK writes a scaffold's files from its templates and, besides
`Cargo.lock`, two files of its own, `rust-toolchain.toml` and
`crates/mfdk-lint/compute/clippy.toml`, at the pinned commit. List
those that changed since the old one:

```sh
git diff --stat "$old" "$new" -- crates/mfdk-cli/templates \
  crates/mfdk-lint/compute/clippy.toml rust-toolchain.toml
```

Even an empty diff can span a version change. Refresh the image tags
below on every upgrade.

In the earlier upgrade, the diff showed the switch to `mfdk check`:

```text
 .../templates/rust/.github/workflows/ci.yml        | 47 +++++++++++++++++++---
 1 file changed, 42 insertions(+), 5 deletions(-)
```

There the scaffold's CI runs `mfdk check` in place of its clippy, test
and bless commands, uploads the report and the native golden rows, and
gains a job that merges the two cells' reports.

`git diff` with the same arguments shows each change. A template's path
below `crates/mfdk-cli/templates/rust/` is the path of the function's
file, without the `.in` of `Cargo.toml.in`, which releases up to
0.1.0-rc.5 named `Cargo.toml`: a diff across the two shows a rename.
`crates/mfdk-cli/templates/source/` holds the files that differ in a
function written with `--template source`, whose `Cargo.toml` says
`template = "source"` below `[package.metadata.mfdk]`:

- with that record, a file below `source/` takes the place of the one at
  the same path below `rust/`, whose changes are left out. Keep the
  record in `Cargo.toml`;
- without it, leave out the changes below `source/`.

`rust-toolchain.toml` is the function's `rust-toolchain.toml`,
and `crates/mfdk-lint/compute/clippy.toml` its `compute/clippy.toml`.
In a template `{{name}}` stands for the function's name, `{{crate}}`
for its crate's name, the name with `_` for `-`, `{{version}}` for the
workspace version, `{{rev}}` for the workflow commit, and `{{mfdk}}` for the `mfdk` dependency's keys, `git =
"https://github.com/qvest-digital/MFDK", rev = "<commit>"`.

A file the function has not changed since `mfdk new` wrote it takes the
new one whole, with the placeholders filled in. In a file it has
changed, each line `git diff` adds or removes is added or removed by
hand, with the placeholders filled in. This lists the files the function
changed since `mfdk new` committed it:

```sh
git -C ../functions/demo diff --stat "$(git -C ../functions/demo rev-list --max-parents=0 HEAD)"
```

The loop overwrites every file in its list. Remove any customized
file from the list before running it. Skip the loop if all three
changed, but still read the target version.

For a customized file, keep the edits and set the default image tags
by hand to `$version` in both CI jobs and both Dockerfile arguments. Pin
`function-release.yml` in the release workflow to `$new`.

```sh
version=$(cargo metadata --no-deps --format-version 1 |
  jq -er '.packages[] | select(.name == "mfdk") | .version')
for file in .github/workflows/ci.yml .github/workflows/release.yml Dockerfile; do
  sed "s/{{rev}}/$new/g; s/{{version}}/$version/g; s/{{name}}/demo/g" \
    "crates/mfdk-cli/templates/rust/$file" > "../functions/demo/$file"
done
```

The MFDK's own two files hold no placeholder, so a copy takes them
whole:

```sh
cp rust-toolchain.toml ../functions/demo/rust-toolchain.toml
cp crates/mfdk-lint/compute/clippy.toml ../functions/demo/compute/clippy.toml
```

The project skills take the new commit's. The `mfdk` step 2 installed
writes them; it loads no libmxl for that:

```sh
(cd ../functions/demo && mfdk skills sync)
```

It prints a `wrote` or `removed` line per file it changes, or
`the skills are current` when both commits ship the same skills. A
function written before the MFDK shipped skills also gets the
`.claude/skills` link and `.mfdk-skills.json`. A skill file that is not
the copy an earlier sync wrote refuses the sync with exit 3, and nothing
is written: [Skills](../reference/skills.md).

## 4. Move the pin

Move the git dependency to the new commit even when the version
stayed the same. Let cargo update the lock file.

```sh
cd ../functions/demo
sed -i "/^mfdk = /{ s/$old/$new/g; s/ # v.*$/ # v$version/; }" Cargo.toml
cargo update -p mfdk
```

At a pin up to 0.1.0-rc.5 cargo prints two `error:` blocks for the
templates in its copy of the MFDK, which fail nothing. It moves
`mfdk` and every other package from the MFDK's repository to the new
commit, with a `Removing` and an `Adding` line for each, in either
order, and adds the packages the new commit brings in:

```text
     Locking 24 packages to highest Rust 1.100.1 compatible versions
      Adding block-buffer v0.12.3
...
    Removing mfdk v0.0.0 (https://github.com/qvest-digital/MFDK?rev=5f465a854800fe2e86a0ef8b5158153ec0954322#5f465a85)
      Adding mfdk v0.0.0 (https://github.com/qvest-digital/MFDK?rev=fc3415b43dda01ab3c5b02aead2f2a796fe8589e#fc3415b4)
...
```

`Locking 24 packages` counts both: the 12 packages from the MFDK's
repository and the 12 the new commit brings in, such as `block-buffer`.
cargo keeps the versions `Cargo.lock` holds and locks a package it adds
at its highest compatible version, which need not be the version the
MFDK's own `Cargo.lock` holds. The versions the MFDK pins, its BOM's
content pins, are checked in step 6. `git grep -l "$old"` now prints
nothing.

## 5. Test on the host

```sh
cargo test --locked --workspace
cargo fmt --check
```

```text
test mfdk_descriptor_is_current ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
...
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

`cargo fmt --check` is the format check the scaffold's CI runs before
`mfdk check`, which runs none; it prints nothing and exits 0.

`mfdk_descriptor_is_current` renders the declarations with the MFDK at
the new commit and compares the result with `mfdk.descriptor.json` and
`mfdk.lock.json`, byte for byte. Between the two commits here both
stayed the same. A commit that renders the descriptor otherwise fails
the test with `<path>/mfdk.descriptor.json is stale; MFDK_BLESS=1 cargo
test rewrites the descriptor and the lock:` and one line per entry that
differs. A lock that differs while the descriptor matches fails it with
the same message for `mfdk.lock.json`, and no entry lines. Either way

```sh
MFDK_BLESS=1 cargo test --locked
```

writes both files, and `git diff` shows what changed. The lock holds
the descriptor's digest, so it changes with the descriptor, and it also
holds each command's digest, the key components and the extension pins:
[Lock and the descriptor test](../reference/descriptor.md#lock-and-the-descriptor-test).

A function whose code uses an API that a breaking commit of step 1
changed can stop compiling here. The commit's message, `git show -s <commit>`,
says what changed; the function's `src/` or `compute/` takes that
change, and this step runs again.

## 6. Check in the builder

`mfdk check` runs the function's checks with the MFDK of the builder,
which is the new commit's. Its golden step loads libmxl, so it runs in
the builder, as `mfdk bless` does in
[Check the golden rows](first-function.md#3-check-the-golden-rows). In
`../functions/demo`:

```sh
docker run --rm -v "$PWD:/w" -w /w -e OWNER="$(id -u):$(id -g)" \
  mfdk-builder:host sh -euc '
  git config --global --add safe.directory /w
  s=0 && mfdk check || s=$?
  chown -R "$OWNER" /w
  exit $s'
```

It builds and tests the function, names each step on stderr as it
starts, prints a line per result at the end and exits 0.
The output is the earlier upgrade's, with the `skills` line first that
its target, older than the skills, did not print:

```text
pass  skills MFDK-SKL-001
pass  environment MFDK-PIN-001
pass  build x86_64-unknown-linux-gnu
...
pass  unit x86_64-unknown-linux-gnu: 3 tests
skip  unit aarch64-unknown-linux-gnu: ci
skip  golden MFDK-GLD-001 aarch64-unknown-linux-gnu: ci
pass  golden MFDK-GLD-001 x86_64-unknown-linux-gnu: 1 rows
...
finding golden (review): no origin/HEAD, so the merged rows are the local main's
exit 0; report /w/target/mfdk/check/report.json
```

`environment` passes when `Cargo.lock` pins the MFDK at the builder's
commit and holds the BOM's content pins. A separate
`finding environment (host)` can still report that `CLOCK_TAI` equals
`CLOCK_REALTIME`. Exit 0 leaves that clock issue open and does not
establish real-time suitability. See [Time](../reference/time.md)
before changing the clock.

`golden` computes the rows
with the new commit and compares them with those of the merge base,
here the last commit of the local `main`, whose rows the MFDK at the old
commit blessed.
[`mfdk check`](../reference/check.md#steps) lists every step and
[Results](../reference/check.md#results) the skips and findings.

A row's key holds the MFDK's core content version, which follows its
hashing and entry rules ([Goldens](../concepts/goldens.md)). At a raised
version the new key has no row, `golden` fails MFDK-GLD-001 as a missed
bless, and `mfdk_bless --base HEAD` of
[Check the golden rows](first-function.md#3-check-the-golden-rows)
writes it beside the merged one. A row that differs at the same key is
an unintended change, which bless refuses there; a raised compute
version takes the new result:
[Raise the compute version](first-function.md#4-raise-the-compute-version).

Both versions enter the compatibility key: see
[A running set](#a-running-set) before installing the result.

A scenario of a domain with a block above 1 can differ without a change of
yours: a command `at` an index inside a block, which the harness once applied
in that block, now applies at the next tick, as a running function always did.
What the function computes on air is the same, so keep the compute version:
rename the scenario, delete the old `.json` and run
`mfdk_bless --base HEAD --prune`. A command inside the range's last block is
refused: extend the range by a block, under the new name too. A test of your own that expects the
change inside the block needs the next tick's index.

A hard-rt function scaffolded before `tests/no_alloc.rs` existed prints
`skip  rt x86_64-unknown-linux-gnu: no_harness`; step 3 carries the
harness over from the template like any other file. The rt step's lint
also reads library code that runs off RT, such as `describe`, which
takes an `#[allow]` where it formats or locks:
[RT gates and budget](../reference/check.md#rt-gates-and-budget).

Step 7 uses the local images from step 2 through the `BUILDER` and
`RUNTIME` build arguments. No repository variables are needed.

## 7. Commit and build the image

Commit the move, then build the function's image on the builder and
the runtime image of the new commit, as
[Build its image](first-function.md#5-build-its-image) does. In
`../functions/demo`:

```sh
git add -A
git commit -m "build: move to the MFDK at $new"
docker build -t demo:local --build-arg BUILDER=mfdk-builder:host \
  --build-arg RUNTIME=mfdk-runtime:host .
docker run --rm demo:local --mfdk-selfcheck
```

`docker build` prints `naming to docker.io/library/demo:local`, and the
self-check prints nothing and exits 0. The image holds the function
built at the new commit, on the runtime image of that commit.

Once no function needs the backup, remove only the tags saved in
step 2. Skip this block if you skipped the backup. If a tag has moved,
leave it alone.

```sh
remove_saved() {
  test -n "$1" || return 0
  current_id=$(docker image inspect -f '{{.Id}}' "$1") || return 1
  if test "$current_id" != "$2"; then
    echo "Skipping reassigned tag $1"
    return 0
  fi
  docker image rm "$1"
}
cleanup_failed=0
remove_saved "$saved_builder" "$builder_id" && saved_builder= || cleanup_failed=1
remove_saved "$saved_runtime" "$runtime_id" && saved_runtime= || cleanup_failed=1
test "$cleanup_failed" = 0
```

Each removed tag prints an `Untagged:` line. If inspection or removal
fails, fix the error and repeat the block to retry only failed tags.

Return the MFDK checkout to its original branch. The function keeps
its new pin.

```sh
git -C "$checkout" switch "$original"
```

## A running set

[Known limits](../concepts/limits.md#which-updates-keep-the-output) lists which
updates keep the output. The MFDK's core content version counts as a new
compatibility key there. A digest under `commands` in `mfdk.lock.json`
that differs after step 5 counts there as a changed command, also where
the function's own code did not change it.

**The new image needs a tag of its own.** Under the old name the pod template
stays the same: `helm upgrade` prints `STATUS: deployed` and replaces no pod,
and a node that holds the old image does not pull the new one. Tag the image
of step 7, `NEWTAG` being a tag no image of the function had:

```sh
docker tag demo:local demo:NEWTAG
```

Put it where the nodes pull it from, on kind with
`kind load docker-image demo:NEWTAG --name CLUSTER`. In the MFDK checkout,
check out the commit the function pins, after the steps above with
`git switch --detach "$new"`. [Render the chart](../reference/chart.md#rendering-a-chart)
there with `--image demo:NEWTAG`, and run `helm upgrade` with the instance's
values; an `image` among them has to name the new tag too. Keep the old image
for a rollback.

`helm upgrade` prints `STATUS: deployed` also where the first new engine then
stays unready. The update is done once every engine's pod is ready and names
the new tag:

```sh
kubectl get pods -l app.kubernetes.io/instance=NAME,mfdk.qvest-digital.com/role=engine -o \
  custom-columns=POD:.metadata.name,READY:.status.containerStatuses[0].ready,IMAGE:.spec.containers[0].image
```

If it stops, go back as in
[After a refused or stuck upgrade](../reference/chart.md#after-a-refused-or-stuck-upgrade).

**Going back to 0.1.0-rc.2 or older needs the newer writer gone.** The old
release refuses a flow that a newer one [still writes](../concepts/mxl-io.md#flow-texts)
and exits 78. `helm rollback` stops each pod before it starts the old one in
its place, and each engine of a set writes a flow of its own, so nothing has
to be done there. Where two installations write one flow id, or a pod was
deleted by force, stop the newer writer first; the old one then starts at its
next restart.

**A new installation interrupts the output and loses state.** Where the
table asks for one, uninstall the release first, so that every old
engine and the witness are gone before the new set starts. The chart
stores a set's logs and snapshots in memory volumes that disappear with
the pods. The new set starts from the chart values, without the previous
commands, the connections made through IS-05 or the values written
through [IS-12](../concepts/nmos.md#is-12-device-model).

**2 + W needs the witness of the new commit too.** The chart names the image
`ghcr.io/qvest-digital/mfdk-witness` with `mfdk.chartContract` as its tag. Two
commits of one version share that tag, so an old witness image can stay under
it. Where the two have no wire version in common, the witness then exits with
`no common wire version` and the engines stay unready. For a commit that is not
a release, check that commit out again, build its domain runtime as in
[step 2](#2-build-the-images-and-the-command-line) and then the witness, and
put the image on every node under the chart's name before the install, as
[Customize](customize.md#run-2--w) does. An upgrade between two such commits
that changes no setting of the witness leaves its pod running on the old
image. Once both engines are ready, replace it with
`kubectl delete pod NAME-COMPONENT-w-0`, for the timecode example
`timecode-tcgen-w-0`, and wait until it is ready.

The function name `nmos` is reserved. Set `nmos.clusterSeed` whenever
the Node API runs, even without a registry. See [Deploy](deploy.md).

IS-05 is on by default wherever NMOS and the command API are, and its
Connection API takes no credentials: whoever reaches the NMOS port can
switch outputs off and route inputs elsewhere. Limit that with
`networkPolicy.enabled` and `networkPolicy.nmosFrom` before the upgrade,
or declare IS-05 off. A set that already ran with IS-05 refuses that as a
command removed, exit 78, and takes a new installation. See
[NMOS](../concepts/nmos.md#connection-api).

With NMOS on, an engine is not ready until the MXL domain's
`domain_def.json` gives an `id`. The chart writes that file into a domain
that is the pod's own `emptyDir`. In a domain from `mxl.volume` on the
node, check that it is there before the upgrade.

## Optional CI and publication

The default image tags match only when `$new` is the release commit for
`$version`. Other commits can carry the same version. For an unreleased
pin, set [`MFDK_BUILDER` for CI](../reference/new.md#a-builder-for-ci)
to a published builder built at `$new`. [Function releases](../reference/release.md)
also use that builder and need `MFDK_RUNTIME` set to the matching runtime
image. On a release commit, remove stale overrides or update them to match.

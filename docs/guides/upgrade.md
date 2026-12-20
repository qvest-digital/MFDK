# Upgrade the MFDK

This guide moves a function that [`mfdk new`](../reference/new.md)
wrote from the MFDK commit it pins to a newer one: the files that name
the commit, the descriptor and the lock, the golden rows,
[`mfdk check`](../reference/check.md) and the function's image. It
needs the scaffold `demo` of
[Start a function](install.md#5-start-a-function) in `../functions`,
beside the MFDK checkout, and the machine that guide sets up. Step 6
also takes the shell function `mfdk_bless` that
[Check the golden rows](first-function.md#3-check-the-golden-rows)
defines.

## What names the commit

`mfdk new` pins the commit its own binary was built from, and writes
the scaffold from the MFDK at that commit:

| file | from the MFDK at the commit |
|---|---|
| `Cargo.toml` | a template; the `mfdk` dependency is by git at the commit |
| `Cargo.lock` | the MFDK's own, settled by cargo; each package from the MFDK's repository names the commit as its source |
| `Dockerfile` | a template; the defaults of `BUILDER` and `RUNTIME` are images tagged with the commit, which the MFDK does not publish, so step 7 names local ones |
| `.github/workflows/ci.yml` | a template; the builder image its jobs run in is tagged with the commit, where the repository variable `MFDK_BUILDER` names none; the MFDK publishes no such image: [A builder for CI](../reference/new.md#a-builder-for-ci) |
| `rust-toolchain.toml` | the MFDK's own |
| `compute/clippy.toml` | `crates/mfdk-lint/compute/clippy.toml`, the compute crate's deny list |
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

In the MFDK checkout, read the commit `demo` pins and check out the
newer one, here the tip of `origin/main`. Any commit GitHub holds
works, since cargo fetches the MFDK from there:

```sh
old=$(sed -n 's/^mfdk = .*rev = "\([0-9a-f]*\)".*/\1/p' ../functions/demo/Cargo.toml)
git fetch origin
git checkout --detach origin/main
new=$(git rev-parse HEAD)
echo "$old -> $new"
```

It prints the two commits. The later steps use `old` and `new`, so they
run in the same shell. If both are the same commit, `demo` pins the
newest MFDK already and there is nothing to move. The checkout stays
detached at the new commit, and its files, these pages among them, are
the new commit's from here on.

List the commits between the two, then the breaking ones, whose
subjects carry `!`:

```sh
git log --oneline "$old..$new"
git log --oneline "$old..$new" | grep '!:'
```

In the run of this guide the first listed 31 commits and the second
10, among them:

```text
342f8e0 feat(replica)!: raise the margin to each committed input flow's floor (#162)
99e26f4 feat(c)!: add process_pull, a tick callback that may wait (#150)
```

`git show -s <commit>` prints a commit's message, which says what it
changed. Step 5 shows whether the function still builds.

`git merge-base --is-ancestor "$old" "$new"` exits 0 when the new commit
holds the old one. Where it exits 1, as for a pin on a branch the new
commit does not hold, `git log --oneline "$new..$old"` lists the
commits the move leaves out.

## 2. Build the images and the command line

Build the domain runtime, the builder and the runtime image at the new
commit, as [Build the domain runtime](install.md#3-build-the-domain-runtime)
and [Start a function](install.md#5-start-a-function) do. The builder is
built only from a checkout with no change. The build moves the tags
`mfdk-builder:host` and `mfdk-runtime:host` to the new images, so
`docker tag` first keeps the images `demo` was written with under tags
of the old commit:

```sh
docker tag mfdk-builder:host "mfdk-builder:$old"
docker tag mfdk-runtime:host "mfdk-runtime:$old"
rm -rf target/domain-runtime
domain-runtime/build.sh runtime target/domain-runtime
images/build.sh builder-host target/domain-runtime/opt/mxl \
  --load -t mfdk-builder:host
images/build.sh runtime target/domain-runtime/opt/mxl \
  --load -t mfdk-runtime:host
```

The `host` tags now name the images of the new commit. The builder's
`mfdk` pins that commit, and `mfdk check` there fails MFDK-PIN-001 on a
function that pins another one: `the function pins the MFDK at <old>,
this mfdk is built from <new>: run the builder image of <old>`, here
`mfdk-builder:<old>`. Step 7 removes the tags of the old commit.

The `mfdk` that [Install the command line](install.md#2-install-the-command-line)
put in `~/.cargo/bin` is built from the old commit. Install it from the
new one the same way:

```sh
cargo install --locked --path crates/mfdk-cli
```

cargo builds what changed since the old commit and replaces the one in
`~/.cargo/bin`, with a `Replacing` and a `Replaced package` line. None
of the later steps runs it; it is the `mfdk` a shell finds outside the
builder.

## 3. Carry the template changes

The MFDK writes a scaffold's files from its templates and, besides
`Cargo.lock`, two files of its own, `rust-toolchain.toml` and
`crates/mfdk-lint/compute/clippy.toml`, at the pinned commit. List
those that changed since the old one:

```sh
git diff --stat "$old" "$new" -- crates/mfdk-cli/templates \
  crates/mfdk-lint/compute/clippy.toml rust-toolchain.toml
```

If it prints nothing, no file changed and there is nothing to carry:
go to step 4, which moves the commit in `ci.yml` with the other files.

The run of this guide moved `demo` from `5f465a85` to `fc3415b4`,
across the change that added `mfdk check`, and this printed:

```text
 .../templates/rust/.github/workflows/ci.yml        | 47 +++++++++++++++++++---
 1 file changed, 42 insertions(+), 5 deletions(-)
```

There the scaffold's CI runs `mfdk check` in place of its clippy, test
and bless commands, uploads the report and the native golden rows, and
gains a job that merges the two cells' reports.

`git diff` with the same arguments shows each change. A template's path
below `crates/mfdk-cli/templates/rust/` is the path of the function's
file. `rust-toolchain.toml` is the function's `rust-toolchain.toml`,
and `crates/mfdk-lint/compute/clippy.toml` its `compute/clippy.toml`.
In a template `{{name}}` stands for the function's name, `{{crate}}`
for its crate's name, the name with `_` for `-`, `{{rev}}` for the
commit, and `{{mfdk}}` for the `mfdk` dependency's keys, `git =
"https://github.com/qvest-digital/MFDK", rev = "<commit>"`.

A file the function has not changed since `mfdk new` wrote it takes the
new one whole, with the placeholders filled in. In a file it has
changed, each line `git diff` adds or removes is added or removed by
hand, with the placeholders filled in. This lists the files the function
changed since `mfdk new` committed it:

```sh
git -C ../functions/demo diff --stat "$(git -C ../functions/demo rev-list --max-parents=0 HEAD)"
```

`demo` has not changed its `ci.yml`, so it takes the new template
whole, with its one placeholder filled in:

```sh
sed "s/{{rev}}/$new/g" crates/mfdk-cli/templates/rust/.github/workflows/ci.yml \
  > ../functions/demo/.github/workflows/ci.yml
```

The MFDK's own two files hold no placeholder, so a copy takes them
whole:

```sh
cp rust-toolchain.toml ../functions/demo/rust-toolchain.toml
cp crates/mfdk-lint/compute/clippy.toml ../functions/demo/compute/clippy.toml
```

## 4. Move the pin

In `../functions/demo`, list the files that name the old commit:

```sh
cd ../functions/demo
git grep -l "$old"
```

```text
Cargo.lock
Cargo.toml
Dockerfile
```

`ci.yml` names the new commit already where step 3 rewrote it; where
step 3 did not rewrite it, it is listed too.

Replace the commit in the files cargo does not write, then have cargo
move `Cargo.lock`:

```sh
sed -i "s/$old/$new/g" Cargo.toml Dockerfile .github/workflows/ci.yml
cargo update -p mfdk
```

cargo prints the two `error:` blocks of
[Test on the host](first-function.md#1-test-on-the-host), from the
templates in its copy of the MFDK, and goes on past them. It moves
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

It builds and tests the function, prints a line per result and exits 0:

```text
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
commit and holds the BOM's content pins. `golden` computes the rows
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

Where a repository's CI runs in the builder its variable `MFDK_BUILDER`
names, that variable takes a builder of the new commit, one the runners
can pull ([The pin](../reference/new.md#the-pin)); a builder of the old
one fails `environment` in both cells.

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

Once no function pins the old commit, this removes the tags step 2
kept:

```sh
docker image rm "mfdk-builder:$old" "mfdk-runtime:$old"
```

It prints an `Untagged:` line for each tag, and `Deleted:` lines for an
image no other tag names. A runtime image that step 2's build reused
stays, under `mfdk-runtime:host`.

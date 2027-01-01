# Install

This guide sets up a machine to build and test MFDK functions: the source,
the `mfdk` command line, the domain runtime and the builder and runtime
images of a [release](../reference/images.md#release).

## What the machine needs

| tool | for |
|---|---|
| Linux on amd64 (x86-64-v3) or arm64 (armv8.5-a) | the only platforms CI builds and tests |
| git | the source |
| [rustup](https://rustup.rs) | the Rust toolchain; it installs the version `rust-toolchain.toml` pins on first use |
| a C compiler, such as gcc or clang | crates that build C code, `ring` among them |
| Docker with buildx, and [yq](https://github.com/mikefarah/yq) 4 | the domain runtime and the images |

The images check the CPU before starting the function. Missing features
give exit 78. See [Preflight](../concepts/rt-setup.md#preflight).

Docker needs a writable configuration directory (`DOCKER_CONFIG`, by
default `~/.docker`). On a shared machine, choose unused image tags.
`--load -t` can move an existing tag. For example, replace `:host` with
`:demo7` on both images throughout the guides, including `docker run`,
`--build-arg BUILDER=mfdk-builder:demo7` and
`--build-arg RUNTIME=mfdk-runtime:demo7`. An `images/build.sh` waits
while another one compiles on the same Docker daemon.

A host Cargo job limit stops at the container boundary. To cap builds,
pass `-e CARGO_BUILD_JOBS=2` to `docker run` before the image, and
`--build-arg CARGO_BUILD_JOBS=2` to the `docker build` of a scaffold. A
scaffold whose `Dockerfile` has no `ARG CARGO_BUILD_JOBS` ignores that: add
the line to its `build` stage. For the
MFDK's own Dockerfiles, set `ENV CARGO_BUILD_JOBS=2` in each stage that runs
Cargo, before the first build. The builder requires a clean checkout.
For a local limit, use a copy outside the checkout and pass its path
as the final `--file PATH` option to `images/build.sh`.

The [deploy guide](deploy.md) also needs kind, kubectl, Helm 4 and curl.

Allow space for the images, the demo and the
[example builds](../../examples/README.md#build-and-test). The guides need the
network for rustup, crates, libmxl's source, CI's golden image, the
MFDK's own repository on GitHub and kind's node image.

## 1. Get the source

Both the host and the builder need anonymous HTTPS access to the
repository. If Git tries SSH, check URL rewrites (`insteadOf`).
If a global rewrite redirects HTTPS to SSH, prefix just the clone
below with `GIT_CONFIG_GLOBAL=/dev/null`. For affected dependency
fetches run `CARGO_NET_GIT_FETCH_WITH_CLI=true
GIT_CONFIG_GLOBAL=/dev/null cargo fetch --locked` in `../functions/demo`
after step 5: Cargo's built-in Git does not read `GIT_CONFIG_GLOBAL`, the
`git` command does. Exporting that variable also hides the global commit
identity.

```sh
git clone https://github.com/qvest-digital/MFDK.git
cd MFDK
```

<!-- x-release-please-start-version -->

```sh
git switch -c release v0.1.0-rc.5
```

<!-- x-release-please-end -->

The branch `release` starts at the release's commit, which the published
images are built from. Without it the checkout is `main`, whose images
[step 5](#5-start-a-function) builds. Every later command runs from this
directory.

## 2. Install the command line

```sh
MFDK_SOURCE_REV="$(git rev-parse HEAD)" \
  cargo install --locked --path crates/mfdk-cli
```

This builds `mfdk` and puts it in `~/.cargo/bin`. The variable tells it
which commit it is built from: without it `mfdk new` refuses and `mfdk check`
does not compare a function's pin with it. If that directory
is outside `PATH`, run `~/.cargo/bin/mfdk` instead. `mfdk --version` prints
the MFDK version and that commit, `mfdk --help` the usage. Run it with no
arguments.

```sh
mfdk
```

It prints its usage, `usage: mfdk bless [--arch host|all] ...`,
`mfdk check [--kind] ...`, `mfdk new <name> ...` and
`mfdk skills sync [--user]`, and exits with status 2, as for any command line
it cannot run. `bless` records
golden rows, [Golden rows](../concepts/goldens.md), `check` runs a
function's checks in one run, [`mfdk check`](../reference/check.md),
`new` writes a new function's repository, [`mfdk
new`](../reference/new.md), and `skills sync` writes the MFDK's agent
skills, [Skills](../reference/skills.md): with `--user`, the ones a coding
agent starts, ports or upgrades a function with, into `~/.agents/skills`. `bless` and `new` load libmxl,
as does the golden step of `check`, so the later steps run both in a
container without installing libmxl on the host.

## 3. Build the domain runtime

A function reads and writes media through libmxl, the library of the
[MXL](https://github.com/dmf-mxl/mxl) project. The domain runtime is
libmxl built for this machine's arch. The bill of materials (BOM)
in `bom/bom.yaml` pins its revision.

```sh
domain-runtime/build.sh runtime target/domain-runtime
```

The first build compiles libmxl and its dependencies inside Docker, which
takes a while; later builds come from Docker's cache. It produces
`target/domain-runtime/opt/mxl`, with libmxl in `lib/`. Its key names the
build:

```sh
cat target/domain-runtime/opt/mxl/share/mfdk/domain-runtime-key
```

This prints a line such as `dr-8f3f1096-...`. [Domain runtime and
BOM](../reference/domain-runtime.md) describes the build and the key.
The [builder image](../reference/images.md#builder) carries the domain
runtime of both arches.

## 4. Run what needs libmxl

`cargo build`, `cargo test` and a function binary's `--mfdk-describe`
run on this machine without libmxl: the tests that need it are marked
ignored, and CI's `rust` job runs `cargo test --workspace --locked` on a
runner that has none. Running a function, its `--mfdk-selfcheck`, the
tests that start one with `--include-ignored`, and `mfdk bless` load
libmxl from `/opt/mxl/lib/libmxl.so.1`.

Run those in the image of CI's `golden` job, read from
`.github/workflows/ci.yml`, with the domain runtime mounted at
`/opt/mxl`. rustup in it downloads the toolchain `rust-toolchain.toml`
pins on every run, so it needs the network. This runs the gain example's
process tests:

```sh
image=$(yq -r '.jobs.golden.container' .github/workflows/ci.yml)
docker run --rm -v "$PWD:/src:ro" -v "$PWD/target/domain-runtime/opt/mxl:/opt/mxl:ro" \
  -e CARGO_TARGET_DIR=/tmp/target -w /src "$image" \
  cargo test --locked -p mfdk-example-gain --test run -- --include-ignored
```

It builds inside the container, so nothing it writes stays behind, and
its result line starts with `test result: ok.` and counts `0 failed` and
`0 ignored`. Without
libmxl at that path the tests panic with `DlOpen { desc:
"/opt/mxl/lib/libmxl.so.1: cannot open ..." }`.

**Optional host install.** A machine with the tree
copied to `/opt/mxl`, which needs root, runs the same `cargo` command
without the container.

## 5. Start a function

`mfdk new` writes a new function's repository, a counter unless
[another template](../reference/new.md#the-templates) is named, and blesses
its golden rows, so it needs libmxl like `mfdk bless`. It runs in the
builder image, which carries `mfdk` built from this checkout's commit
and libmxl at `/opt/mxl`, and the new function depends on the MFDK by
git at that commit on GitHub, so its own `Dockerfile` builds it.

Take the builder, and the runtime image a function's image builds on,
from the release checked out in step 1. The guides call them
`mfdk-builder:host` and `mfdk-runtime:host`:

```sh
tag=$(git describe --tags --exact-match) &&
  for image in mfdk-builder mfdk-runtime; do
    docker pull "ghcr.io/qvest-digital/$image:${tag#v}" &&
      docker tag "ghcr.io/qvest-digital/$image:${tag#v}" "$image:host"
  done
```

`fatal: no tag exactly matches` means that the checkout is not at a release.

At any other commit build both instead, for this machine's arch, from
the domain runtime of step 3. The builder is built only from a checkout
with no change, at a commit GitHub holds:

```sh
images/build.sh builder-host target/domain-runtime/opt/mxl \
  --load -t mfdk-builder:host
images/build.sh runtime target/domain-runtime/opt/mxl \
  --load -t mfdk-runtime:host
```

[Builder](../reference/images.md#builder) lists what the builder holds.
Check the commit identity in `MFDK/`
with the normal Git configuration. Both commands must print a value.

```sh
git config user.name
git config user.email
```

If either value is missing, replace the placeholders below with your
commit identity. These settings apply only to this checkout. Repeat
both checks before continuing.

```sh
git config --local user.name "YOUR NAME"
git config --local user.email "YOUR EMAIL"
git config user.name
git config user.email
```

The builder uses those values for the first commit in `../functions/demo`
and returns ownership of the files to the current user.

```sh
mkdir -p ../functions
docker run --rm -v "$(cd ../functions && pwd):/w" -w /w \
  -e OWNER="$(id -u):$(id -g)" mfdk-builder:host sh -euc '
    git config --global user.name "$0"
    git config --global user.email "$1"
    mfdk new demo --arch host
    chown -R "$OWNER" demo' "$(git config user.name)" "$(git config user.email)"
```

It builds and tests the scaffold before it prints anything, for minutes
on a first run, and ends with two lines:

```text
wrote: count on x86_64-unknown-linux-gnu (content 1, compute 1, state 1)
/w/demo: demo on the MFDK at <commit>
```

`../functions/demo` holds one commit. `--arch host` blesses rows for
this machine's arch only. `--arch all` needs a builder with the sysroot
(the target's headers and libraries) of both arches, which the published
one has and `builder-host` has not, and emulation of the other arch on
the host: [The bless flow](../concepts/goldens.md#the-bless-flow).

If you set the identity for the MFDK checkout only, set it for the new
repository too:

```sh
git -C ../functions/demo config --local user.name "$(git config user.name)"
git -C ../functions/demo config --local user.email "$(git config user.email)"
```

Test without libmxl on the host. The first run fetches MFDK at the pin.

```sh
(cd ../functions/demo && cargo test --locked)
echo "exit $?"
```

Expect passing tests and `exit 0`. Cargo can also print these errors for
the unfilled templates `crates/mfdk-cli/templates/rust/Cargo.toml` and
`crates/mfdk-cli/templates/rust/compute/Cargo.toml`, respectively.

```text
error: missing key for inline table element, expected key
error: invalid character `{` in package name: `{{name}}-compute`, the first character must be a Unicode XID start character (most letters or `_`)
```

Investigate any other error or nonzero exit.

`mfdk new` leaves the build it blessed with in
`demo/target`, about 2 GB and up to 6 GB after `mfdk check`, which git
ignores and `rm -rf demo/target` removes. [`mfdk new`](../reference/new.md) lists what it writes.

## Next

[Your first function](first-function.md) changes `demo` and blesses
its rows. [Examples](../../examples/README.md) lists the example
functions and the commands that build and test them.
[Build an image](build.md) packs one into a container image.

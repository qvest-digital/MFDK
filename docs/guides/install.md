# Install

This guide sets up a machine to build and test MFDK functions: the source,
the `mfdk` command line and the domain runtime. MFDK has no release yet,
so everything is built from source.

## What the machine needs

| tool | for |
|---|---|
| Linux on amd64 or arm64 | the only platforms CI builds and tests |
| git | the source |
| [rustup](https://rustup.rs) | the Rust toolchain; it installs the version `rust-toolchain.toml` pins on first use |
| a C compiler, such as gcc or clang | crates that build C code, `ring` among them |
| Docker with buildx, and [yq](https://github.com/mikefarah/yq) 4 | the domain runtime and the images |

The [deploy guide](deploy.md) also needs kind, kubectl and Helm.

The guides take about 15 GB of free disk, most of it the builder image
of step 5, 5.4 GB, and the build trees under `target/`. They need the
network for rustup, crates, libmxl's source, CI's golden image, the
MFDK's own repository on GitHub and kind's node image.

## 1. Get the source

```sh
git clone https://github.com/qvest-digital/MFDK.git
cd MFDK
```

Every later command runs from this directory.

## 2. Install the command line

```sh
cargo install --locked --path crates/mfdk-cli
```

This builds `mfdk` and puts it in `~/.cargo/bin`. Run it with no
arguments:

```sh
mfdk
```

It prints its usage, `usage: mfdk bless [--arch host|all] ...`,
`mfdk check [--require <step>]... ...` and `mfdk new <name> ...`, and
exits with status 2. `bless` records golden rows, [Golden
rows](../concepts/goldens.md), `check` runs a function's checks in one
run, [`mfdk check`](../reference/check.md), and `new` writes a new
function's repository, [`mfdk new`](../reference/new.md). `bless` and
`new` load libmxl, as does the golden step of `check`, so the later
steps run `bless` and `new` in a container. This `mfdk` runs them on a
machine with the domain runtime at `/opt/mxl`, step 4's last
paragraph, and its `new` takes the checkout with `--mfdk-path`.

## 3. Build the domain runtime

A function reads and writes media through libmxl, the library of the
[MXL](https://github.com/dmf-mxl/mxl) project. The domain runtime is
libmxl built from the revision `bom/bom.yaml` pins, for this machine's
arch:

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

It builds inside the container, so nothing it writes stays behind, and it
ends with `test result: ok. 5 passed; 0 failed; 0 ignored`. Without
libmxl at that path the tests panic with `DlOpen { desc:
"/opt/mxl/lib/libmxl.so.1: cannot open ..." }`. A machine with the tree
copied to `/opt/mxl`, which needs root, runs the same `cargo` command
without the container.

## 5. Start a function

`mfdk new` writes a new function's repository, a counter, and blesses
its golden rows, so it needs libmxl like `mfdk bless`. It runs in the
builder image, which carries `mfdk` built from this checkout's commit
and libmxl at `/opt/mxl`, and the new function depends on the MFDK by
git at that commit on GitHub, so its own `Dockerfile` builds it. Build
the builder for this machine's arch, and the runtime image a function's
image builds on, from the domain runtime of step 3. The builder is
built only from a checkout with no change, at a commit GitHub holds:

```sh
images/build.sh builder-host target/domain-runtime/opt/mxl \
  --load -t mfdk-builder:host
images/build.sh runtime target/domain-runtime/opt/mxl \
  --load -t mfdk-runtime:host
```

[Builder](../reference/images.md#builder) lists what the builder holds.
This writes `../functions/demo` with the builder's `mfdk` and hands the
files to this machine's user. The commit takes the name and email
`git config` gives here:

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
this machine's arch only; the builder for one arch holds that arch's
sysroot alone, so `--arch all` needs the builder of both, which CI
builds: [The bless flow](../concepts/goldens.md#the-bless-flow).
`cargo test --locked` in `../functions/demo` runs on this machine
without libmxl; its first `cargo` command fetches the MFDK from GitHub
at the pinned commit. `mfdk new` leaves the build it blessed with in
`demo/target`, about 2 GB, which git ignores and `rm -rf demo/target`
removes. [`mfdk new`](../reference/new.md) lists what it writes.

## Next

[Your first function](first-function.md) changes `demo` and blesses
its rows. [Examples](../../examples/README.md) lists the example
functions and the commands that build and test them.
[Build an image](build.md) packs one into a container image.

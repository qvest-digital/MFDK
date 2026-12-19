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
| Docker with buildx, and [yq](https://github.com/mikefarah/yq) 4 | the domain runtime and the images |

The [deploy guide](deploy.md) also needs kind, kubectl and Helm.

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

It prints its usage, `usage: mfdk bless [--arch host|all] ...` and
`mfdk new <name> ...`, and exits with status 2. `bless` records golden
rows, [Golden rows](../concepts/goldens.md), and `new` writes a new
function's repository, [`mfdk new`](../reference/new.md).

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
`/opt/mxl`. rustup in it installs the toolchain `rust-toolchain.toml`
pins. This runs the gain example's process tests:

```sh
image=$(yq '.jobs.golden.container' .github/workflows/ci.yml)
docker run --rm -v "$PWD:/src:ro" -v "$PWD/target/domain-runtime/opt/mxl:/opt/mxl:ro" \
  -e CARGO_TARGET_DIR=/tmp/target -w /src "$image" \
  cargo test --locked -p mfdk-example-gain --test run -- --include-ignored
```

It builds inside the container, so nothing it writes stays behind, and it
ends with `test result: ok. 4 passed; 0 failed; 0 ignored`. Without
libmxl at that path the tests panic with `DlOpen { desc:
"/opt/mxl/lib/libmxl.so.1: cannot open ..." }`. A machine with the tree
copied to `/opt/mxl`, which needs root, runs the same `cargo` command
without the container.

## Next

[Build an image](build.md) packs an example into a container image.

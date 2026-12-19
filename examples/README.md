# Examples

Five functions, each a crate of the workspace, in the order to read them.
Each one's `src/lib.rs` starts with what it does, and its
`mfdk.descriptor.json` is what it declares. CI builds and tests all of
them.

| example | what it shows |
|---|---|
| [count](count/) | the smallest function: one data output on a hard-rt domain, one command, the four calls `describe`, `reduce`, `derive` and `process`, and `mfdk::run` |
| [timecode](timecode/) | a timecode generator on a soft-rt pull domain: the function's own loop with `mfdk::run_pull`, the mode chosen per booking, golden rows and a no-allocation test |
| [gain](gain/) | audio at 48 kHz: a family of inputs, one output of several channels, and a command that ramps a gain from its apply point |
| [v210](v210/) | video: an output whose geometry follows its input's flow, and replicas found computing other pictures by their hashes |
| [stubdev](stubdev/) | a function on a device behind an extension: the extension hooks, a device fault that makes a tick `Suspect`, and a device absent at start |

The timecode generator is also written in C, as a test of the C ABI:
[tcgen.c](../crates/mfdk-c/tests/c/tcgen.c), whose descriptor equals the
Rust one. [C ABI](../docs/reference/c-abi.md) explains it.

## Build and test

These run on Linux, amd64 or arm64, from the repository's root. Rust
comes from [rustup](https://rustup.rs), which installs the toolchain
`rust-toolchain.toml` pins on the first `cargo` command; the first build
compiles the whole workspace. Each example's crate is
`mfdk-example-<name>`: replace `gain` with any name from the table.

```sh
cargo test --locked -p mfdk-example-gain
```

Each test binary prints a line starting `test result: ok.` The tests that
run the function's binary as a process need libmxl, so they count as
ignored: for gain, `tests/run.rs` prints `1 passed; 0 failed; 3 ignored`,
and every example ignores its own number.
Everything in this section runs on the host without libmxl, as CI's
`rust` job runs `cargo test --workspace --locked` on a runner that has
none.

A binary prints its descriptor, the declaration as canonical JSON:

```sh
cargo run -q --locked -p mfdk-example-count -- --mfdk-describe
```

Started without an argument, the binary runs as a function, which needs
what its chart gives it: the environment and files
[Start checks](../docs/concepts/runtime.md#start-checks) lists. Without
them it exits 78 and names the first that is missing,
`MFDK_DESCRIPTOR_DIGEST is not set`. The process tests start it with
all of them.

## With libmxl

The process tests and the golden rows load libmxl from
`/opt/mxl/lib/libmxl.so.1`. Build the domain runtime, libmxl for this
machine's arch, with Docker, buildx and [yq](https://github.com/mikefarah/yq) 4:

```sh
domain-runtime/build.sh runtime target/domain-runtime
```

It writes `target/domain-runtime/opt/mxl`, under 1 MB. The first build
fetches libmxl's source and its vcpkg ports and compiles them, which
takes minutes; later ones come from Docker's cache in seconds.
Only the commands of this section need libmxl. Run them in the image of
CI's `golden` job, read from `.github/workflows/ci.yml`, with the tree
mounted at `/opt/mxl`. rustup in it downloads the toolchain
`rust-toolchain.toml` pins on every run, so it needs the network, and
nothing is written to the checkout:

```sh
image=$(yq '.jobs.golden.container' .github/workflows/ci.yml)
docker run --rm -v "$PWD:/src:ro" -v "$PWD/target/domain-runtime/opt/mxl:/opt/mxl:ro" \
  -e CARGO_TARGET_DIR=/tmp/target -w /src "$image" \
  cargo test --locked -p mfdk-example-gain --test run -- --include-ignored
```

It prints `test result: ok. 4 passed; 0 failed; 0 ignored`. Without
libmxl at that path the tests panic with `DlOpen { desc:
"/opt/mxl/lib/libmxl.so.1: cannot open ..." }`. A machine with the tree
copied to `/opt/mxl`, which needs root, runs the same `cargo` commands
without the container.

`mfdk bless --dry-run` computes an example's golden rows on this
machine's arch and compares them with the committed ones. timecode, gain
and v210 have golden rows:

```sh
image=$(yq '.jobs.golden.container' .github/workflows/ci.yml)
docker run --rm -v "$PWD:/src:ro" -v "$PWD/target/domain-runtime/opt/mxl:/opt/mxl:ro" \
  -e CARGO_TARGET_DIR=/tmp/target -w /src "$image" sh -c \
  'git config --global --add safe.directory /src && cargo run -q --locked -p mfdk-cli -- \
    bless --dry-run --arch host --base origin/main --manifest-path examples/gain/Cargo.toml'
```

It prints `1 rows computed, 0 differences` for gain. `--base origin/main`
compares with the rows on `main`, which a clone of the repository has as
`origin/main`.
[Golden rows](../docs/concepts/goldens.md) explains rows and blessing.
CI runs both in its `golden` job.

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

These run on a Linux host with the Rust toolchain that
`rust-toolchain.toml` pins, from the repository's root. Replace `gain`
with any example.

```sh
cargo test --locked -p mfdk-example-gain
```

Each test binary ends in a line starting `test result: ok.` The tests
that run the function's binary as a process need libmxl, so they count as
ignored: for gain, `tests/run.rs` ends in `1 passed; 0 failed; 3 ignored`.

A binary prints its descriptor, the declaration as canonical JSON:

```sh
cargo run -q --locked -p mfdk-example-count -- --mfdk-describe
```

## With libmxl

The process tests and the golden rows load libmxl from `/opt/mxl`, the
domain runtime that [Domain runtime and
BOM](../docs/reference/domain-runtime.md#building) builds. With it there,
the process tests run with `--include-ignored`:

```sh
cargo test --locked -p mfdk-example-gain --test run -- --include-ignored
```

`mfdk bless --dry-run` computes an example's golden rows on this host's
arch and compares them with the committed ones. timecode, gain and v210
have golden rows:

```sh
cargo run -q --locked -p mfdk-cli -- bless --dry-run --arch host \
  --base origin/main --manifest-path examples/gain/Cargo.toml
```

It prints `1 rows computed, 0 differences` for gain.
[Golden rows](../docs/concepts/goldens.md) explains rows and blessing.
CI runs both commands in its `golden` job.

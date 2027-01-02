# Examples

See [Terms](../README.md#terms) for real time (RT), pull and golden rows.

Seven functions, each a crate of the workspace, in the order to read them.
Each one's `src/lib.rs` starts with what it does, and its
`mfdk.descriptor.json` is what it declares. CI builds and tests all of
them.

A [family](../docs/reference/descriptor.md#digests-and-keys) groups
ports whose names match a pattern. A command takes effect at its
[apply point](../docs/concepts/commands.md). A device fault can mark
a tick [`Suspect`](../docs/concepts/scheduler.md#the-tick-loop), so
the runtime withholds its result.

| example | what it shows |
|---|---|
| [count](count/) | the smallest function: one data output on a hard-rt domain, one command, the four calls `describe`, `reduce`, `derive` and `process`, and `mfdk::run` |
| [timecode](timecode/) | a timecode generator on a soft-rt pull domain: the function's own loop with `mfdk::run_pull`, the mode chosen per instance, labels counted from local midnight, drop-frame or not, written as plain numbers without ancillary packet framing, golden rows and a no-allocation test |
| [gain](gain/) | audio at 48 kHz: a family of inputs, one output of several channels, and a command that ramps a gain from its apply point |
| [v210](v210/) | video: an output whose geometry follows its input's flow, and replicas found computing other pictures by their hashes |
| [stubdev](stubdev/) | a function on a device behind an extension: the extension hooks, a device fault that makes a tick `Suspect`, and a device absent at start |
| [probe](probe/) | a function that computes nothing: an input family reading other writers' flows, whose commit windows its input metrics show |
| [tally](tally/) | map cue IDs to tally IDs by command and write one ordered event envelope per tick, including empty ticks; it serves a page of its own at `/` |

[flow.py](flow.py) is no function: it reads, records or writes a video or data
flow or compares two, to try a function
[on this machine](../docs/guides/local.md).

The timecode generator also tests the C application binary interface (ABI):
[tcgen.c](../crates/mfdk-c/tests/c/tcgen.c), whose descriptor equals the
Rust one. [C ABI](../docs/reference/c-abi.md) explains it.

## Build and test

These run on Linux, amd64 or arm64, from the repository's root. Rust
comes from [rustup](https://rustup.rs), which installs the toolchain
`rust-toolchain.toml` pins on the first `cargo` command; the first build
compiles the selected package and its dependencies. Each example package is
`mfdk-example-<name>`: replace `gain` with any name from the table.

```sh
cargo test --locked -p mfdk-example-gain
```

In one build of six examples, `target/debug` took about 11 GB,
in addition to the images and demo. Build sizes vary.

Each test binary prints a line starting `test result: ok.` Tests that need
libmxl count as ignored.
Everything in this section runs on the host without libmxl, as CI's
`rust` and `rust-runtime` jobs do with `cargo test --workspace --locked`
on runners that have none.

A binary prints its descriptor, the declaration as canonical JSON:

```sh
cargo run -q --locked -p mfdk-example-count -- --mfdk-describe
```

Started without an argument, the binary runs as a function
([Run a function on this machine](../docs/guides/local.md)), which needs
what its chart gives it: the environment and files
[Start checks](../docs/concepts/runtime.md#start-checks) lists. Without
them it exits 78 and names the first that is missing:

```sh
cargo run -q --locked -p mfdk-example-count; echo "exit $?"
```

It prints one JSON line of its log on stdout, the
`"event":"exit.failed"` record, whose reason is
`"reason":"MFDK_DESCRIPTOR_DIGEST is not set"`, then `exit 78`. The
process tests start it with all of them.

## With libmxl

The process tests and the golden rows load libmxl from
`/opt/mxl/lib/libmxl.so.1`. [Install](../docs/guides/install.md) builds
the domain runtime, libmxl for this machine's arch, into
`target/domain-runtime/opt/mxl`, under 1 MB, and runs the gain
example's process tests in the image of CI's `golden` job: [Run what
needs libmxl](../docs/guides/install.md#4-run-what-needs-libmxl).

`mfdk bless --dry-run` computes an example's golden rows on this
machine's arch and compares them with the committed ones, in the same
image. timecode, gain, v210 and tally have golden rows:

```sh
image=$(yq -r '.jobs.golden.container' .github/workflows/ci.yml)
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

# Your first function

This guide takes the function `mfdk new` writes through one change: its
tests on the host, its
[golden rows](../concepts/goldens.md#scenarios-and-rows) in the builder
image, the version raise a changed result needs, and its container
image. It needs the scaffold `demo` that
[Start a function](install.md#5-start-a-function) writes into
`../functions`, beside the MFDK checkout.

```mermaid
flowchart LR
  edit["change compute/"] --> test["cargo test on the host"]
  test --> dry["mfdk bless --dry-run"]
  dry -- "a merged row differs" --> raise["raise compute_version"]
  raise --> desc["MFDK_BLESS=1 cargo test"]
  desc --> bless["mfdk bless"]
  bless --> commit["git commit"]
  commit --> image["docker build"]
```

## What the scaffold holds

`src/lib.rs` declares the function: one data output `count` on the
[hard-rt](../../README.md#terms) domain `tick`, at 50 grains per second,
and the command `set_offset`. `compute/src/lib.rs` holds what each tick
computes: the ticks processed plus the offset. `mfdk.descriptor.json`
and `mfdk.lock.json` are what the declarations produce, and
`tests/golden/count.json` is a scenario whose result
`tests/golden/count.rows.json` holds; it sends `set_offset` with offset
7 at index 40. [`mfdk new`](../reference/new.md#the-scaffold) lists
every file.

A singleton takes `set_offset` over the
[HTTP API](../reference/http-api.md) too, and keeps each command in a
journal on its store:
[A singleton's journal](../concepts/reducer.md#a-singletons-journal). At
lockstep N and 2 + W the chart renders an `MxlFlowRedundancySet` per
output, a custom resource of
[mxl-k8s](https://github.com/qvest-digital/mxl-k8s), and 2 + W also
runs a witness image. [Customize](customize.md#run-lockstep-and-send-a-command)
installs the resource definition and runs timecode in lockstep.

## 1. Test on the host

See [the first test run](install.md#5-start-a-function) for the two
template diagnostics Cargo can repeat.

In `../functions/demo`, check the test results and exit status (0):

```sh
cargo test --locked --workspace
```

It runs the tests of the function crate and of `compute`. In the first,
`mfdk_descriptor_is_current` compares the declarations with
`mfdk.descriptor.json` and `process_allocates_nothing` checks the tick;
`soak` is ignored here: [`mfdk check`](../reference/check.md) runs it.
`compute` has two. Each result line starts with `test result: ok.`

None of them needs libmxl.

## 2. Change the computation

In `compute/src/lib.rs`, update the comment and function to count each
tick twice. Change the test to match.

```rust
/// Twice the number of ticks plus the offset.
pub fn count(ticks: u64, offset: u32) -> u64 {
    2 * ticks + u64::from(offset)
}
```

```rust
    fn the_offset_adds_to_the_ticks() {
        assert_eq!(count(5, 0), 10);
        assert_eq!(count(5, 7), 17);
    }
```

Every engine of a set computes each tick on its own, and the results must be
equal bit for bit. So code in `compute` reads no clock, random number, file or
environment, starts no thread, uses ordered containers only, takes functions
such as `sin` from the `libm` crate, and does not choose code by CPU at run
time. The [lint](../concepts/rt-setup.md) `MFDK-LNT-001` refuses these.

`cargo test --locked --workspace` passes again: the declarations did not
change, so the descriptor holds.

## 3. Check the golden rows

`mfdk bless` runs the scenario and compares its result with the rows
the commit holds. It loads libmxl, so it runs in the builder image of
[Start a function](install.md#5-start-a-function). In
`../functions/demo`, define:

```sh
mfdk_bless() {
  docker run --rm -v "$PWD:/w" -w /w -e OWNER="$(id -u):$(id -g)" \
    mfdk-builder:host sh -euc '
    git config --global --add safe.directory /w
    s=0 && mfdk bless --arch host "$@" || s=$?
    chown -R "$OWNER" /w
    exit $s' sh "$@"
}
```

It runs the builder's `mfdk bless --arch host` with the arguments given
and hands the files bless writes back to this machine's user. Bless says
on stderr when it starts on a triple, which the outputs below leave out.

```sh
mfdk_bless --base HEAD --dry-run
```

Rows at the merge base of `HEAD` and `--base` count as merged. `demo`
has no remote, so `--base HEAD` names its one commit in place of the
default `origin/HEAD`. The dry run writes nothing and exits 1, with
the finding on stderr and the count on stdout:

```text
MFDK-GLD-001 unintended change: count on x86_64-unknown-linux-gnu (content 1, compute 1, state 1): a merged row differs from this build's result; fix the code or raise the compute or state version
1 rows computed, 1 differences
```

On an arm64 machine the triple is `aarch64-unknown-linux-gnu`. Without
`--dry-run`, bless refuses the same change with exit 3:

```text
refused: count on x86_64-unknown-linux-gnu (content 1, compute 1, state 1): conflicting hashes, see `mfdk bless --dry-run`
```

A row's key holds the compute version, so a result that changes on
purpose takes a new one; [Scenarios and
rows](../concepts/goldens.md#scenarios-and-rows) lists the key. `demo`
keeps state from tick to tick, so a running set cannot take the new
version by an update: it takes a new installation, which
[interrupts the output and loses the
commands](../concepts/limits.md#which-updates-keep-the-output).

## 4. Raise the compute version

In `src/lib.rs`, change "the number of ticks processed" to "twice the
number of ticks processed" in the crate comment. Raise `compute_version`
from 1 to 2:

```rust
#[mfdk::function(name = "demo", compute_version = 2)]
```

The descriptor carries the version, so `cargo test --locked` now fails
with `mfdk.descriptor.json is stale; MFDK_BLESS=1 cargo test rewrites
the descriptor and the lock`. In `../functions/demo`:

```sh
MFDK_BLESS=1 cargo test --locked
```

Then:

```sh
mfdk_bless --base HEAD
```

```text
wrote: count on x86_64-unknown-linux-gnu (content 1, compute 2, state 1)
```

`tests/golden/count.rows.json` keeps the merged row at compute 1 and
gains one at compute 2. Commit the change in `../functions/demo`:

```sh
git add -A
git commit -m "feat: count every tick twice"
```

`--arch host` wrote the row of this machine's triple only. `mfdk bless
--arch all` also writes the other arch's, under qemu-user, with the
needs [The bless flow](../concepts/goldens.md#the-bless-flow) lists;
`mfdk bless --from-ci <dir>` takes them from artifacts downloaded to
`<dir>` from a CI run on the same source. Download outside the workspace
or under the Cargo target directory. For a source mismatch, check the
[local inputs](../concepts/goldens.md#the-bless-flow) before retrying.

## 5. Build its image

The scaffold's `Dockerfile` builds the function in the builder and adds
it to the runtime image, both of step 5 of the install guide. In
`../functions/demo`:

```sh
docker build -t demo:local --build-arg BUILDER=mfdk-builder:host \
  --build-arg RUNTIME=mfdk-runtime:host .
docker run --rm demo:local --mfdk-selfcheck
```

The self-check prints nothing and exits 0. The image is for this
machine's arch; [Builder](../reference/images.md#builder) says what the
other arch's needs.

To test the generated function in every offered mode:

- On a host with libmxl, whose
  [installation](install.md#4-run-what-needs-libmxl) takes root, follow
  [Kind](../reference/check.md#kind). With the local images from the install
  guide and the matching [witness image](../reference/kind.md#running-it), run
  `mfdk check --require kind --builder mfdk-builder:host --runtime mfdk-runtime:host`
  in the function directory. Each case appears in the check report.
- Without libmxl on the host, install the
  [demo chart](../reference/chart.md#rendering-a-chart) from the MFDK checkout
  (`cd ../../MFDK` for the default clone name) and try the
  [modes](customize.md#mode-and-replicas) by hand.

[Deploy](deploy.md) installs the timecode example's chart on kind.

## Write another function

A source without inputs may have a closer start than the counter:
[The templates](../reference/new.md#the-templates) says when.

`describe` declares ports, domains and the profile, and `process` reads and
writes the ports through the tick. The crate's documentation lists the
methods: in the MFDK checkout run
`cargo doc --locked --no-deps -p mfdk -p mfdk-describe` and open
`target/doc/mfdk/index.html`. When the scaffold's type, state or output
is renamed, change `src/main.rs`, `tests/no_alloc.rs` and the scenario in
`tests/golden/` with it. Where the scenario itself is renamed, delete the
old `count.json` and run `mfdk_bless --base HEAD --prune`, which removes its
rows.

### Write audio or video

An audio or video output also declares a geometry, and an audio domain a
block. Start from the example of the kind:
[gain](../../examples/gain/src/lib.rs) writes audio,
[v210](../../examples/v210/src/lib.rs) video in the geometry of its input.
The example's `compute_us` is for its own copy. Declare the p99.99 of your `process`, which
`mfdk check` [reports](../reference/check.md#rt-gates-and-budget) for a
hard-rt domain, at the [largest block](../reference/descriptor.md#admission).

Code that draws needs the width of the frame, which a grain's length does not
give: a v210 line is padded to a multiple of 48 pixels. `Outs::frame` and
`Ins::frame` return it in `process`, from the definition of the flow; read it
before the grain is borrowed and hand it to the compute crate as numbers:

```rust
        // in process, with OUT an Out<Video>
        let Some(Frame { width, height }) = outs.frame(OUT) else {
            return Outcome::Invalid;
        };
        draw(outs.get_mut(OUT), width, height);
```

An input's fill, a black one too, can be empty or of another size, so check
the grain's length before indexing by the frame of an input. In `tests/no_alloc.rs`, implement
`frame` in `Outputs`, and in `Inputs` for a video input: without it both
return `None`, and the test sees `Outcome::Invalid`:

```rust
    fn frame(&self, _: &str) -> Option<Frame> {
        Some(Frame { width: 1920, height: 1080 })
    }
```

A function that works at one frame size, or allocates for it, declares that
size instead: width and height as `breaking` parameters, the output's
geometry over them, and an `accept` that refuses a flow of another frame.
`derive` then has both in the configuration. A refused flow is reported with
the reason in `startHold` of `/status`
([Waiting for inputs](../concepts/runtime.md#waiting-for-inputs-and-first-writes)).

`Caps` has no option for the scan. An input takes interlaced video too, where
its field rate is the domain's rate, and each grain is then one field. A
function for progressive video refuses the other in `accept`, with `FlowDef`
and `Refuse` from `mfdk`:

```rust
    fn accept(_: &str, flow: &FlowDef, _: &Config) -> Result<(), Refuse> {
        match flow.0["interlace_mode"].as_str() {
            None | Some("progressive") => Ok(()),
            Some(_) => Err(Refuse::new("interlaced")),
        }
    }
```

Leave the rate out of `accept`: the MFDK compares it with the domain's when it
opens the flow, and takes 100/2 for 50/1.

In `tests/no_alloc.rs` the output is what `Outputs` hands out. For video,
`grain` returns a buffer of the grain's size. For audio, `samples` returns a
type of your own, built for each block outside `rt`:

```rust
/// One block of an audio output, 4 bytes a sample, a buffer per channel.
struct Block(Vec<Vec<u8>>);

impl SamplesMut for Block {
    fn channels(&self) -> usize {
        self.0.len()
    }
    fn channel(&mut self, channel: usize) -> [&mut [u8]; 2] {
        // The flow's ring can wrap inside a block, hence two parts.
        let bytes = &mut self.0[channel];
        let half = bytes.len() / 8 * 4;
        bytes.split_at_mut(half).into()
    }
}
```

### Add an input

A running set or `persistent` singleton cannot take a new input by an
update: it takes a
[new installation](../concepts/limits.md#which-updates-keep-the-output),
which interrupts the output and loses the commands.

An input is a constant, a declaration in `describe` and a read in
`process`. In `src/lib.rs`, with `In`, `Fill` and `Read` added to
`use mfdk::{...}`:

```rust
/// The data input.
pub const SRC: In<Data> = In::new("src");
```

```rust
        // in describe
        d.input(SRC).formats(["video/smpte291"]).fill(Fill::None);
```

```rust
        // in process
        let (ins, mut outs) = t.split();
        let read = match ins.get(SRC) {
            Read::Ready(grain) | Read::Filled(grain) => grain.len(),
            Read::Missing => 0,
        };
```

The first line replaces the scaffold's `t.split()`, and `read` is yours to
use. `grain` is the grain's bytes. The fill is what a failed read gives:
[Input state and source](../concepts/mxl-io.md#input-state-and-source).
[v210](../../examples/v210/) reads video and [gain](../../examples/gain/)
a family of audio inputs.

A new input is fed in both tests. In `tests/no_alloc.rs`, `NoInputs` panics
on a read: return `Read::Ready` with a grain, or for audio with a type that
implements `mfdk::Samples`. In the scenario, name a synth for it, as in
`"inputs": {"src": "index-stamp@1"}`, or the function reads `Missing`
([Scenarios](../concepts/goldens.md#scenarios-and-rows)).

With the input the descriptor is stale and, once the output uses it, the
scenario's result differs from the merged row: repeat
[step 4](#4-raise-the-compute-version) with the next compute version.

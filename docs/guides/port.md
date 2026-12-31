# Port a function

This guide moves a media function that exists already, in any language, to
the MFDK. It needs the machine and the scaffold of
[Install](install.md) and the terms of
[Your first function](first-function.md), which it does not repeat. A coding
agent takes the same way with the skill `mfdk-port`
([Skills](../reference/skills.md)).

```mermaid
flowchart LR
  audit["1. audit"] --> settle{"2. settled?"}
  settle -- "does not fit" --> stop["no port"]
  settle -- yes --> record["3. record the old one"]
  record --> scaffold["4. scaffold"] --> move["5. move"] --> prove["6. prove it equal"]
  prove -- "a new difference" --> settle
  prove --> cut["7. cut over"]
```

## 1. Audit the old function

An old function holds decisions somebody made and things that just happened.
Both look the same in the code. A port that copies everything carries the old
mistakes along, and one that tidies up loses what people rely on. So write
down first what the function does, where each behaviour comes from, and what
becomes of it.

Copy the [audit template](../../skills/mfdk-port/references/audit.md) and
fill it in. It lists what to look at: features, data flow, timing, state,
interfaces, dependencies, deployment, tests and known defects. Each behaviour
is one row with its origin, what carries it on the MFDK, from the tables
below, and a mark that says what becomes of it. The template defines the
[origins](../../skills/mfdk-port/references/audit.md#origin), what counts as
evidence for one, and the [marks](../../skills/mfdk-port/references/audit.md#mark).

### What maps to what

| old | on the MFDK |
|---|---|
| media in and out | ports on MXL flows: video as v210 or v210a, audio as 32-bit float, ancillary data, events ([MXL I/O](../concepts/mxl-io.md)) |
| SRT, RTP, ST 2110, files, a capture card | no port for it. Another function brings the media into MXL, or an [extension](../concepts/extensions.md) with code of your own opens the device |
| its clock or main loop | one clock domain with a rate and a block. `process` runs once per tick and reads each input at the tick's index |
| inputs of several rates | video and data at the domain's rate, audio at its own. The MFDK converts no rate: a video or data input of another one reads its [fill](../concepts/mxl-io.md#input-state-and-source) |
| settings fixed at start | [parameters](../reference/declarations.md#attributes) |
| settings changed on air | [commands](../reference/declarations.md#commands), which `reduce` applies to the state |
| a phase, a count or a ramp kept from step to step | computed from the tick's index and the index a command applied at; the component stays `stateless` ([State class](../reference/declarations.md#state-class)) |
| memory of earlier input, such as a delay line or a filter | the function's own fields, in a component declared `unbounded` with a size limit ([State class](../reference/declarations.md#state-class)) |
| stored state | nothing reads the old store: the function starts on its declared defaults and takes commands |
| its control API | [fixed routes](../reference/http-api.md#routes) below `/api/v1`, one per command, with [roles](../reference/http-api.md#identity-and-roles). A function adds no route |
| its web page | files the function [serves](../reference/http-api.md#a-functions-own-ui), calling the new routes |
| its metrics | [declared metrics](../reference/observability.md#a-functions-metrics), named `<function>_<name>`, without labels |
| its log | JSON records of [declared events](../reference/observability.md#a-functions-log-records) |
| its NMOS resources | [resources](../concepts/nmos.md#resources) for the MXL transport, with ids derived from the instance, so the old ids are gone |
| a standby or a second instance | the [modes](../reference/chart.md#modes) lockstep and 2 + W |
| its deployment | an image on the runtime image and a chart rendered from the declarations ([Chart](../reference/chart.md)) |

[Known limits](../concepts/limits.md) lists what a running function cannot
do, such as which updates interrupt its output.

### What becomes of the code

| written in | way |
|---|---|
| Rust | the computation moves, the framework around it goes |
| C, C++ | rewrite the computation in Rust, or call it from Rust as a library linked into the binary. The [C ABI](../reference/c-abi.md) runs a C function, but `mfdk new`, `mfdk bless` and `mfdk check` take a Rust function only |
| Go, Python and others | the MFDK has no binding for them: rewrite the computation in Rust |
| GStreamer, FFmpeg | sources, sinks, queues, clocks and synchronisation go, as the runtime does that. What each remaining element or filter computes becomes code, or a call into a C library |

The engines of a set each compute every tick and must get equal results. Code
that reads a clock, draws random numbers, depends on the order of threads or
picks instructions by CPU does not give them. Change it, or offer the
singleton only. The lints read Rust alone, so check a C library by hand.

## 2. Settle the audit

Everybody who relies on the old function, or one person for them, answers
each `ask` and agrees to each `change` and `drop` that somebody can notice.
Write the answers into the audit. Do not port the function where the MFDK
does not carry what it is for.

The port starts when no `ask` is left. With the user's OK, commit the settled
audit to the new function's repository, since its tests cite the item ids;
leave out what may not be read there.

## 3. Record the old function

Save what the old function reads and writes while it still runs: raw grains
or samples with their indices, and each command with the index it took effect
at. The MFDK has no recorder. Write the buffers out from a build of the old
function, or read its flows with a small MXL reader.

Recording from a running system, or starting the old function with a
configuration that connects to one, needs the OK of whoever runs that system.

Cover what the `keep` items say: the start, each command, a missing input and
the extremes of the content. A few ticks of each are enough. The recordings
go into the new repository, so use media that may be published there, and
commit them only with the user's OK.

## 4. Scaffold

Write a new function as in [Start a function](install.md#5-start-a-function),
with its name in place of `demo`. It either becomes a repository of its own,
or moves into the old function's one: copy the files that `git ls-files`
lists in the scaffold onto a branch there, and decide for each file both have
which one stays.

## 5. Move the function

1. The computation goes into `compute/`, as code that depends on its
   arguments alone. Its `clippy.toml` lists what it may not call.
2. The declarations go into `src/lib.rs`: ports, domain, parameters, commands
   and state. `process` hands each tick to `compute`. The scaffold counts its
   ticks and is `unbounded`: declare what your function
   [needs](../reference/declarations.md#state-class). For audio or video, start
   from [an example](first-function.md#write-audio-or-video).
3. The scaffold's counter goes, and `src/main.rs`, `tests/no_alloc.rs` and
   the scenario change with it, as in
   [Write another function](first-function.md#write-another-function).
4. The scaffold's [profile](../reference/new.md#the-scaffold) offers every mode
   as a guess. Choose the [modes](../reference/chart.md#modes) this function
   offers and delete `.provisional()`; until then `mfdk check` lists it as open.
5. The changed declarations make the test `mfdk_descriptor_is_current` fail.
   This writes `mfdk.descriptor.json` and `mfdk.lock.json` anew; read their
   diff:

   ```sh
   MFDK_BLESS=1 cargo test --locked
   ```

## 6. Prove it equal

Put the recordings into `compute/tests/recorded/` and compare in a test. The
lint denies file access in `compute/`, its tests included, so
`include_bytes!` reads them. Each `keep` item gets a test that names it.

This one checks the scaffold `demo`, as if an old function had written the
counts 8 to 57 with the offset 7. In the function's directory, make the
recording:

```sh
mkdir -p compute/tests/recorded
python3 -c '
import struct, sys
sys.stdout.buffer.write(b"".join(struct.pack("<Q", t + 7) for t in range(1, 51)))
' > compute/tests/recorded/offset-7.bin
```

Then `compute/tests/recorded.rs`:

```rust
//! The computation against recordings of the old function.

/// 50 grains the old function wrote with the offset 7, 8 bytes each.
const OFFSET_7: &[u8] = include_bytes!("recorded/offset-7.bin");

// F1: the offset is added to every count.
#[test]
fn f1_the_counts_with_an_offset_are_the_recorded_ones() {
    assert_eq!(OFFSET_7.len(), 50 * 8);
    for (tick, old) in (1..).zip(OFFSET_7.as_chunks().0) {
        let mut grain = [0; 8];
        demo_compute::write(&mut grain, demo_compute::count(tick, 7));
        assert_eq!(&grain, old, "tick {tick}");
    }
}
```

```sh
cargo test --locked --workspace
```

It passes with the scaffold's `count` and fails, naming the tick, once
`count` computes something else.

- Integer results are equal byte for byte. Floating point can differ in the
  last bits, as `compute/` takes `sin`, `exp` and the like from the software
  `libm`. Measure the largest difference and have it accepted in the audit
  before a test allows it.
- A recording that contains an agreed `change` or `drop` stays as it is. The
  test applies that one difference to the bytes it read, names its item and
  compares the rest. Where it can be switched off in the old function, record
  without it instead.
- What `reduce` and `process` do, such as the tick a command applies at or
  the output while an input is missing, is tested with the
  [harness](../concepts/goldens.md#the-harness).
- Every other difference is a fault in the port, or something the audit
  missed: add it there and [settle it](#2-settle-the-audit).

Then record the golden rows. Where the scaffold's scenario keeps its name, its
committed row differs and `mfdk bless` refuses:
[raise the compute version](first-function.md#4-raise-the-compute-version), or
rename the scenario and prune the old row. Then run
[`mfdk check`](../reference/check.md). A scenario's inputs come from a
generator, not from a recording, so its rows guard the new function against
later changes and do not compare it with the old one.

## 7. Cut over

[Build the image](first-function.md#5-build-its-image),
[render the chart](../reference/chart.md#rendering-a-chart) and try both on a
local cluster. The runtime image holds no shell and few libraries: link a C
library statically or add it to the image. To publish both, see
[Function release](../reference/release.md).

For the running system set the values for a
[shared MXL domain](../reference/chart.md#share-a-flow-between-two-functions) and
[`auth.mode`](../reference/http-api.md#identity-and-roles), without which every
command answers 401.

1. Run the new function beside the old one, on the same inputs, with output
   flow ids of its own. Compare outputs, latency and load. The MFDK has no
   tool that compares two flows: write a small function that reads both, as
   [probe](../../examples/probe/) reads several, and counts the differences in a
   metric. A tick reads both at one index, so where the old function writes the
   same content later or earlier, give the input that is ahead a content
   offset in grains with `InputDecl::offset`. Content that depends on when the old function started cannot be
   compared this way; there the recordings are the proof.
2. Move the readers to the new flows. Or stop the old function and install the
   new one with the old output ids, which interrupts the output. The two never
   write one flow id at a time: once the old one commits after the new one,
   the new one [stops](../concepts/mxl-io.md#flows-of-the-process). An old
   function that wrote no MXL flow has no ids to take over: its readers move to
   the new flows, or a function that sends them on in the old format comes first.
3. Move the clients of the control API, the NMOS controllers, dashboards and
   alerts.
4. Keep the old function installable until the new one has proved itself. To
   go back, stop the new one first.

The audit then says for each `keep` item which test proves it, and lists the
deliberate differences.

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
| the time it writes into the media | the tick's `time()`, the time of its first index in TAI ns, rounded as libmxl does: `(i * den * 1e9 + num / 2) / num` in integers, the nearest ns ([Time](../reference/time.md#indices-and-times)). At 30000/1001 index 1 is at 33366667 ns. A step added up from a rounded period drifts away from it. TAI is 37 s ahead of UTC: a time of day takes that offset from a parameter, as `tai_utc_s` of the [timecode example](../../examples/timecode/src/lib.rs) does, since the code reads no clock |
| when it writes a grain: ahead of the grain's time, at it or after it | after the tick has ended, plus the margin its inputs take ([Schedule](../concepts/scheduler.md)): at least one period later than a program that writes as the grain's time begins. A singleton can [write ahead](../concepts/scheduler.md#writing-ahead), as far as the MXL history allows. Readers notice the difference, so settle it in the audit |
| how far back its readers read | the history of the MXL domain, and how much is enough depends on the rate: 240 ms at 25 grains a second, above libmxl's default of 200 ms ([Cut over](#7-cut-over)) |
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
| its NMOS resources | [resources](../concepts/nmos.md#resources) for the MXL transport, with ids derived from the instance, so the old ids are gone. The declaration turns them on for every instance; no chart value turns them off |
| a standby or a second instance | the [modes](../reference/chart.md#modes) lockstep and 2 + W |
| its deployment | an image on the runtime image and a chart rendered from the declarations ([Chart](../reference/chart.md)) |

### What becomes of a flow's metadata

An old function that wrote an MXL flow gave it a definition. The MFDK writes
the new one:

| in the old definition | in the new one | set |
|---|---|---|
| `id` | the id of the output in `mfdk.io`; a set's engines write flows of [derived ids](../reference/chart.md#merged-outputs) that are merged under it | per instance |
| `label`, `description` | both the `label` of the output in `mfdk.io`, else `<function> <port>` | per instance, else generated |
| group hint, `urn:x-nmos:tag:grouphint/v1.0` | the `groupHint` of the output in `mfdk.io`, else `.group()` and `.role()` of the output, else `<port>:Video`, `:Audio` or `:Data` ([Port groups](../concepts/nmos.md#port-groups-and-receiver-capabilities)). A scope after the role, such as `:device` or `:node`, is lost | per instance, else in the declaration |
| other `tags` | none of the old ones; the MFDK adds tags of its own, `urn:x-mfdk:...`, on the function, timing and merging | generated |
| `format`, `media_type` | the kind of the output and its `.format()` | in the declaration |
| rate, frame size, channels, colour | the domain's rate and the output's geometry: a literal, a [parameter](../reference/declarations.md#attributes) or, for a video geometry, that of an input | in the declaration; per instance through a parameter |
| `DID_SDID` of ancillary data | not written. `.anc()` lists the pairs in the descriptor only | in the declaration |
| `parents` | empty | generated |

A tag of the old function's own that somebody set, or that a reader selects a
flow by, is an item of the audit: nothing carries it.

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
at. A running function's video and data flows are recorded with
[`flow.py record`](local.md#6-record-and-compare-flows), which prints the index
of the first grain; the others follow it one by one. For audio write a small MXL
reader. Or write the buffers out from a build of the old function, or start the
unchanged program
[on a clock of your own](#the-old-program-on-a-clock-of-your-own).

Recording from a running system, or starting the old function with a
configuration that connects to one, needs the OK of whoever runs that system.

Cover what the `keep` items say: the start, each command, a missing input and
the extremes of the content. A few ticks of each are enough where the content
depends on the input and the settings alone.

Content that follows the time or the index needs more: a rounding fault can
hit a few hundred of the millions of grains of a day, and a port without it
then looks like the wrong side. Record both sides of every wrap, such as the
second, the minute, midnight and a dropped label, at each rate, and compare one
long run, a full day per rate, without committing it. Nobody waits for that
day:

- call the computation by index, as [below](#a-source-without-inputs), or
- run the unchanged old program
  [on a clock of your own](#the-old-program-on-a-clock-of-your-own). That also
  covers how the program picks its indices, but not its real timing.

Where the two sides differ, find out which one is wrong before the audit
says so. The recordings go into the new repository, so use media that may be published there, and
commit them only with the user's OK.

### A source without inputs

A source that follows the clock writes what the index says, so its recording
needs no running system and no waiting: call its computation for chosen
indices. Record the start of the timeline, both sides of each edge, such as a
second, a midnight or a dropped label, and recent times, at every rate and
setting the `keep` items name. Keep the index beside each grain.

The example stands for an old C source at 50 grains a second whose grain is
its own time. In the directory of the scaffold `demo`, write `record.c`:

```c
/* Prints the old source's grains at chosen indices: 8 bytes of index, then
 * the grain, both lowest byte first. */
#include <mxl/time.h>
#include <stdint.h>
#include <stdio.h>

/* The old computation, copied unchanged: the grain's time in ns. */
static void old_grain(uint8_t grain[8], uint64_t time_ns) {
    for (int i = 0; i < 8; i++) grain[i] = (uint8_t)(time_ns >> (8 * i));
}

int main(void) {
    const mxlRational rate = {50, 1};
    /* The start of the timeline, across a midnight, a recent time. */
    const uint64_t starts[] = {0, 20000 * 86400ULL * 50 - 5, 89937063840ULL};
    for (int s = 0; s < 3; s++) {
        for (uint64_t index = starts[s]; index < starts[s] + 10; index++) {
            uint8_t grain[8];
            old_grain(grain, mxlIndexToTimestamp(&rate, index));
            fwrite(&index, sizeof index, 1, stdout);
            fwrite(grain, sizeof grain, 1, stdout);
        }
    }
    return 0;
}
```

Run it with the libmxl of the builder image, twice, since a recording that
differs from run to run depends on something the port has to know:

```sh
record() {
  docker run --rm -v "$PWD:/w:ro" -w /w mfdk-builder:host sh -ec '
    cc -Wall -I/opt/mxl/include record.c \
      -L/opt/mxl/lib -Wl,-rpath,/opt/mxl/lib -lmxl -o /tmp/record
    /tmp/record'
}
mkdir -p compute/tests/recorded
record > compute/tests/recorded/clock.bin
record | cmp - compute/tests/recorded/clock.bin
```

`cmp` prints nothing. Write into the audit the commit of the old source, the
rates and settings recorded and the version of libmxl. Section 6
[compares it](#through-process).

### The old program on a clock of your own

A program that links libmxl dynamically and takes its time from it can be
recorded unchanged. A preloaded library answers the calls of `mxl/time.h`:
the time jumps to where the program would sleep to, and each grain it
commits is copied out. Write `clock.c`:

```c
/* Preloaded into the old program: starts it at REC_START, in ns of TAI, skips
 * its sleeps and appends REC_COUNT committed grains to REC_OUT: 8 bytes of
 * index, lowest byte first, then the grain, all of one grainSize. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <mxl/flow.h>
#include <mxl/time.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static uint64_t now, left, open_index;
static uint32_t size;
static uint8_t *open_grain;
static FILE *out;

static void stop(const char *why) {
    fprintf(stderr, "clock.c: %s\n", why);
    _Exit(3);
}

static const char *setting(const char *name) {
    const char *value = getenv(name);
    if (!value) stop(name);
    return value;
}

__attribute__((constructor)) static void start(void) {
    now = strtoull(setting("REC_START"), NULL, 10);
    left = strtoull(setting("REC_COUNT"), NULL, 10);
    out = fopen(setting("REC_OUT"), "ab");
    if (!out) stop("cannot open REC_OUT");
}

uint64_t mxlGetTime(void) { return now; }

/* A real sleep ends a little late as well. */
void mxlSleepUntil(uint64_t time) { if (time > now) now = time + 1000; }

void mxlSleepForNs(uint64_t ns) { now += ns; }

uint64_t mxlGetCurrentIndex(const mxlRational *rate) {
    return mxlTimestampToIndex(rate, now);
}

uint64_t mxlGetNsUntilIndex(uint64_t index, const mxlRational *rate) {
    uint64_t time = mxlIndexToTimestamp(rate, index);
    if (time == MXL_UNDEFINED_INDEX) return time;
    return time > now ? time - now : 0;
}

mxlStatus mxlFlowWriterOpenGrain(mxlFlowWriter writer, uint64_t index,
                                 mxlGrainInfo *info, uint8_t **payload) {
    mxlStatus (*next)(mxlFlowWriter, uint64_t, mxlGrainInfo *, uint8_t **) =
        dlsym(RTLD_NEXT, "mxlFlowWriterOpenGrain");
    mxlStatus status = next(writer, index, info, payload);
    if (status == MXL_STATUS_OK) {
        open_index = index;
        open_grain = *payload;
    }
    return status;
}

mxlStatus mxlFlowWriterCommitGrain(mxlFlowWriter writer,
                                   const mxlGrainInfo *info) {
    mxlStatus (*next)(mxlFlowWriter, const mxlGrainInfo *) =
        dlsym(RTLD_NEXT, "mxlFlowWriterCommitGrain");
    mxlStatus status = next(writer, info);
    if (!left || status != MXL_STATUS_OK) return status;
    if (info->validSlices != info->totalSlices) stop("a partial grain");
    if (info->flags & MXL_GRAIN_FLAG_INVALID) stop("an invalid grain");
    if (size && size != info->grainSize) stop("another grainSize");
    size = info->grainSize;
    if (fwrite(&open_index, sizeof open_index, 1, out) != 1 ||
        fwrite(open_grain, size, 1, out) != 1) stop("cannot write");
    if (--left == 0) {
        if (fclose(out)) stop("cannot write");
        kill(getpid(), SIGTERM);
    }
    return status;
}
```

It records a program without inputs that writes the grains of one flow from
one thread. Extend it for samples, for several flows, for grains of changing
size, or where a `keep` item needs partial or invalid grains. Bytes the
program leaves unwritten hold an older grain. To find them, record the same
indices from two starts; compare only what the program writes.

A program that sleeps or reads the time in another way, such as
`clock_gettime` or `std::this_thread::sleep_for`, needs those calls replaced
too: with a clock that stands still it may never end.

Build the old program with the libmxl of the builder image and start it in
there, in a container without a network and with an MXL domain of its own.
Use your program's own build and settings. This `old.c` stands for one, a
source at 50 grains a second whose grain is its own time:

```c
#include <mxl/flow.h>
#include <mxl/mxl.h>
#include <mxl/time.h>
#include <stdlib.h>
#include <string.h>

static const char *flow =
    "{\"id\": \"5fbec3b1-1b0f-417d-9059-8b94a47197ed\","
    " \"label\": \"old\", \"description\": \"old\", \"parents\": [],"
    " \"format\": \"urn:x-nmos:format:data\","
    " \"media_type\": \"video/smpte291\","
    " \"tags\": {\"urn:x-nmos:tag:grouphint/v1.0\": [\"old:data\"]},"
    " \"grain_rate\": {\"numerator\": 50, \"denominator\": 1}}";

int main(void) {
    const mxlRational rate = {50, 1};
    mxlInstance mxl = mxlCreateInstance(getenv("MXL_DOMAIN"), "");
    mxlFlowWriter writer;
    mxlFlowConfigInfo config;
    bool created;
    if (!mxl || mxlCreateFlowWriter(mxl, flow, "", &writer, &config, &created))
        return 1;
    for (uint64_t index = mxlGetCurrentIndex(&rate);; index++) {
        uint64_t time = mxlIndexToTimestamp(&rate, index);
        mxlGrainInfo info;
        uint8_t *grain;
        if (mxlFlowWriterOpenGrain(writer, index, &info, &grain)) return 2;
        memcpy(grain, &time, sizeof time);
        info.grainSize = sizeof time;
        info.validSlices = info.totalSlices;
        mxlFlowWriterCommitGrain(writer, &info);
        mxlSleepForNs(mxlGetNsUntilIndex(index + 1, &rate));
    }
}
```

This records it across the midnight 20000 days after the start of the
timeline:

```sh
record() {
  docker run --rm --network none -v "$PWD:/w:ro" -w /w \
    -e REC_START="$1" -e REC_COUNT="$2" mfdk-builder:host sh -euc '
    cc -I/opt/mxl/include old.c \
      -L/opt/mxl/lib -Wl,-rpath,/opt/mxl/lib -lmxl -o /tmp/old
    cc -Wall -shared -fPIC -I/opt/mxl/include clock.c -o /tmp/clock.so
    mkdir /tmp/domain
    MXL_DOMAIN=/tmp/domain REC_OUT=/tmp/grains LD_PRELOAD=/tmp/clock.so \
      timeout 60 /tmp/old >&2 || s=$?
    case ${s:-0} in
      0 | 143) cat /tmp/grains ;;
      *) echo "the old program ended with $s" >&2; exit 1 ;;
    esac'
}
mkdir -p compute/tests/recorded
record 1727999999000000000 100 > compute/tests/recorded/midnight.bin
record 1727999999000000000 100 | cmp - compute/tests/recorded/midnight.bin
```

143 is the end by the signal `clock.c` sends after the last grain, which the
shell reports as `Terminated`. 124 is the limit of 60 seconds: the program
waits in a way `clock.c` does not replace, or the recording takes longer.
`cmp` prints nothing. Check the size as well, since a program that ends early
leaves a short file: 100 x (8 + the grain's size) bytes, here 1600.

`record.c`, `old.c` and `clock.c` are no part of the new function. Keep them
beside the audit, or delete them once the recordings are settled.

### A start that could touch a shared system

An old executable that connects, registers or writes to a shared system as it
starts is not started for a recording. Copy or link its computation into a
small program instead, as `record.c` does: the unchanged lines, called with
the arguments the old loop gave them.

Such a recording proves the computation only. It does not show what the old
program did around it: its start, the indices it picked or left out, late and
repeated grains, how it handled a command or a missing input, or the
definition of its flow. Read those in the source and mark the evidence as
read, not run, or record them once the owner of the system agrees. Check by
hand that nothing the lines depend on was left behind: globals, compile
flags, the locale, the time zone and the CPU's instructions.

## 4. Scaffold

Write a new function as in [Start a function](install.md#5-start-a-function),
with its name in place of `demo`.
[The templates](../reference/new.md#the-templates) says which functions start
with `--template source`. The scaffold either becomes a repository of its own,
or moves into the old function's one: copy the files that `git ls-files`
lists in the scaffold onto a branch there, and decide for each file both have
which one stays.

## 5. Move the function

1. The computation goes into `compute/`, as code that depends on its
   arguments alone. Its `clippy.toml` lists what it may not call.
2. The declarations go into `src/lib.rs`: ports, domain, parameters, commands
   and state. `process` hands each tick to `compute`. The default scaffold
   counts its ticks and is `unbounded`: declare what your function
   [needs](../reference/declarations.md#state-class). For audio or video, start
   from [an example](first-function.md#write-audio-or-video).
3. The default scaffold runs on a hard real-time domain. A step that needs no
   guaranteed CPU can run on a pull domain, as `--template source` does. To
   move a `count` scaffold to one, two places change, and the image's
   Dockerfile does not:
   - `describe` takes `.execution(Exec::SoftRtPull)`. Such a domain has no
     `unbounded` component, so the [state class](../reference/declarations.md#state-class)
     is another one.
   - `src/main.rs` calls `mfdk::run_pull` with the loop of
     [the timecode example](../../examples/timecode/src/main.rs). The start
     refuses the entry point of the other kind.
4. The scaffold's own content goes, and `src/main.rs`, `tests/no_alloc.rs` and
   the scenario change with it, as in
   [Write another function](first-function.md#write-another-function).
5. The scaffold's [profile](../reference/new.md#the-profile) offers every mode
   as a guess. Choose the [modes](../reference/chart.md#modes) this function
   offers and delete `.provisional()`; until then `mfdk check` lists it as open.
6. The changed declarations make the test `mfdk_descriptor_is_current` fail.
   This writes `mfdk.descriptor.json` and `mfdk.lock.json` anew; read their
   diff:

   ```sh
   MFDK_BLESS=1 cargo test --locked
   ```

## 6. Prove it equal

Put the recordings into `compute/tests/recorded/` and compare in a test. The
lint denies file access in `compute/`, its tests included, so
`include_bytes!` reads them. Each `keep` item gets a test that names it.

This one checks a fresh scaffold `demo`, as if an old function had written the
counts 8 to 57 with the offset 7. The `demo` changed in
[Your first function](first-function.md) counts every tick twice and fails it
at tick 1: write another one with the
[install guide's command](install.md#5-start-a-function), with
another directory in place of both `../functions`. In the function's
directory, make the recording:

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

### Through `process`

That test calls `compute` alone. The tick's time, the state, the ports and
the committed length lie outside it, so compare the whole step as well, with
the [harness](../concepts/goldens.md#the-harness). It runs without libmxl.

This continues [the source without inputs](#a-source-without-inputs). `demo`
becomes that source with two changes in `src/lib.rs`. In `describe`, the
output commits [the eight bytes](../reference/descriptor.md#length-of-a-data-grain)
the old one did:

```rust
        d.output(COUNT)
            .domain(TICK)
            .format("video/smpte291")
            .max_bytes(8)
            .identity(Identity::L3);
```

`process` writes the tick's time. It no longer reads the state, so its
parameter `p: &State` becomes `_: &State`:

```rust
        let time = t.time();
        let (_, mut outs) = t.split();
        compute::write(outs.get_mut(COUNT), time);
```

The harness is a feature of `mfdk`. Add it to `Cargo.toml`, with the `rev` the
main dependency has:

```toml
[dev-dependencies]
mfdk = { git = "https://github.com/qvest-digital/MFDK", rev = "<rev>", features = ["harness"] }
```

Then `tests/recorded.rs`:

```rust
//! `process` against recordings of the old function.

use demo::{COUNT, Counter};
use mfdk::test::Harness;

/// 30 grains of the old source at 50/1: 8 bytes of index, 8 of grain.
const CLOCK: &[u8] = include_bytes!("../compute/tests/recorded/clock.bin");

// T1: a grain holds its own time.
#[test]
fn t1_process_writes_the_recorded_grains() {
    let records = CLOCK.as_chunks::<16>().0;
    assert_eq!(records.len(), 30);
    for record in records {
        let (index, old) = record.split_at(8);
        let index = u64::from_le_bytes(index.try_into().unwrap());
        let run = Harness::<Counter>::new().run(index..index + 1);
        assert!(run.data(COUNT, index) == old, "index {index}");
    }
}
```

```sh
cargo test --test recorded
```

It compares the length too: without `max_bytes(8)` it fails at index 0. A
function that remembers earlier ticks runs the recorded range in one `run`,
its commands given with `command_at`. An input is fed from a
[synth](../concepts/goldens.md#the-harness), not from a recording: record the
old function on the same content, or compare `compute` alone.

### What may differ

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
[run it on this machine](local.md), then
[render the chart](../reference/chart.md#rendering-a-chart) and try both on a
local cluster. The runtime image holds no shell and few libraries: link a C
library statically or add it to the image. To publish both, see
[Function release](../reference/release.md).

The history of the MXL domain, 200 ms unless set, decides two things. A
function that writes ahead of the clock does not start where it is too short.
A reader of the outputs has less than its full margin, at about 30 grains a
second or fewer on the default. The step `budget` of `mfdk check` gives both
durations ([History](../reference/check.md#history)). A flow keeps the history
it was created with, so set it before the function starts.

For the running system set the values for a
[shared MXL domain](../reference/chart.md#share-a-flow-between-two-functions) and
[`auth.mode`](../reference/http-api.md#identity-and-roles), without which every
command answers 401.

1. Run the new function beside the old one, on the same inputs, with output
   flow ids of its own. Compare outputs, latency and load.
   [`flow.py compare`](local.md#6-record-and-compare-flows) compares two video or
   data flows of one domain byte for byte, also a fixed number of grains apart
   where the old function writes the same content later or earlier. For audio, or
   to let a difference pass, write a small function that reads both, as
   [probe](../../examples/probe/) reads several, and counts the differences in a
   metric; there `InputDecl::offset` gives the input that is ahead a content
   offset. Content that depends on when the old function started cannot be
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

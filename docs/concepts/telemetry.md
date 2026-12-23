# Telemetry topics

A telemetry topic carries a value `process` computes each tick and a page
only shows, such as the level of a meter. It is no state: it is not in the
log, not in the view and not replicated.

```rust
use mfdk::{Describe, Telemetry, Tick, Topic};

/// The levels of each channel, in full scale.
#[derive(Clone, Copy, Telemetry)]
struct Meters {
    peak: [f32; 2],
    rms: [f32; 2],
}

const METERS: Topic<Meters> = Topic::new("meters");

fn describe(d: &mut Describe) {
    d.telemetry(METERS).max_hz(50);
}

fn process(t: &mut Tick<'_>) {
    t.telemetry(METERS).publish(&Meters {
        peak: [0.5, 0.25],
        rms: [0.2, 0.1],
    });
}
```

The value is `bool`, an integer of 8 to 64 bits, `f32`, `f64`, a fixed
array of one of them, or a `Copy` struct of such values that derives
`Telemetry`. A struct is one value: its fields are of the same tick, and a
client receives it as an object,
`{"peak": [0.5, 0.25], "rms": [0.2, 0.1]}`. A `u64` or `i64` arrives as a
decimal string, also inside an array or a struct, since a browser rounds
a JSON number above 2^53. A function that wants a number a browser can
compute with publishes `u32`, `i32` or `f64`. `max_hz` is the highest rate
a stream sends the topic at, 25 unless given and 60 at most. The C ABI
cannot declare or publish a topic.

Nothing limits the size of a value. Each scalar takes 8 bytes in each of
the ring's 128 places, so a topic of 8192 scalars holds 8 MiB for as long
as the engine runs. `publish` copies every scalar on the tick thread, and
each message carries the whole value as JSON.

```mermaid
flowchart LR
  P["process, on the tick thread"] -- "publish" --> R[("ring of 128 per topic")]
  R -- "newest, every 10 ms" --> L["latest value"]
  L -- "at most max_hz, against credit" --> S1["stream"]
  L -- "at most max_hz, against credit" --> S2["stream"]
```

`publish` copies the value onto the topic's ring. It never allocates,
locks or waits, so it runs in a hard-rt `process`. A full ring overwrites
its oldest value, and each value overwritten before the supervisor's next
turn is counted in `mfdk_telemetry_dropped_total`. The values between two
turns are skipped on purpose and not counted: only the newest is sent on.

A client names the topic `telemetry:meters` in its `hello` on the
[view stream](../reference/http-api.md#the-view-stream) and grants credit
for the messages it can take. The browser module and `mfdk-client` ask for
no telemetry topic. A stream that opens late gets the newest value first;
nothing is sent twice, kept or resumed.

Each stream carries the values of the engine it is connected to, and
each message names that engine's `slot` in the set. They are what that
engine's `process` computed, also for a tick it then withheld. Another
engine can publish other values for the same tick, for example from an
input it read differently. A tick a joining replica replays publishes
nothing.

# Telemetry topics

A telemetry topic carries a value `process` computes each tick and a page
only shows, such as the level of a meter. It is no state: it is not in the
log, not in the view and not replicated.

```rust
use mfdk::{Describe, Tick, Topic};

/// The peak of each channel, in full scale.
const PEAK: Topic<[f32; 2]> = Topic::new("peak");

fn describe(d: &mut Describe) {
    d.telemetry(PEAK).max_hz(50);
}

fn process(t: &mut Tick<'_>) {
    t.telemetry(PEAK).publish(&[0.5, 0.25]);
}
```

The value is `bool`, an integer of 8 to 64 bits, `f32`, `f64`, or a fixed
array of one of them. `max_hz` is the highest rate a stream sends the
topic at, 25 unless given and 60 at most. The C ABI cannot declare or
publish a topic.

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

A client names the topic `telemetry:peak` in its `hello` on the
[view stream](../reference/http-api.md#the-view-stream) and grants credit
for the messages it can take. A stream that opens late gets the newest
value first; nothing is sent twice, kept or resumed.

Each stream carries the values of the engine it is connected to, and
each message names that engine's `slot` in the set. They are what that
engine's `process` computed, also for a tick it then withheld. Another
engine can publish other values for the same tick, for example from an
input it read differently. A tick a joining replica replays publishes
nothing.

# Observability

An engine exports its metrics on the ops listener and writes its log as
JSON lines on stdout. The `mfdk-obs` crate holds the metric registry, the
logger and the listener; the runtime feeds them.

```text
tick thread --- Report ring ---> supervisor -- counts, gauges --> registry --> GET /metrics
            \-- metric writes (atomics) ----------------------> registry
            \-- log records, Record ring --> supervisor --> logger --> stdout
control threads ----------------------------------------------> logger --> stdout
```

The tick thread neither allocates nor locks for either: a metric write is
an atomic add or store, and a log record is a fixed-size `Record` pushed
on a ring of 1024 that the supervisor drains every 10 ms.

## The ops listener

The listener binds `MFDK_OPS_LISTEN`, `0.0.0.0:9090` when unset, the
chart's `ops` port. It answers HTTP/1.1 `GET` and `HEAD`, one request a
connection, at most 16 connections at once, each with 2 s in all to
send its request; another method is answered 405, another path 404. An address it
cannot bind refuses the start, exit 78. The bound address is logged as
`ops.listening`. A failed accept, such as one out of file descriptors,
is logged as `ops.accept_failed` and retried after 100 ms. A 405 names
the allowed methods in `Allow`.

| path | answer |
|---|---|
| `/metrics` | the registry in the Prometheus text format 0.0.4 |

## Metrics

`schemas/metrics-schema.json` is the contract: each series' name, type,
unit, labels and the profiles that export it, `singleton`, `lockstep`
or `2w`. The registry reads it at build time and refuses a
series it does not list, a label it does not give the series, or a value
outside a label's closed set. A label whose schema entry is a source,
such as `output`, takes the booking's port names.

| group | series |
|---|---|
| build | `mfdk_build_info`, `mfdk_instance_info`, `mfdk_lifecycle_state` |
| process | `mfdk_process_cpu_throttled_seconds_total` and `mfdk_process_cpu_pressure_ratio`, read from the cgroup once a second |
| RT | `mfdk_rt_setup` per set-up step, the worst outcome over the threads that ran it; `mfdk_rt_heartbeat_total`; `mfdk_rt_unlocked_buffers_total`, `mfdk_rt_leaked_buffers_total` |
| ticks | `mfdk_tick_total`, `mfdk_tick_deadline_misses_total`, `mfdk_tick_overrun_withheld_total`, `mfdk_output_ticks_total` by outcome, `mfdk_output_member_state`, `mfdk_output_write_failures_total`, `mfdk_input_reopens_total` |
| replica | role, term, commit and applied index, `mfdk_replica_withheld_ticks_total` by reason, reversals, the unattributed-fault alarm, late commits, gate timeouts, divergence per output, committed ticks not hashed, units without a strict majority hash per output, `mfdk_input_lateness_ratio` |
| clock | the kernel's TAI offset, steps, and for a replica whether its clock is verified and its guard |
| telemetry | log records suppressed or dropped, lane reports dropped, the function's records dropped |

`mfdk_build_info` carries the MFDK version, the function, its compute
version, the compatibility key, and of the libmxl the process mapped, as
`/proc/self/maps` names it, its sha256 and the key of the domain runtime
it came from (`share/mfdk/domain-runtime-key` beside its `lib`). One
that cannot be read is empty and logged as `build_info.incomplete`.

`mfdk_lifecycle_state` is 1 for one state at a time:

```mermaid
stateDiagram-v2
    [*] --> starting
    starting --> producing: ready
    starting --> clock_unverified: a replica's clock not verified
    starting --> fence_held: withdrawn
    clock_unverified --> producing
    fence_held --> producing
    producing --> starting: not ready
    producing --> clock_unverified
    producing --> fence_held
    starting --> restart_wait: slot 0 on an emptied store
    producing --> draining: signal
    starting --> draining: signal
```

### A function's metrics

A function declares a metric in `describe` and writes it from `process`
through its tick:

```rust
use mfdk::{Counter, Metric};

const FRAMES: Metric<Counter> = Metric::new("frames_total");
// describe: d.metric(FRAMES.name(), FRAMES.kind());
// process:  t.metric(FRAMES).inc();
```

Its series is `<function>_<name>`, with no labels, each hyphen of the
function's name an underscore: `frame-sync` declaring `frames_total`
exports `frame_sync_frames_total`. A name is lower-case letters, digits
and underscores. A histogram's buckets are the powers of 4 from 1 to
4^15. The function's metrics export at most its series budget, 500
unless `describe` declares one; a counter or gauge is one series, a
histogram 19. A write to a name the function did not declare, a write
of another kind, and a log record of an undeclared event are dropped
and counted in `mfdk_function_records_dropped_total`; the first is
logged as `function.records_dropped`.

## Logs

Each record is one JSON object on a line of stdout:

| field | value |
|---|---|
| `ts` | RFC 3339 in UTC with nanoseconds |
| `level` | `debug`, `info`, `warn` or `error` |
| `event` | the event's id |
| `msg` | one line for a reader |
| `kind` | `event` |
| `function`, `namespace`, `pod` | the process's context, from the function and `MFDK_NAMESPACE` and `MFDK_POD_NAME` |

and the event's own fields, which never replace the fields above. Each
event id is limited to bursts of 10 records, refilled at one a second;
a record over the limit is counted in `mfdk_log_records_suppressed_total`
and not written. A line stdout refuses is counted in
`mfdk_log_records_dropped_total{thread_class="control"}`.

| event | level | when |
|---|---|---|
| `ops.listening` | info | the ops listener is bound |
| `rt.setup`, `rt.degraded` | info, warn | a set-up report, `rt.degraded` when a step degraded |
| `readiness` | info | readiness changed |
| `signal` | info | a signal starts the drain |
| `exit`, `exit.failed` | info, error | the process ends with a message; `code` and `reason` |
| `input.margin` | info | a singleton raised its margin for an input |
| `input.unopened` | warn | an input's flow was not opened |
| `output.write_failed` | warn | the first failed write of a run |
| `tick.gap` | warn | ticks not computed |
| `clock.stepped` | warn | the clock stepped |
| `verifier.behind`, `verifier.unopened` | warn | committed ticks not hashed; a member flow that does not read back |
| `arrivals.failed` | warn | the arrival observer's domain did not open |
| `rt.records_dropped` | warn | the tick thread's ring was full |
| `function.records_dropped` | warn | once, the first metric write or log record of the function that names nothing it declared |
| `ops.accept_failed` | warn | the ops listener could not accept a connection; it retries after 100 ms |
| `build_info.incomplete` | warn | the libmxl hash or the domain runtime key could not be read |
| `replica.withdrawal` | info | the replica withdrew or resumed |
| `replica.joined` | info | a class-3 replica joined from a replayed state |
| `replica.replay_too_slow` | warn | a class-3 join's `replay_too_slow` flag changed; `too_slow` |
| `replica.core_refused` | error | a class-3 replica's donated core was refused for good |
| `replica.committed_late` | warn | ticks committed after the lane withheld them |
| `replica.restart_wait` | warn | slot 0 waits for restart empty |
| `replica.no_majority_hash` | error | a unit without a strict majority hash |
| `replica.shadow_unrecorded` | warn | units withheld in shadow not recorded, the ring to the decider full; `units` |
| `fault.record`, `fault.record_not_cleared` | warn | the fault record at start; a record not cleared |
| `fault.unattributed` | error | a majority halted at a tick that applied no command |
| `fault.reversal` | warn | commands voided after their ticks were on air |
| `departure.class`, `departure.step`, `departure.api` | info, info, warn | a replica's departure |
| `remedy.deleted`, `remedy.api` | info, warn | the leader's remedy at 2 + W |
| `contact.thread_ended` | error | a contact exchange thread ended; the process aborts |

### A function's log records

A function declares a log event with up to five field names in
`describe` and records it from `process` with up to five integers, which
take the declared names in order:

```rust
use mfdk::LogEvent;

const WRAPPED: LogEvent = LogEvent::new("wrapped");
// describe: d.log_event(WRAPPED.name(), &["hours"]);
// process:  t.log(WRAPPED, &[24]);
```

The record is written as the event `<function>.<name>` at level `info`,
with `index`, the tick's first index, and the fields. A record the ring
has no room for is counted in
`mfdk_log_records_dropped_total{thread_class="rt"}` and logged as
`rt.records_dropped`.

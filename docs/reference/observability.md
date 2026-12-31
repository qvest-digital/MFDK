# Observability

An engine and the witness export their metrics and answer their probes on
the ops listener, and write their log as JSON lines on stdout. The
`mfdk-obs` crate holds the metric registry, the logger, the health flags
and the listener; the runtime and the witness feed them. Dashboards and
alert rules over the series ship as files.

```text
tick thread --- Report ring ---> supervisor -- counts, gauges --> registry --> GET /metrics
            \-- metric writes (atomics) ----------------------> registry
            \-- log records, Record ring --> supervisor --> logger --> stdout
            \-- telemetry, a ring per topic --> supervisor --> view streams
control threads ----------------------------------------------> logger --> stdout
```

The tick thread neither allocates nor locks for any of them: a metric
write is an atomic add or store, a log record is a fixed-size `Record`
pushed on a ring of 1024 that the supervisor drains every 10 ms, and a
[telemetry value](../concepts/telemetry.md) goes on its topic's ring.

## The ops listener

The listener binds `MFDK_OPS_LISTEN`, `0.0.0.0:9090` when unset, the
chart's `ops` port. It answers HTTP/1.1 `GET` and `HEAD`, one request a
connection, at most 16 connections at once, each with 2 s in all to
send its request and read the answer; another method is answered 405,
another path 404. A 405 names the allowed methods in `Allow`. An
address it cannot bind refuses the start, exit 78. The bound address is
logged as `ops.listening`. A failed accept, such as one out of file
descriptors, is logged as `ops.accept_failed` and retried after 100 ms.
The probes share the 16 connections with every other client, so the
chart's `networkPolicy.opsFrom`, with `networkPolicy.enabled`, names who
else may reach the port.

| path | answer |
|---|---|
| `/livez`, `/healthz` | 200 while the process's heartbeats advance, else 503 |
| `/startupz` | 200 once the supervisor runs, else 503 |
| `/readyz` | 200 while the process is ready and not draining, else 503 |
| `/status` | JSON, `schemas/mfdk-status-v1.schema.json` |
| `/delivering` | JSON: per output, the newest tick written, null while disabled, whether the process writes at the clock, which a ready replica that withholds for its key does not, and whether an NMOS connection `disabled` it, or `pending` until the lane runs: through the first read of the inputs, the wait for the set's starting timing, and while a followed input holds the lane unbuilt; an engine only |
| `/replicas` | JSON: whether this replica is ready, and per voter of the set whether it hears that voter directly, `direct`, whether that voter's clock lies [within the guard](../concepts/verification.md#two-voters-apart) of its own, `clockWithin`, whether a [clock verdict](../concepts/verification.md#clock-verdicts) judges it out, `clockOut`, and what it last heard from it; a replica only, and 404 on an engine whose start is still held; and the slots of the set it has heard no report from since their contact last broke, `unheard`, which a fresh voter waits on before it proposes a restart empty; an engine's also its newest configuration, `configuration`: its voter sets, `halves`, one or the old and the new half of a joint one, its `learners`, and whether it committed, `committed`, which it reads once it applied the configuration's entry. The witness's also says whether it still measures w, `measuring` |
| `/metrics` | the registry in the Prometheus text format 0.0.4; 503 until `/startupz` answers 200, as a counter kept across starts is not read yet |

The chart's startup, readiness and liveness probes read `/startupz`,
`/readyz` and `/livez`. The supervisor publishes the JSON pages every
100 ms, the witness after each turn. A reader of `/status` ignores a
field it does not know. An engine's page carries its build, in a set
with the config hash it joins under, `build.configHash`, its RT set-up,
clock, outputs, inputs and, in a set, its replica state, `replica`, null
early in the start, with its newest
configuration as `/replicas` carries it, `membership`, and while the
first read waits for an input's flow, the log gives no timing 10 s into
the start, a followed input holds its lane unbuilt or the lane builds the
start hold, `startHold`, its reason `inputs_pending`, `voters_pending`
with the voters `heard` and the number `needed`, `lane_building` or, for
an engine whose build failed after the lane started on the others,
`opening`. For an engine that only the [guard
check](../concepts/runtime.md#compute-and-guard-checks) keeps from
ready it adds `readyHold` with the `check`, `requiredNs` and `limitNs`. Each entry in `inputs` gives `name`, `floorSource` and `state`
(`live`, `filled`, `disabled` while its NMOS receiver is switched off,
`refused` or `unconfigured`). Where available,
`historyNs` gives the readable history and `earliestCommitNs` the
upstream's earliest commit. The witness's page
carries its role, indices, timing in force, log bytes
against the cap, whether it is late or still measuring w, and per engine
its snapshot index and whether it is in contact. `/delivering` and
`/replicas` have no schema yet, and
their fields may change.

An input's floor source, `floorSource` in `/status` and
`mfdk_input_floor_source`, says where the margin floor it requires comes
from: `flow` where the definition of the flow it reads carries the
upstream's write lateness; where it carries none, `configured` if the
input's floor is configured, else `untagged`. An input absent at the end
of the first start's wait and still without a flow has `configured` or
`default`. The bootstrap marker carries the inputs absent then, so every
replica of a set names them; any other input whose flow is not known yet
has none.

## Health

Two heartbeats keep a process alive: the tick thread's, which each lane
report advances, and the supervisor's, which each of its turns advances.
`/livez` answers 503 once the tick heartbeat stood still for longer than
8 ticks or 1 s, whichever is longer, or the supervisor's for longer than
5 s. The witness has no tick thread; its turns advance the supervisor's
heartbeat. Before the supervisor starts, and once the process drains,
`/livez` checks nothing.

`/readyz` is held once established, and the `readiness` event logs
each change of what it answers:

```mermaid
stateDiagram-v2
    [*] --> not_ready
    not_ready --> ready: ready, a replica with a majority of the configured voters
    ready --> unhealthy: not ready, or a replica out of majority contact
    unhealthy --> ready: healthy again
    unhealthy --> out: unhealthy for T_unready, 5 s
    out --> ready: healthy again
```

`ready` and `unhealthy` answer 200, `not_ready` and `out` 503. The
witness's readiness is the same rule over its own turns. `/readyz`
answers 503 without the hold once the process drains: a singleton from a
signal on, a replica from its departure's first `Wait`, `Write` or
`Leave`, the witness from a signal on.

## Metrics

`schemas/metrics-schema.json` is the contract: each series' name, type,
unit, labels and the profiles that export it, `singleton`, `lockstep`,
`2w` or `witness`. Every label is a closed set, a configured port or
a slot, or, on an `_info` series, an id of which each port has one at a
time, so a process exports a fixed count of series per input and per output, and
an input family that count per member. An instance configured with
`metrics.inputLatenessHistogram: true` adds each input's commit lateness
histogram, 19 series (16 buckets, `+Inf`, sum and count). The registry
reads it at build time and refuses a
series it does not list, a label it does not give the series, or a value
outside a label's closed set. A label whose schema entry is a source,
such as `output`, takes the instance's port names.

Each input adds 19 series on a singleton and 32 on a replica. The
replica's `mfdk_input_lateness_ratio` adds 11 buckets, a sum and a
count. With the optional commit lateness histogram the totals are 38
and 51. Two inputs therefore add 64 series to a replica, or 102 with
the histogram, on top of its base and output series. Each further peer
adds 10 series to a replica and each command 9 to any process. With IS-05
on, each port with an NMOS role also adds its
`mfdk_nmos_activation_late_seconds`, with IS-12 on the 5 of its status
monitor.

The runtime test checks the total for 64 inputs with 4 outputs and
24 inputs with 9 outputs, on a set of three with one command, against
`300 + 106 * outputs + 32 * inputs` (51 per input with the histogram).
That is a check on growth and no limit of a process: further commands
and peers add to it as above, as does what is registered after the
start, the activation lateness and monitor statuses of the ports and
the contact age and clock offset of the peers.

| group | series |
|---|---|
| build | `mfdk_build_info`, `mfdk_instance_info`, `mfdk_lifecycle_state`, `mfdk_replica_start_held` by reason, 1 while the first read waits for an input's flow or a followed input holds the lane unbuilt (`inputs_pending`), from the recorded build until every output wrote its first tick (`lane_building`), while an output's ring bound is below the write-ahead (`ring_short`), while a [class-3](../concepts/joins.md#join-classes) joiner is too slow to replay (`replay_too_slow`), or while the guard check alone keeps the engine, which commits on, from ready (`start_bound`) |
| process | `mfdk_process_cpu_throttled_seconds_total` and `mfdk_process_cpu_pressure_ratio`, read from the cgroup once a second on a thread of its own, so a read the kernel holds back leaves them at their last value and `/livez` at 200; `mfdk_process_ring_shortfall_bytes`, what the output flows' files, their rings above all, need above the container's memory limit, taken once the lane is built: above 0 the process is killed for memory as it fills them; 0 where they fit or there is no limit. The chart sizes the limit [from the rings](chart.md) |
| RT | `mfdk_rt_setup` per set-up step, the worst outcome over the threads that ran it; `mfdk_rt_heartbeat_total`; `mfdk_rt_unlocked_buffers_total`, `mfdk_rt_leaked_buffers_total` |
| ticks | `mfdk_tick_total`, `mfdk_tick_deadline_misses_total`, `mfdk_tick_overrun_withheld_total`, `mfdk_output_ticks_total` by outcome, `mfdk_output_member_state` by state, at the newest tick: `pending` before the lane's first; `committing`; `withheld`; `fenced`, withheld by the fence or the clock; `disabled`, its sender switched off; `stopped`, another writer took the flow; `mfdk_output_write_failures_total`, `mfdk_input_floor_source` by source; `mfdk_tick_load_ratio`, from a tick's wake to the end of `process`, and `mfdk_tick_wake_late_ratio`, from the instant its inputs are due to that wake, both in tick periods and the same for every output of the lane; `mfdk_output_head_offset_ratio`, the clock less the end of the newest committed tick, in tick periods: it grows while the output withholds, is below 0 for one written ahead, and is NaN before the first commit and once another writer took the flow |
| inputs | `mfdk_input_state` by state, at the newest tick: `filled`, `disabled`, `refused` or `unconfigured` as the set has the input, else what the tick's read found: `live`; `waiting`, no flow open and no good read since the start; `late`, the writer had not reached the tick; `lost`, anything else. `/status` shows such an input as `live`. `mfdk_input_ticks_total{input,decision}`, the computed ticks: `used`, its content; `filled`, its fill, as the set has the input down; `failed`, a read of this replica that failed. `mfdk_input_reopens_total`, and over all inputs `mfdk_input_reopen_reasons_total{reason}`: `absent`, the input read no flow; `flow_invalid`, the flow's data file was replaced; `stalled`, its head stopped and the file was replaced |
| ports | which flow each port has. `mfdk_input_info{input,flow_id,domain}`, 1 for the flow the input reads and the id its MXL domain has in `domain_def.json`, read once at the start and empty where that file gave none then; an input whose connection is switched off has no such series, and one connected to another flow has only the new one. `mfdk_input_offset_seconds{input}`, how far behind the tick the input's content is read, NaN while the rate of a continuous input's flow is not known. `mfdk_output_info{output,member_flow_id,output_flow_id,identity,preference}`, 1 for the flow this process writes, the output flow it is a member of, its identity, and how the merge chooses among the members: `FirstArrival` or `Ordered`. A singleton writes the output flow itself and has an empty `preference` |
| replica | `mfdk_replica_role`, `mfdk_replica_term`, `mfdk_replica_commit_index`, `mfdk_replica_applied_index`, `mfdk_replica_withheld_ticks_total` by reason, `mfdk_replica_void_reversal_total`, the unattributed-fault alarm `mfdk_replica_process_fault_unattributed`, late commits `mfdk_replica_committed_late_total`, gate timeouts `mfdk_replica_departure_gate_timeouts_total`, `mfdk_replica_diverged` per output, committed ticks not hashed `mfdk_replica_unhashed_ticks_total`, units without a strict majority hash per output `mfdk_replica_no_majority_hash_total`, `mfdk_replica_restarted_empty_timestamp_seconds` by cause, when a restart empty formed the group, else 0, `mfdk_replica_resync_total` by outcome, the attempts of a class-3 replica to [join by replay](../concepts/joins.md), `completed` or `failed`, a failed one being tried again unless its cause is final, `mfdk_replica_memory_resets_total`, the [resets of its signal state](../concepts/commit-and-withhold.md#a-reset-of-the-memory), `mfdk_input_lateness_ratio`; `mfdk_replica_fence_lag_seconds`, of the [fence](../concepts/contact.md#the-fence), the clock less the newest instant that the echoes of a majority cover, so it grows while the replica hears none and is NaN before the first; `mfdk_replica_verdicts_total{output,verdict}`, what the leader found of a unit once it is committed, counted alike by every replica that applies it: `agree`, no engine differs, which is committed only for an engine no verdict agreed with yet; `diverged`, a majority outvoted those that differ; `baseline`, of two engines that differ the baseline's content holds; `minority`, engines differ and the content that holds has no majority of the engines; `mfdk_replica_compat_mismatch{reason}`, 1 while its compatibility `key`, or the `version`s the key is built under, differ from the baseline's, or its `config` from that of a replica it hears; `mfdk_replica_roll_departed`, on the witness too, 1 from the commit of an engine's departure for a roll or an unknown cause until its slot's next incarnation is in the configuration, at most 5 min |
| apply lead | `mfdk_replica_apply_lead_seconds`, how far ahead the leader stamps the [commands](../concepts/commands.md), NaN on a replica that does not lead; `mfdk_replica_apply_lead_cap_seconds`, the most it rises to, on every engine; `mfdk_replica_apply_lead_raised_total{peer}`, how often the slack an engine reported raised it, counted by the leader; `mfdk_command_build_lead_seconds`, what a command that prepares a warm part gets on top, the slowest engine's p99.99 build time |
| store | `mfdk_store_bytes` against `mfdk_store_bound_bytes`, a replica's [store](../concepts/replication.md) and the bound past which it refuses a write; a singleton's journal has no bound, so it exports neither |
| timing | `mfdk_replica_raise_refused_total{field="margin_ceiling"}`, raises entered only up to the raise allowance or a [compute, hold or guard check](../concepts/runtime.md#compute-and-guard-checks), and `mfdk_replica_raise_capped`, 1 while the requirement is past one of them, of a singleton from then on until it restarts, in every profile, `mfdk_output_write_ahead_seconds`, X in force, and `mfdk_replica_start_held{reason="ring_short"}`, 1 while an output's ring bound holds the start ([scheduler](../concepts/scheduler.md#writing-ahead)) |
| commit window | `mfdk_output_commit_lateness_seconds`, per committed tick the margin of its commit above `M + K - X - tau`, the earliest commit with the margin M in force and the write-ahead X, less one tick period, on one ladder of 16 bounds from -0.4 to 4.8 tick periods, fixed in seconds at the lane's start, -8 to 96 ms at 50p; the edge moves with the timing in force; `mfdk_output_commit_lateness_min_seconds`, the least commit lateness, commit instant less T(i+1), over the last completed 60 s window of tick time, the measured E, NaN until one completes and again from a change of the timing in force |
| input commit window | `mfdk_input_commit_lateness_min_seconds`, the least lateness of an input over the last completed 60 s window of its indices' ends, how late each became readable after its end as the arrival observer first sees it, below 0 for a writer ahead of the clock, NaN until a window completes; with `metrics.inputLatenessHistogram: true` configured, `mfdk_input_commit_lateness_seconds`, the same lateness on one ladder of 16 bounds from -64 to 128 ms. An input on another writer's flow so shows that writer's commit window ([probe](../../examples/probe)) |
| clock | the kernel's TAI offset `mfdk_clock_kernel_tai_offset_seconds`, steps `mfdk_clock_steps_total`, `mfdk_clock_tai_seconds`, the clock as the scrape read it, and for a replica whether its clock is verified, `mfdk_clock_verified`, and its guard, `mfdk_clock_guard_seconds` |
| upstream clock | `mfdk_input_upstream_offset_seconds{input}`, the process's clock less the median clock of the engines that write the input's flow. No process exports it: a [recording rule](#dashboards-and-alerts) compares each one's `mfdk_clock_tai_seconds` with the time of its scrape. It needs one Prometheus that scrapes both instances and loads the rules. It takes the least of 5 min, as a slow scrape only adds: a clock set back shows at the next scrapes, one set forward after 5 min. It is off by up to 3 ms, as Prometheus keeps a scrape's time in whole ms and moves it by up to 2 ms onto its schedule, and by more where every scrape in the 5 min was slow: it finds a clock off by more than the guard, not one within it. On one node both read the same clock. The flow is found by its id alone: where two instances write flows of one id, in two namespaces for example, the median is over the engines of both. An input whose flow no scraped MFDK engine writes has no such series |
| telemetry | log records suppressed or dropped, `mfdk_audit_records_dropped_total`, lane reports and telemetry values dropped `mfdk_telemetry_dropped_total`, the function's records dropped; `mfdk_status_snapshot_age_seconds`, the age of the `/status` page at the scrape, NaN before the first page |
| sign-in | `mfdk_auth_mode`; `mfdk_auth_requests_total` by method (`token` the static token, `bearer` another bearer token, `session` a browser session) and outcome, `ok` or `refused`: a request without a credential counts nowhere, a bearer that is no JWT counts under `token` where a static token is configured, and an open view stream is checked again every second and at each command, each check counting; `mfdk_auth_provider_up`, 1 while the issuer answered the last request to it without a server error, NaN before the first; `mfdk_auth_jwks_refresh_total` by outcome; `mfdk_auth_grace_requests_total`, the session checks admitted only by the [grace](http-api.md#browser-sign-in) |
| commands | of the function's commands, counted by the replica that received each, so the sum over the replicas counts none twice; one whose client went away before it committed can count nowhere: `mfdk_command_total{command,outcome}`, how it ended: `applied`; `unchanged`, applied without a change; `failed`, refused or faulted by the function (one a later fault voids after it applied stays `applied`); `duplicate`, a resend; `rejected_auth`, no identity or role; `rejected_invalid`, refused before it was taken for any other reason; `late`, too late for what it asked; `not_applied`, cancelled, superseded, or answered so because it was not taken or not committed in time, also where it commits after that answer; and `mfdk_command_latency_seconds{stage}`, for those that asked to apply at once: `submit_to_commit`, from its receipt until this replica sees it committed; `commit_to_apply`, from there until its apply point; `apply_to_observed`, from the later of both until this replica committed the first tick from the apply point on, 0 for a tick written ahead of the clock; and `end_to_end`, the sum of the three. A command whose tick this replica withheld shows on another replica and has neither of the last two, nor has one it settled no tick for within the time a request waits for its answer. Not in it: the way from and to the client, and the merge of a replicated output. `mfdk_command_origin_total{origin}` counts what a replica took to the leader, and also cancels and the writes of NMOS, which have no outcome here. Of the log, so alike on every replica and not to be summed, each since the replica's start, not again for what a restart replays: `mfdk_command_voided_total{reason}`, admitted commands voided; `mfdk_command_restamps_total`, decisions that moved a late command to a later apply point; `mfdk_command_late_seconds`, how long after the instant it asked for a late command applied. `mfdk_command_pending`, admitted and not applied yet; `mfdk_command_enabled_digests{command}`, 1 while this build's version of the command is admitted, 0 while it is answered `command_unavailable` ([commands](../concepts/commands.md)) |
| view streams | `mfdk_ui_connections`, the open [view streams](http-api.md#the-view-stream) of the command API; `mfdk_ui_resumes_total`, those resumed from the cursor their client held; `mfdk_ui_stream_resets_total` by cause: `ring`, a snapshot because the replica no longer held the client's cursor, and `send`, a stream dropped because its client took longer than 5 s to take a message |
| NMOS | with IS-04 on: `mfdk_nmos_registered`, 1 while this process keeps the [Node registered](../concepts/nmos.md), as the registry in use answered its last request, and 0 on a replica that is not the registrar; `mfdk_nmos_heartbeat_age_seconds`, since a registry last accepted its heartbeat, NaN before the first; `mfdk_nmos_registrations_total` by outcome, the resources posted that the registry accepted, `ok`, or did not, `failed`. With IS-05 on too: `mfdk_nmos_activations_total{kind,outcome}`, the activations a PATCH asked this replica for and the [command path](../concepts/commands.md) was given, `immediate`, `absolute` or `relative`: `ok`, applied or scheduled, or `failed`, refused or not known to be applied; one the Connection API refuses before that counts nowhere; and per port, as `sender.<output>` or `receiver.<input>`, `mfdk_nmos_activation_late_seconds{port}`, how long after the instant it asked for the last scheduled activation applied, alike on every replica, 0 for one in time and NaN before the first. With IS-12 on also `mfdk_nmos_monitor_status` of each port, named alike, by `port` and `domain`: what this process's [status monitor](../concepts/nmos.md#status-monitors) reports, in a set the merged status of its engines, 0 inactive or not used, 1 healthy, 2 partially healthy, 3 unhealthy. The domains are `overall`, `link`, `external_synchronization`, and `connection` and `stream` of a receiver or `transmission` and `essence` of a sender |
| secrets | `mfdk_secret_loaded_timestamp_seconds{secret}`, when the values in use were read; `mfdk_secret_reload_failures_total{secret}` |
| peer TLS | `mfdk_tls_cert_expiry_timestamp_seconds{cert="peer_ca"}`, when the CA certificate the voter issues from expires; `{cert="peer_leaf"}`, when its leaf expires; `mfdk_peer_leaf_reissue_failures_total` |
| peer connections | `mfdk_contact_send_jitter_seconds`, the p99.99 of how late the voter started its reports over the last 300 s, NaN until 10,000 samples, `+Inf` past 12.8 ms; and per peer slot `peer`, on engines and the witness, `mfdk_peer_contact_age_seconds`, since its last report arrived directly; `mfdk_peer_rtt_seconds`, the p99.99 round trip of the reports to it, NaN until 10,000 samples, `+Inf` past 12.8 ms; `mfdk_clock_offset_seconds`, its clock less the voter's, off by up to half the least round trip of the last 128; `mfdk_clock_peer_verified`, 1 while its clock lies [within the guard](../concepts/verification.md#two-voters-apart) of the voter's, that delay counted, else 0; the last three are NaN while it is out of contact. Per peer slot, an engine's `mfdk_peer_report_bytes_total`, the contact reports it sent, before TLS, and `mfdk_peer_report_timeouts_total`, those that did not drain within the contact window, each of which drops the connection; `mfdk_peer_tls_failures_total{peer,reason}`, the handshakes that failed: `certificate`, one either side refused; `identity`, a peer that may not speak as the slot it names; `timeout`, not finished within 5 s; `io`, anything else, such as a connection closed early. An accepted connection that fails has proved no slot and counts as `peer="unknown"`, as does a dialed node whose slot is not known yet. An address that takes no connection is no failed handshake |
| witness | `mfdk_witness_log_bytes` against `mfdk_witness_log_cap_bytes`, `mfdk_witness_late`, and of the groups above build, process, heartbeat, replica, clock, telemetry and peer TLS; its send jitter, and the contact age, round trip and clock offset of each engine; `mfdk_replica_roll_departed` |

`mfdk_build_info` carries the MFDK version, the function's compute
version, the compatibility key, and of the libmxl the process mapped, as
`/proc/self/maps` names it, its sha256 and the key of the domain runtime
it came from (`share/mfdk/domain-runtime-key` beside its `lib`). One
that cannot be read is empty and logged as `build_info.incomplete`.

`mfdk_lifecycle_state` is 1 for one state at a time:

```mermaid
stateDiagram-v2
    [*] --> starting
    starting --> held: a followed input holds the start
    held --> starting: the lane builds
    held --> draining: signal
    starting --> producing: ready
    starting --> clock_unverified: a replica's clock not verified
    starting --> fence_held: withdrawn
    clock_unverified --> producing
    fence_held --> producing
    starting --> applying: the log applied is behind the newest commit known
    applying --> producing
    applying --> starting: the log caught up, not ready yet
    applying --> clock_unverified
    applying --> fence_held
    applying --> draining: signal
    producing --> starting: not ready
    producing --> clock_unverified
    producing --> fence_held
    starting --> restart_wait: slot 0 on an empty store, marker present, ballot held or group epoch heard
    restart_wait --> starting: added, still starting
    restart_wait --> producing: added and ready
    restart_wait --> fence_held: added but withdrawn
    restart_wait --> clock_unverified: added with an unverified clock
    restart_wait --> draining: signal
    producing --> draining: signal
    starting --> draining: signal
```

`producing` is a ready process: a replica that withholds only for its
[compatibility key](../concepts/commit-and-withhold.md#ready-while-withholding)
is in it too.

The witness's is `starting` until it is ready, then `producing`, and
`draining` from the signal on.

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
of another kind, a log record of an undeclared event and a value of an
undeclared telemetry topic are dropped and counted in `mfdk_function_records_dropped_total`; the first is
logged as `function.records_dropped`. A tick a class-3 replica replays
while it joins drops its writes and records without counting them.

## Logs

| Symptom | Check first |
|---|---|
| Process exited with an error | `exit.failed` gives `code` and `reason`. See [Exit codes](../concepts/runtime.md#exit-codes). |
| Ready engine is idle | Check `startHold` in [`/status`](../concepts/runtime.md#the-lane). |
| Output missing | Check `replica.withhold_branch` for changes in the [withhold decision](../concepts/commit-and-withhold.md) and `output.write_failed` for write errors. |
| Output runs but is black or silent | `mfdk_input_state`, not the state in `/status`, which stays `live` while the engine's own reads fail. `filled`, `lost` and `waiting` are the [fill](../concepts/mxl-io.md#input-state-and-source) of an input that is not read, `refused` has its reason in the event `input.refused`, `disabled` is a receiver switched off, `unconfigured` an input without an entry in `mfdk.io`, `late` one whose writer had not reached the tick. With every input `live`, look at the function's parameters and commands. On a singleton look first at the output's `member` in `/status`: `withheld` may be [a halt](../concepts/faults.md#what-ends-a-halt) |
| Output paused briefly, or for a second or more, then content started anew | Look for `replica.memory_reset`: every engine missed an input read, or its `process` returned `Suspect` or [panicked](../concepts/faults.md), or the only engine with a signal state was lost. Find why the inputs, the device or the code fail; repeated once a minute, they fail all the time. |
| A command was accepted and nothing changed | Read its [record](http-api.md#records), `GET /api/v1/commands/<id>`: `scheduled` has not applied yet, `unchanged` left the state as it was, `failed`, `cancelled`, `expired` and `voided` did not take effect. |
| Replica cannot join | Check `replica.replay_fault` and [join requirements](../concepts/joins.md). |
| Processing halted after restart | Check `fault.record` and [recovery](../concepts/faults.md#the-fault-record). |

Each record is one JSON object on a line of stdout:

| field | value |
|---|---|
| `ts` | RFC 3339 in UTC with nanoseconds |
| `level` | `info`, `warn` or `error` |
| `event` | the event's id |
| `msg` | one line for a reader |
| `kind` | `event` |
| `function`, `namespace`, `pod` | the process's context, from the function and `MFDK_NAMESPACE` and `MFDK_POD_NAME` |

and the event's own fields, which never replace the fields above. The
witness's context is `role` `witness`, `namespace` and `pod`. Each
event id is limited to bursts of 10 records, refilled at one a second;
a record over the limit is counted in `mfdk_log_records_suppressed_total`
and not written. A line stdout refuses is counted in
`mfdk_log_records_dropped_total{thread_class="control"}`.

The MXL library writes its own log to the same stdout as plain text,
not JSON: an MXL call that fails, such as creating a flow writer on a
path a file takes, logs a line there besides the event MFDK logs for
it. `MXL_LOG_LEVEL` sets which of its lines the library writes; the
runtime leaves it as the environment gives it.

| event | level | when |
|---|---|---|
| `ops.listening` | info | the ops listener is bound |
| `rt.setup`, `rt.degraded` | info, warn | a set-up report, `rt.degraded` when a step degraded |
| `readiness` | info | readiness changed |
| `signal` | info | a signal starts the drain |
| `exit`, `exit.failed` | info, error | the process ends with a message; `code` and `reason` |
| `replica.roll_passed`, `replica.roll_refused` | info, error | the roll gate lets the upgrade roll, or refuses it; `code` |
| `input.margin` | info | a singleton raised its margin as an audio input opened a flow without a lateness tag; `input`, `margin_ns`. A raise by the flow's commit, as for a flow created again, is not logged; with NMOS on, the write lateness in the output's Flow on the Node API rises in every case |
| `input.unopened` | warn | an input's flow was not opened |
| `input.refused` | warn | the input does not take its committed flow, or a followed input's flow is refused while it holds the lane unbuilt, once per flow; or its committed history became short of its reader's need, reason `history_short` with `history_ns` and `need_ns`; `input` and `reason` |
| `output.write_failed` | warn | the first failed write of a run |
| `tick.gap` | warn | ticks not computed |
| `clock.stepped` | warn | the clock stepped |
| `clock.verdict` | warn | a [clock verdict](../concepts/verification.md#clock-verdicts) the leader entered committed: `voter`, whether it is judged `out` or cleared, its offset from the median, `offset_ns`, and the bound it was judged by, `bound_ns`, both null for a voter not measured |
| `verifier.behind`, `verifier.unopened` | warn | committed ticks not hashed; a member flow that does not read back, `flow` |
| `arrivals.failed` | warn | the arrival observer's domain did not open |
| `output.built` | info | `tick` is the recorded start tick and `first` the start selected at build or handoff. The start is chosen again once the lane is set up, so it can be later than `first`; a takeover or a later handoff can move it too. |
| `output.build_failed` | warn | such a lane's build was refused for the definitions its followed inputs give, and runs again: `tick`, the start tick it was built for, and `error` |
| `output.taken_over` | warn | another writer already committed output data at or past the proposed start; a takeover that need not move the start logs nothing. `tick` is the proposed start and `first` the start selected at takeover. A later handoff can move it no earlier than `first`. |
| `rt.records_dropped` | warn | the tick thread's ring was full |
| `function.records_dropped` | warn | once, the first metric write, telemetry value or log record of the function that names nothing it declared |
| `ops.accept_failed` | warn | the ops listener could not accept a connection; it retries after 100 ms |
| `build_info.incomplete` | warn | the libmxl hash or the domain runtime key could not be read |
| `replica.withdrawal` | info | the replica withdrew or resumed |
| `replica.withhold_branch` | info | the branch of the withhold step that decided an output's tick differs from the one last logged for it, `committed` and `through` counting as one: `departed`, `named` (committed through on its silence), `diverged`, `shadow`, `outdated` (read before a snapshot was installed), `unproven` (clock unverified, tick halted, result suspect, or held before an earlier tick was found bad), `late` (past its commit bound), `committed`, `through` (on evidence), `evidence` (withheld on evidence), `expired` (no evidence by the hold end), `reset` (before the tick a reset of the signal state counts from) or `mismatch` (key or version); `output`, `branch` and `tick`, the first tick so decided |
| `replica.joined` | info | a class-3 replica joined from a replayed state |
| `replica.join_wait` | warn | a class-3 join has no seed or retries a failure. Logged once per change of `cause` (no seed or failure kind) |
| `replica.replay_too_slow` | warn | a class-3 join's `replay_too_slow` flag changed; `too_slow` |
| `replica.replay_fault` | warn | a fault a class-3 join's replay caught failed the attempt; `stage` (`reduce`, `derive` or `process`), `tick` |
| `replica.core_refused` | error | a class-3 replica's donated core was refused for good |
| `replica.committed_late` | warn | ticks committed after the lane withheld them; `ticks` |
| `replica.restart_wait` | warn | slot 0 waits for the set to add it or restart empty to form a new group |
| `replica.marker_unread` | warn | an engine other than an initialising slot 0 could not read the bootstrap marker at its start, or a `Restart` it leads, or slot 0's first timing entry, did not form because the marker gives no starting timing or its create failed, with the reason; the marker is read again 2 s after each read, which ends at the 10 s request timeout where the API does not answer, so up to 12 s apart |
| `replica.rejoin` | warn | the replica exits 75 to rejoin, and the [preflight](../concepts/rt-setup.md#preflight) starts an engine again without a container restart, up to 10 times in 10 min. The record's `cause` is `stalled`, or `group`, `vote` or `marker` where slot 0 rejoins at its first start; any other rejoin gives the reason as a sentence, which starts with `rule 4:`, `rule 5:`, `rule 6:` or `diverged:`. The restart record counts these as `form` (rule 4), `fresh` (rule 5), `leave` (rule 6) and `diverged` (a resync). Slot 0 at first start keeps its store and counts `group` (group epoch), `vote` (ballot) or `marker` (another start created the marker). `stalled` is an engine past its [catch-up budget](../concepts/scheduler.md#a-ticks-instants), which keeps its store too. The next start exports the counts as `mfdk_replica_rejoins_total{cause}` |
| `replica.change_failed` | warn | a change of the log's configuration failed: `step` is `add_learner`, `change_membership` or `initialize`, with the reason in the message. A leader asks again every 100 ms, so the same reason of a step is logged once until the step succeeds |
| `replica.entry_refused` | error | an entry larger than the log takes was not written; `bytes` and `max` |
| `replica.rebuilt` | warn | a diverged replica with no engine committing beside it took its own state as the set's: withdrawn from tick 0 and a naming candidate again. A replica whose command timeline a decision contradicted is not rebuilt before it recomputed it (`replica.recomputed`) |
| `replica.memory_reset` | warn | every engine this class-3 replica hears missed an input read, returned `Suspect` or panicked in `process`, or [none had a state for 1 s](../concepts/commit-and-withhold.md#no-engine-with-a-memory), so it runs from the initial signal state from `tick` on and withholds until then. The output pauses for about the margin M, the compute time and `w + 2g`: 80 ms at 50 ticks a second and 48 ms in the median at 1 ms ticks in the simulator, with M 10, w 6 and g 6 ms. A panic on a command also waits for the [verdict](../concepts/faults.md#the-leaders-verdict). Where no engine had a state the output was silent for that second before it too: 1.1 to 1.6 s in the median there. Limiters, delays and held pictures start empty; commands keep their effect. At most once in 60 s per replica: with the cause still there in between, it goes on with the state it has, which holds what those ticks left ([a reset of the memory](../concepts/commit-and-withhold.md#a-reset-of-the-memory)) |
| `replica.recomputed` | warn | a decision contradicted what the replica had applied while no donor commits, and it computed its commands again from the snapshot, up to log index `snapshot`, and the log its store holds. `recomputed` false: that snapshot was taken past the apply point of a command decided after it, so the replica stays diverged until it takes a peer's state ([replication](../concepts/replication.md#restart-empty)) |
| `replica.diverged` | warn | a replica diverged and withholds every tick from `tick` on until a resync or a rebuild in place, logged at that first tick; `unit` and `log_index` name the committed verdict that diverged it, null for another cause; `fault_stage` (`reduce`, `derive` or `process`) and `fault_at`, the start of the faulted tick in TAI ns, name the fault the engine is halted on or retries past, null without one |
| `replica.journal_replayed` | info | a singleton started on its journal; `entries` replayed above the snapshot, `snapshot` the index the snapshot covers or null |
| `replica.restamped` | warn | a leader stamps a `Restart` no voter held by its start tick again; `restamps` counts them, `lead_ns` is the lead it stamps with |
| `replica.not_leading` | info | a replica answered the `commands` commands handed to it as leader `not_applied`; `cause` is the first that holds: `not_leader`, `no_quorum` (no quorum acknowledges it, or it hands over its lead), `no_timing` (its log holds no timing entry) or `no_entry_of_term` (no entry of its own term committed) |
| `replica.build_restamped` | warn | the leader restamped the building flow, learned late by every engine; `input`, `restamps` counts them, `lead_ns` is the lead it stamps with |
| `replica.start_moved` | warn | the replica diverges if the record is voided, changes definitions, moves after the lane starts or leaves too little build lead. A tick below the takeover limit also causes divergence even with enough lead. `at` is the original apply point and `moved_to` the revised one, null on void. |
| `replica.restarted_empty` | error | this replica formed a group in place by restart empty; `epoch` and `cause` |
| `replica.start_held` | warn | the start or the readiness is held, by `reason`: `ring_short`, an output's ring bound is below the write-ahead, so nothing is written; `voters_pending`, the set's log gave no timing 10 s into the start, `heard` the slots of the voters it hears, itself included unless its store is empty beside a slot that holds the set's log, and `needed` a majority, again each minute; `start_bound`, the engine fails the [guard check](../concepts/runtime.md#compute-and-guard-checks) and commits on unready, `check`, `required_ns` and `limit_ns` |
| `replica.no_majority_hash` | error | a unit without a strict majority hash |
| `replica.shadow_unrecorded` | warn | units withheld in shadow not recorded, the ring to the decider full; `units` |
| `fault.record`, `fault.record_not_cleared` | warn | the fault record at start; a record not cleared |
| `fault.command_dropped` | warn | a singleton's restart dropped a command: the process died in a call that ran on it before its apply point was [on disk](../concepts/reducer.md#a-singletons-journal). It has no record, and its client got no answer that accepted it; `id` and `name` |
| `fault.unattributed` | error | a majority halted at a tick that applied no command; `tick` is its start in TAI ns, as in the message of `fault.record` |
| `fault.reversal` | warn | commands voided after their ticks were on air |
| `departure.class`, `departure.step`, `departure.api` | info, info, warn | a replica's departure |
| `remedy.deleted`, `remedy.api` | info, warn | the leader's remedy at 2 + W |
| `replica.target_unread` | warn | the leader could not read the revision a roll moves the set to, as the error changes |
| `contact.thread_ended` | error | a contact exchange thread ended; the process aborts |
| `replica.accept_failed` | warn | the log listener could not accept a peer's connection; it retries after 100 ms |
| `replica.peer_ca_unread` | warn | the peer CA directory failed to read, so the last CA read stays; once as it starts failing; `dir` and `error` |
| `replica.peer_leaf_unissued` | warn | the peer leaf failed to issue, so the current leaf stays; once as it starts failing; `slot` and `error` |
| `function.secret_unread` | warn | a key of a declared secret failed to read, so the last value read stays; once as it starts failing; `secret`, `key` and `error`, never a value |
| `c_abi.refused` | error | a C ABI call refused the declaration, or a domain the call does not run, or the function's `constant` returned another status than `MFDK_OK`; `call` and `reason` |
| `extension_hook.drain_failed` | error | an extension's drain did not start, panicked or ran past the drain budget; `extension` and `reason` |
| `extension_hook.stop_failed` | error | an extension's stop panicked or ran past its deadline; `extension` and `reason` |
| `command_api.accept_failed` | warn | the command API could not accept a connection; it retries after 100 ms |
| `command_api.full` | warn | the command API refused a connection or a view stream because it serves its most; at most once per 10 s for each; `limit`, `connections` or `streams`, and `max` |
| `audit` | info | a request to the command API, a connection PATCH that wrote or a write applied over IS-12, its principal and outcome; `kind` is `audit` and no rate limit applies |
| `auth.issuer_failed` | warn | the issuer's keys could not be fetched; the keys held verify for 1 h after the last good answer; once as it starts failing; `error` |
| `auth.no_keys` | error | the issuer gave no good answer with its keys within 1 h, or none yet, so every token of it is refused; once as it starts; `error` |
| `auth.issuer_recovered` | info | the issuer's keys are fetched again after either |
| `auth.off` | warn | sign-in is off: every request to the command API is the admin's |
| `auth.session_keys_failed` | warn | the session keys could not be read again; the keys held stay |
| `auth.refused` | info | a command request refused for its identity or role; `method`, `target` and `status` |
| `nmos.domain_unread` | warn | the MXL domain's `domain_def.json` cannot be read or gives no id, which the Connection API names: the process is not ready until it does |
| `nmos.unregistered` | warn | Discovery found no compatible registry and retries while the Node API runs, or `MFDK_NMOS_INSTANCE` is missing and the Node API is off |
| `nmos.registered` | info | the registrar registered resources anew; `registry` |
| `nmos.registry_failed` | warn | a registry did not answer or refused a resource; `registry` |
| `nmos.write_refused` | info | a connection PATCH or a change asked for over IS-12 was refused; `object`, the port or the role path, `status`, and `count`, the refusals since the last such record; over IS-12 also `property` and `code` |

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

## Dashboards and alerts

For an unready pod, [check logs, exits and the roll gate](../concepts/runtime.md#an-unready-pod).

The chart's ServiceMonitor gives every series the target labels
`function`, `release` and `component`, `engine` or `witness`. No series
of the schema has a label of these names or of one Prometheus sets
itself, so the scrape renames none.

| file | content |
|---|---|
| `dashboards/mfdk-function.json` | a Grafana dashboard of one release: lifecycle, ticks, deadline misses, member state, withheld ticks, replica role and indices, input lateness, clock, CPU, dropped records, the witness's log, credential checks, view streams, commands, peer connections, a replica's store, the NMOS registration, ring memory, NMOS activations, the fence lag, peer round trips and clock offsets, verdicts and mismatches, the apply lead, tick load and late wakes, input ticks not used |
| `alerts/mfdk.rules.yaml` | Prometheus rules: the recording rules of `mfdk_input_upstream_offset_seconds`, and the alerts, each by `namespace` and `release` with a `severity` |
| `alerts/mfdk.rules.test.yaml` | `promtool test rules` cases: each alert fires on its fault and on that release only, not before its `for` runs out, and not once the fault clears; the recorded offset is that of the clocks |

A function's chart carries the dashboard and the rules in `files/`.
`monitoring.dashboard.enabled` renders the dashboard in a ConfigMap and
`monitoring.prometheusRule.enabled` the rules in a PrometheusRule
([Chart](chart.md)). Enable each on one release only: the dashboard
selects a release by its variables and the rules cover the series of
every release, so a second copy duplicates the rules and the dashboard's
uid. Where Prometheus enforces a namespace label on rules, they cover
only the namespace of their PrometheusRule, and an upstream in another
namespace has no recorded offset.

No action below needs a pod deleted unless it says so. Deleting one can
stop the output: in a set, do it only while
[every other voter is ready](../concepts/runtime.md#an-unready-pod); a
singleton's output stops until its new pod runs, and it loses its commands
unless its profile is `persistent`. A changed chart value or container
limit replaces the pods too: a set rolls engine by engine, a singleton's
output stops as above.

| alert | severity | fires when, and what to do |
|---|---|---|
| `MfdkDown` | critical | a scrape target of the release is down for 2 min. What to do: [an unready pod](../concepts/runtime.md#an-unready-pod), [a lost node](../concepts/runtime.md#a-lost-node), or, where the container runs on without a restart, [an engine that hangs in its start](../concepts/limits.md#operation) |
| `MfdkNotReady` | warning | a pod of the release is not Ready for 5 min; reads kube-state-metrics. What to do: [an unready pod](../concepts/runtime.md#an-unready-pod), [a lost node](../concepts/runtime.md#a-lost-node) |
| `MfdkForeignWriter` | critical | a container of the release last exited 73, a second writer of its member flow, and restarted in the last 15 min; reads kube-state-metrics. Find the second process that writes the flow its termination message names, and stop it |
| `MfdkDeadlineMisses` | warning | more than 1 tick in 1000 missed its deadline over 5 min. `mfdk_tick_load_ratio` near 1: the compute takes too long for the tick on that node. `mfdk_tick_wake_late_ratio` high: the thread gets its CPU late, see `MfdkCpuThrottled` and `MfdkRtDegraded`, and take other load off the node |
| `MfdkOutputWithholding` | warning | an output is withheld for 1 min. `replica.withhold_branch` in the [log](#logs) names the rule that withholds it. Expected while a roll moves the set to another compatibility key. A singleton logs no such rule: with `mfdk_tick_overrun_withheld_total` rising its compute takes too long; else its function [halted](../concepts/faults.md#what-ends-a-halt) or returns `Suspect`. Where no engine of a set writes, see [the output stops](../concepts/limits.md#the-output-stops-or-pauses) |
| `MfdkReplicaWithholdsAlone` | warning | a replica withheld or fenced an output for 1 min, its clock verified, while a producing replica of the release commits it; names the pod. Silent while a StatefulSet of the release rolls, since a roll to another compatibility key makes the old key's replicas withhold; the roll is read from kube-state-metrics. The other replica keeps the output going, so there is time: `replica.withhold_branch` in the pod's [log](#logs) names the rule. `diverged`: see `MfdkReplicaDiverged`. `unproven` with `mfdk_replica_withheld_ticks_total{reason="halted"}` rising: [an engine that faults alone](../concepts/faults.md#an-engine-that-faults-alone). `late`, `evidence` or `expired`: compare its `mfdk_peer_rtt_seconds` and `mfdk_tick_load_ratio` with the other engines', and look at its node |
| `MfdkReplicaDiverged` | critical | a replica diverged in the last 5 min. Once: do nothing, the engine joins again by itself. Again and again on every engine in turn: the function is [not deterministic](../guides/first-function.md#2-change-the-computation). Again and again on one engine: where `replica.diverged` in its [log](#logs) has a `fault_stage`, [the function's own code faults](../concepts/faults.md#an-engine-that-faults-alone) there; else look at its node. One engine that stays diverged, `replica.diverged` true in its `/status` and `mfdk_replica_diverged` 1 in its `/metrics`: another voter is down or not ready, the witness included, and the engine's resync [waits for it](../concepts/replication.md#an-engine-that-diverged). During an update to another compatibility key, a new engine that stays so with `replica.join_wait`, `cause` `NoCore`, in its log while every other voter is ready cannot join: [go back](chart.md#after-a-refused-or-stuck-upgrade). Otherwise bring that voter back, one halted on a fault of its own as in [what ends a halt](../concepts/faults.md#what-ends-a-halt), then the engine joins again by itself. Delete the diverged engine's pod only while [every other voter is ready](../concepts/runtime.md#an-unready-pod), or the output can stop. Every engine: see [the output stops](../concepts/limits.md#the-output-stops-or-pauses) |
| `MfdkReplicaRejoining` | warning | a pod rejoined by exit 75 more than twice in 30 min, every cause together. The pod's restart count does not show them: an engine is [started again in its container](../concepts/rt-setup.md#preflight). `mfdk_replica_rejoins_total{cause}` tells them apart: `diverged`, see `MfdkReplicaDiverged`; `stalled`, a [stall of the host](../concepts/limits.md#operation), or the function's own compute takes too long, `mfdk_tick_load_ratio` near 1; any other, [the restart rules](../concepts/replication.md#restart-empty). If only one pod does, look for a slow or overloaded node |
| `MfdkRollRefused` | warning | a roll gate Job of the release failed, kept for 15 min after it went; reads kube-state-metrics. [What to do](chart.md#after-a-refused-or-stuck-upgrade) |
| `MfdkSetDegraded` | critical | for 1 min no majority of an instance's engines commits an output, so also with one of two engines lost while the other and the witness keep the output going, counted against its StatefulSet's replicas less the slot a roll's departure took out, which is spared until its replacement is in and for 5 min at most, the engines that withhold because their compatibility key is not the baseline's, and those whose lane is still `pending`. An output every reporting engine has `pending` or `disabled` does not count, nor does a singleton. Also, without `output`, once the witness of a started set is the only one that reports for 1 min; a set without a witness then has no series left. Reads kube-state-metrics. What to do: [an unready pod](../concepts/runtime.md#an-unready-pod), [a lost node](../concepts/runtime.md#a-lost-node) |
| `MfdkSetDegraded` | warning | an engine is missing from the same count for 5 min, a `pending` one too, also where no majority commits. What to do: as above |
| `MfdkRollStuck` | warning | a StatefulSet of the release has pods short of its update revision for 15 min; reads kube-state-metrics. [What to do](chart.md#after-a-refused-or-stuck-upgrade) |
| `MfdkDepartureGateTimeout` | warning | a scrape in the last 10 min read that a pod's wait at the departure gate ran out. The replica counts it as the wait ends and leaves once its departure applies, at most 66 s later, so a scrape can miss it; its log has `departure.step` with `departure_gate_timeout` either way. It left without its turn, so [the gate](../concepts/departures.md#the-gate) no longer kept two voters from being away at once: before the next update or drain, have every voter ready |
| `MfdkProcessFaultUnattributed` | critical | the unattributed-fault alarm is raised: the function's own code failed on most engines at one tick to which no command applied. It stays raised until the engine that raised it restarts. Give the function's authors the tick in `fault.unattributed`, and from the engines' logs any panic message before it and, after a crash, `fault.record`. A command that applies at a later tick [can end the halt](../concepts/faults.md#what-ends-a-halt); where every engine halted, the output stays off until then. Restarting the containers does not help after a crash: each engine halts on its fault record again |
| `MfdkClockUnverified` | warning | a replica's or the witness's clock is unverified for 1 min: off by more than the guard, or the voter is cut off from the others or [too far away](../concepts/witness.md#how-far-away-it-may-be) to tell. Its ticks are withheld. Find the clock or the delay as for [two voters apart](../concepts/verification.md#two-voters-apart), and stop no other voter meanwhile |
| `MfdkClockOffsetHigh` | warning | a voter measures a peer's clock more than half the guard g from its own for 2 min. Nothing is withheld yet: find and mend that clock as for [two voters apart](../concepts/verification.md#two-voters-apart) |
| `MfdkClockSpareLost` | warning | voters do not verify each other's clocks for 1 min, so that at most one of the set's voters would stay verified without any one of those it verifies: at three voters, a witness counted, one pair apart is enough. The output goes on, and the next voter that stops can end it. [What to do](../concepts/verification.md#two-voters-apart) |
| `MfdkFenceHeld` | warning | a replica's fence lags by more than twice the apply lead cap for 1 min: the echoes of a majority do not reach it. The replica withholds. Look for a voter that is down, for `mfdk_peer_contact_age_seconds` that grows and for a high `mfdk_peer_rtt_seconds`, and mend that node or link |
| `MfdkApplyLeadAtCap` | warning | the leader has stamped commands with the largest lead for 30 min, longer than the 21 min late entries a second apart hold it there: `mfdk_replica_apply_lead_raised_total` names the engines whose slack raised it, by `peer`. The output goes on, and commands apply later. Take load off the nodes of those engines |
| `MfdkCommandLatencyHigh` | warning | the p99 of `mfdk_command_latency_seconds{stage="end_to_end"}` over 5 min is above three times the apply lead cap plus `mfdk_command_build_lead_seconds` for 5 min. A singleton has no cap and never fires it. The other values of `stage` say where the time goes: `submit_to_commit`, the way to the leader and into the log, so look at `mfdk_peer_rtt_seconds` and the leader's node; `commit_to_apply`, the lead, see `MfdkApplyLeadAtCap`; `apply_to_observed`, the tick's commit, see `MfdkDeadlineMisses` |
| `MfdkCpuThrottled` | warning | the cgroup throttles a process for 5 min. The container has a CPU limit and reaches it. The chart sets one only with `rt.mode: capabilities` ([Pods](chart.md#pods)), and only `rt.smt: true` in place of `false` raises it, by one CPU; with `true`, the default, the function has to use less CPU. Any other limit comes from outside the chart, such as a namespace's default: raise or remove it |
| `MfdkRtDegraded` | warning | an RT set-up step degraded. The function runs on without that step. The event `rt.degraded` names the step and why; [Steps](../concepts/rt-setup.md#steps) says what each needs |
| `MfdkAuthOff` | warning | the command API's sign-in is off, so every request that reaches it is the admin's. Set `auth.mode` to `oidc` or `token` ([Identity and roles](http-api.md#identity-and-roles)); the upgrade replaces the engines, which interrupts a singleton's output |
| `MfdkTokenRefused` | warning | a client presented a static token the instance does not hold in the last 10 min, such as one read before its Secret was replaced; have the client read the token again |
| `MfdkNmosUnregistered` | warning | with IS-04 on, no replica of the release has been registered with an NMOS registry for 2 min; an instance whose network has no registry fires it too. `nmos.registry_failed` and `nmos.unregistered` in the log name the registry or say that none was found: [finding a registry](../concepts/nmos.md#finding-a-registry), [refused requests](../concepts/nmos.md#refused-requests). The output does not depend on it |
| `MfdkTelemetryDropped` | warning | log records, lane reports or telemetry values were dropped in each 5 min window for 5 min. The output does not depend on them. `mfdk_log_records_dropped_total{thread_class="control"}`: stdout took no line, so look at how the node drains container logs. `thread_class="rt"` or `mfdk_telemetry_dropped_total`: the supervisor emptied its rings too late, so look for load on the node |
| `MfdkRestartWaiting` | critical | slot 0 waited 5 min for a restart empty or to be added. Bring the missing voter's pod back without deleting it: the commands can still be in its store, which goes with the pod. `startHold` in the pod's `/status` lists the voters it hears, `heard`, and once that is gone its `/replicas` does. If the missing voter's node is lost for good, follow [a lost node](../concepts/runtime.md#a-lost-node): the set then restarts empty, without its commands |
| `MfdkRestartedEmpty` | critical | a restart empty formed the group in the last hour, its cause `majority_lost`: a majority of its voters lost their stores at once. Send the commands again, and make the changes made over IS-05 and IS-12 again |
| `MfdkRestartedEmpty` | warning | the same, its cause `all_restarted`: every slot's pod started on an empty store. Send the commands again, and make the changes made over IS-05 and IS-12 again |
| `MfdkInputRefused` | warning | an input is refused for 1 min: `mfdk_input_state{state="refused"}`, its flow refused or its readable history short of its reader's need. The set reads the input's fill, and the other inputs go on. `input.refused` in the log gives the `reason`: for `history_short`, [the history an input needs](../concepts/runtime.md#exit-codes); for any other, mend the flow at its writer or name another, in `mfdk.io` or, once the input was connected over IS-05, [there](../concepts/nmos.md#connection-api). After `shape_change_breaking` only a new installation takes the new format, since an output keeps the one it started with |
| `MfdkInputLost` | warning | an input has not been read for 1 min: `mfdk_input_state{state="filled"}`, the set reads its fill as its flow is absent or not advancing, `state="lost"`, an engine's own reads fail, or `state="waiting"`, an engine has found no flow since its start. Not for a receiver switched off, which is `disabled`, nor while the start is held for its inputs (`inputs_pending`), which `MfdkStartHeld` covers. The function reads the input's [fill](../concepts/mxl-io.md#input-state-and-source) and goes on. Check that the writer of the flow `mfdk_input_info` names runs; with `lost` on one engine only, look at the MXL domain on its node |
| `MfdkMarginCeiling` | warning | for 1 min the margin or contact window an instance requires has been above its raise allowance, or past a [compute, hold or guard check](../concepts/runtime.md#compute-and-guard-checks). A window past one means the round trips between the engines take more than the set can wait for: ticks whose evidence comes later are withheld. With the default allowance of 1 ms it also fires in a set whose output misses no tick, once the round trip and the lateness of a report together take more than about 3 ms ([Engines far apart](../concepts/limits.md#operation)). `mfdk_replica_raise_capped` of a set's leader or of a singleton. In a set it clears once the requirement fits, and is silent while the witness leads; a singleton's stays until it restarts, and returns while the cause lasts. Remove the cause of the lateness, or install anew with a larger `timing.raiseMs`, which interrupts the output and loses the commands ([Lateness past the allowance](../concepts/limits.md#operation)); Engines far apart there gives the window needed, [Margin floor](../concepts/verification.md#margin-floor) the margin an input needs. Past a check a larger `timing.raiseMs` does not help |
| `MfdkStartHeld` | warning | a followed input held the lane unbuilt for 3 min, past the first start's 120 s wait, the lane has been building for 1 min, an output's history has been too short to write ahead for 1 min, a class-3 joiner has been too slow to join for 1 min, or the [guard check](../concepts/runtime.md#compute-and-guard-checks) has kept an engine from ready for 1 min beside others that commit. The label `reason` says which, and `startHold` or `readyHold` in `/status` names the input or the check, but for `ring_short`. `inputs_pending` and `lane_building`: [waiting for inputs](../concepts/runtime.md#waiting-for-inputs-and-first-writes). `replay_too_slow`: [the join](../concepts/joins.md#a-class-3-join) cannot catch up, so take load off that node; on an idle one the function is too slow for its inputs' history, so [lengthen that](../concepts/runtime.md#exit-codes) or make the function faster. `start_bound`: the new version declares a clock guard the set cannot take, so [go back](chart.md#after-a-refused-or-stuck-upgrade). `ring_short`: nothing is written; install anew with a smaller `timing.aheadMs`, at most the `ring_ns` of `replica.start_held` in the log |
| `MfdkInputLate` | warning | for 10 min reads of an input have failed whose flow does not say how late it is written: `mfdk_input_floor_source` with `source="untagged"`, or `configured` where a `floorMs` is too small, and `mfdk_input_ticks_total{decision="failed"}` rising. Each such tick reads the input's fill. Look at `mfdk_input_state` first: with `lost` or `waiting` follow `MfdkInputLost`. With `late` the writer commits past the margin: mend its lateness, or set the input's `floorMs` to the [margin it needs](../concepts/verification.md#margin-floor). An update with it interrupts a singleton and, without the `persistent` profile, loses its commands. It keeps the starting margin and raises it by at most `timing.raiseMs`; more takes a new installation, which interrupts the output and loses the commands and the state |
| `MfdkWitnessLate` | warning | the witness's measured w is above the w in force, kept for 1 min after. The witness stays ready up to [its limits](../concepts/witness.md#how-far-away-it-may-be) and no upgrade is refused for it, but one that rolls an engine can lose single ticks, and seconds of them on a badly loaded node: during a production mend the witness's node first or wait, see [a late witness](chart.md#a-late-witness) |
| `MfdkWitnessLogNearCap` | warning | the witness's log is above 80 % of its cap for 10 min. The witness keeps the log for an engine that is away or has not stored a snapshot yet: bring that engine back. Past the cap the witness drops what an engine out of contact lacks, and that engine [takes a snapshot](../concepts/witness.md#store-bound-log-cap-and-purge) of the other |
| `MfdkStoreNearLimit` | warning | a replica's store is above 80 % of its bound for 5 min; at the bound the replica exits 70 and joins again on an empty store. Its log grows while the engine [puts its snapshot off](../concepts/replication.md#an-engine-that-diverged): it diverged, or holds a command back. See `MfdkReplicaDiverged`, and have every other voter ready before it reaches the bound |
| `MfdkCertExpiring` | warning | the peer CA certificate a voter issues from expires in under 180 days, or a voter's leaf in under 12 h, for 1 h. For `cert="peer_ca"`, [rotate the CA](../concepts/replication.md#rotate-the-peer-ca) before it expires. For `cert="peer_leaf"`, see `MfdkPeerLeafReissueFailing` |
| `MfdkPeerLeafReissueFailing` | warning | a voter's leaf failed to reissue in each 5 min window for 30 min. `replica.peer_leaf_unissued` in its log gives the `error`. It goes on with the leaf it holds until `mfdk_tls_cert_expiry_timestamp_seconds{cert="peer_leaf"}`, after which no peer takes a new connection from it. Mend the CA Secret if the error names it; else replace the pod, only while [every other voter is ready](../concepts/runtime.md#an-unready-pod) |
| `MfdkSecretReloadFailing` | warning | a declared secret failed to reload in each 2 min window for 10 min. The function goes on with the values it holds. `function.secret_unread` names the `secret` and the `key`: put the key back into the Secret before any pod restarts |

A test checks that the rules and the dashboard name only series of the
schema; CI runs `promtool check rules` and `promtool test rules`.
promtool comes with Prometheus, and the `alerts` job takes it from the
release `PROMETHEUS_VERSION` names and checks the download against
the sha256 of its arch's tarball, `PROMETHEUS_SHA256_AMD64` or
`PROMETHEUS_SHA256_ARM64`. So does this, from the checkout's root:

```sh
version=$(yq -r '.jobs.alerts.env.PROMETHEUS_VERSION' .github/workflows/ci.yml)
case $(uname -m) in
  x86_64) arch=amd64 key=PROMETHEUS_SHA256_AMD64 ;;
  aarch64) arch=arm64 key=PROMETHEUS_SHA256_ARM64 ;;
esac
sha=$(yq -r ".jobs.alerts.env.$key" .github/workflows/ci.yml)
name=prometheus-$version.linux-$arch
mkdir -p target
curl -fsSL -o target/prometheus.tgz \
  "https://github.com/prometheus/prometheus/releases/download/v$version/$name.tar.gz"
echo "$sha  target/prometheus.tgz" | sha256sum -c -
tar -xzf target/prometheus.tgz -C target --strip-components=1 "$name/promtool"
(cd alerts && ../target/promtool check rules mfdk.rules.yaml && ../target/promtool test rules mfdk.rules.test.yaml)
```

`sha256sum` prints `target/prometheus.tgz: OK`, `check rules`
`SUCCESS` with the number of rules found and `test rules` `SUCCESS`.

`alerts/mfdk.rules.yaml` is a Prometheus rule file, which Prometheus
loads from a path its configuration lists under `rule_files`.
`dashboards/mfdk-function.json` is a Grafana dashboard whose `datasource`
variable picks the Prometheus data source; Grafana takes it through its
dashboard import.

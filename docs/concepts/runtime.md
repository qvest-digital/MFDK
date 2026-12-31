# The runtime process

`mfdk-runtime` is the process a function runs in. A function's `main`
calls `mfdk::run::<F>()` for a hard-rt domain, whose tick thread the
runtime owns, or `mfdk::run_pull::<F, _>(body)` for a soft-rt pull
domain, whose loop `body` is. Both run golden mode when the first
argument is `--mfdk-golden`. This version runs a component's inputs,
outputs and families as a singleton, or as an engine of a lockstep or
2 + W set with the set's control plane: [Replicas](#replicas). The
durations it names, `M`, `K`, `D`, `C`, `J` and `w`, are those of
[A tick's instants](scheduler.md#a-ticks-instants), and `g` and the
timing values are those of [Timing](verification.md#timing).

For an idle engine, check [held starts](#the-lane) and
[permanent core refusal](joins.md#in-the-runtime). For a fault, see
[corrective commands](faults.md#halting-on-a-fault) and
[rollback restrictions](faults.md#replay-failures-and-rollback).

Below, a [lane](scheduler.md#the-tick-loop) is one clock domain with its
inputs and outputs, a [member flow](mxl-io.md#writing-a-member-flow) one
engine's own copy of an output, and the opener the thread that opens the
input flows, again after a loss.

```text
main thread                         other threads
  --mfdk-describe: print, exit 0
  --mfdk-selfcheck: the image checks, exit 0 or 78
  block SIGTERM, SIGINT, SIGHUP
  start checks             exit 78
  load libmxl              exit 1
  open the ops listener    exit 78
  extensions: configure ... start      exit 75 or 78
  RT process set-up
  rt.strict: a degraded step exit 78
  open the MXL domain      exit 75
  n and 2w: open the store, start the log and the contact exchange
                           exit 78
  collect its stale flows, build the lane: the member flows exist
  prefault the lane, lock memory
  rt.strict: a degraded lock exit 78
  open the inputs, their history mapped
  choose the first tick
                                    opener thread
                                    tick thread: process every tick
                                    or pull thread: body(pull, signal)
  wait for a signal or the lane's end; keep readiness
  SIGTERM: not ready, stop the lane   the thread ends, the opener stops
  extensions: drain                   one drain thread, each extension
                                      in turn
                                      release the writers: the member
                                      flows go
  a replica's SIGTERM: its departure, then stop the lane
  extensions: stop, last first,       exit 78
    once the drains end
  exit 0, or the lane's exit code
```

## Running a function

### Arguments

`<binary> --mfdk-describe` prints the descriptor the binary links, in
its canonical bytes, and exits 0. It reads no environment and loads no
libmxl.

`<binary> --mfdk-selfcheck` runs the checks of the image smoke in the
binary's image and exits 0, or 78 naming the step that failed:
[Images](../reference/images.md#self-check).

### Start checks

Each check refuses the start with exit 78 and names its cause:

| check | refused when |
|---|---|
| `MFDK_DESCRIPTOR_DIGEST` | unset, or not the digest of the linked descriptor, or the linked descriptor does not build |
| `MFDK_CHART_CONTRACT` | unset, or not this binary's MFDK version |
| the lock | not the lock of the linked descriptor, or an extension pin not at the version the binary links |
| `MFDK_MODE` | unset, or not the mode `parameters.json` selects: `1` a singleton, `n` lockstep, `2w` 2 + W |
| `MFDK_ENGINES` | n: not an odd count within the descriptor's `replicas`; 2w: not 2 |
| `MFDK_POD_NAME` | n and 2w: not `<MFDK_STATEFULSET>-<slot>` with the slot below `MFDK_ENGINES`, so the instance gives it no member flows |
| `MFDK_SECRETS` | unset while the function declares a secret |
| `parameters.json` | not JSON, or its values, the mode keys left out, do not decode to the function's parameters |
| `io.json` | an entry that is not an MXL port, a port no port or family of its direction declares, a literal port or a family member configured other than once, an input family's members outside its cardinality |
| `plan` | refuses the instance, its family members included |
| the domain | not one domain, or its execution is not the entry point's |
| `depth_exceeds_one` | n and 2w, an `unbounded` state: the domain's depth is above 1 |
| `compute_exceeds_half_tick` | n and 2w, an `unbounded` state: `2 x C(B)` exceeds the tick, by an integer check, so nothing rounds |
| `compute_exceeds_hold` | n and 2w at depth 1: C(B) leaves less than 2.25 ms of the [hold](#compute-and-guard-checks) the set starts with, so its ticks would be withheld as late. Names the largest `computeUs` that fits: 7750 at 25, 50 and 59.94 a second and for audio blocks of 10 ms and up |
| the block | an audio output's block is longer than half its flow's ring, the most libmxl writes at once, so every write of it would fail |
| libmxl-monitoring | the engine serves [IS-12](nmos.md#status-monitors) and the library does not load, or lacks a function or the snapshot layout MFDK is built for |
| the switch points | n and 2w: an audio output's blocks start on a [page](verification.md#unit-hashes) less than once every 60 s, so a departing engine could not [hand the output over](commit-and-withhold.md#where-a-key-can-switch) in time |
| the compatibility key | the descriptor declares a content-affecting extension the lock does not pin |

The runtime reads `parameters.json` and `io.json` from `MFDK_CONFIG`,
the MXL domain from `MFDK_MXL_DOMAIN` and the lock from `MFDK_LOCK`. The
defaults are where the chart and the image put them:
`/etc/mfdk/config`, `/run/mxl` and `/opt/mfdk/share/mfdk/lock.json`.

### Exit codes

The engine's; the witness has [its own](witness.md#the-binary).

| code | cause |
|---|---|
| 0 | a signal drained, or the pull loop returned `Ok` |
| 1 | unexpected: the pull loop propagated `Stop::Fault` from `PullTick::run`, libmxl did not load, a libmxl call failed while the lane was built, the timeline ended, a replica's `fence` or `leader` thread ended before the stop, the bootstrap marker unread at a singleton's start or at slot 0's on an empty store, a singleton's [journal](reducer.md#a-singletons-journal) is damaged or could not be written |
| 70 | a second writer of a flow within the process; `store_full`, a replica's store refused a write, the store emptied first |
| 73 | `foreign_writer`: another process committed to an output's flow, found by the tick thread or, after the pull loop returned, by the clock thread |
| 75 | the MXL domain cannot be opened at start, an extension's device may still appear, or `rejoin`: the restart rules, or a divergence beside a donor, emptied a replica's store to join fresh, or slot 0 at a first start heard a group epoch, held a vote or found the bootstrap marker created, the termination message `rejoin: <cause>` naming the rule, `diverged` or what slot 0 found ([replication](replication.md#restart-empty)); also `rejoin` where a replica exceeded its [catch-up budget](scheduler.md#a-ticks-instants), its store kept and the message naming the tick |
| 78 | a start check refused the instance, an extension refused it or ran past a deadline, the lane cannot be built for it, `rt.strict` met a degraded set-up step, a replica's store, its config hash or a peer's wire version while joining was refused, or a singleton's [journal](reducer.md#a-singletons-journal) is of another format or config hash |

On a pull domain, `PullTick::run` catches a panic and returns
`Err(Stop::Fault { tick })`. The [timecode loop](../../examples/timecode/src/main.rs)
propagates the error with `?`. If the loop returns `Ok(())` instead,
the runtime treats it as `Stop::Stopped` (exit 0).

On a hard-rt singleton, the tick thread catches a panic in `process`,
halts processing and sends the fault to the
[reducer](faults.md#on-a-singletons-reducer-thread). The process stays up.

A lane that builds on its followed inputs does not exit 78 when its
build is refused for the definitions those inputs give: a flow held with
another definition, a member flow included, a flow whose files do not
hold what a write reaches, a fill it cannot render, or a frame cap on an
input that is not video. It logs `output.build_failed` and builds again,
as [the lane](#the-lane) shows. Any other build failure exits with its
code. An audio flow under the id of a video or data output, or a video
or data flow under that of an audio output, is one: exit 1 with
`mxlCreateFlowWriter failed`, again at each restart until that flow's
writer is stopped. The previous container's log then says `it is of a
different format`.

At the set's first start, slot 0's on an empty store that created the
bootstrap marker, an input whose flow holds less readable
history than its reader needs exits 78 `history_short`, naming the
input, its history, the need and the upstream's earliest commit E_up.
The need is `M + d + C + catch-up + 50 ms - E_up`: the starting margin,
the content offset, the declared compute, the catch-up budget and the
resync budget, less E_up from the flow definition's
`urn:x-mfdk:earliest-commit-ns` tag, 0 without one. Any other start,
a replica joining on an empty store or a replaced pod included, and an
input whose flow, history or margin changes later, does not exit: the
input is refused from the committed history and flow at the M in
force, reads its fill alike on every replica, `mfdk_input_state` shows
it `refused` from the tick the lane takes that, `/status` names the
input's readable history and the upstream's earliest commit, and
`MfdkInputRefused` fires after a minute. Every start of a singleton is
a first start.

The input reads again once its flow's history covers the need: a
source whose upstream writes further ahead, a smaller margin, which
takes a new installation, or compute, or an MXL domain configured with a longer history, in ns, as
`urn:x-mxl:option:history_duration/v1.0` in the `options.json` at the
domain's root, which mxl-k8s writes from its chart value
`domains[].historyDuration`. libmxl fixes a flow's history when the
flow is created: a flow created before the domain changed keeps its
history. A process reads the option once, so restart every process
that writes flows in the domain, those that copy flows between nodes
included. A set goes by the least history over its engines, so one
node with a short history turns the input off for all: set every node
an engine can run on. A longer history takes more
[memory](../reference/chart.md#pods).

The message of every exit but a clean one is logged as `exit.failed`
and written to `/dev/termination-log`, or the file `MFDK_TERMINATION_LOG`
names, which Kubernetes shows as the container's last termination reason.
After a `rejoin` the [preflight](rt-setup.md#preflight) starts the engine
again in its container, up to 10 times in 10 minutes, so Kubernetes shows
neither a restart nor the message, and the log goes on. The log, the metrics and the ops
listener are in [Observability](../reference/observability.md).

### An unready pod

Read `kubectl describe pod POD` for events and the last termination
reason. Compare `kubectl logs POD` with `kubectl logs POD --previous`
after a restart. Replace `POD` with the pod name.

| symptom | check |
|---|---|
| exit 75 | Domain access, device availability or the `rejoin` termination message above, which is there after more than 10 rejoins in 10 minutes |
| unready now and then, no restart | `replica.rejoin` in the log: the engine rejoins, see [`MfdkReplicaRejoining`](../reference/observability.md#dashboards-and-alerts) |
| unready all the time, no restart | `mfdk_replica_withheld_ticks_total{reason="halted"}` rises: [an engine that faults alone](faults.md#an-engine-that-faults-alone); on every engine at once, none of them diverged (`mfdk_replica_diverged` 0), [what ends a halt](faults.md#what-ends-a-halt) |
| exit 1, 70 or 73 | The [exit codes](#exit-codes) above; the termination message names the cause. A damaged journal: delete the singleton's pod, a `persistent` one is installed anew; both lose the commands |
| exit 78 | [Start checks](#start-checks) and the input history requirements above for `history_short` |
| `unable to retrieve container logs` | The container is gone; its termination message in `kubectl describe pod POD` names the cause |
| no `exit.failed` in the previous log | The process was killed or crashed: `OOMKilled` as its last state is the [memory limit](../reference/chart.md#pods), the event `Killing` names the probe, liveness or startup, that ended it |
| rollout stuck | [After a refused or stuck upgrade](../reference/chart.md#after-a-refused-or-stuck-upgrade) and the voters still up |

To replace one engine or the witness, delete its pod only while every
other voter, the witness included, is ready. The set writes only with a
majority of its voters, and a pod deleted beside one that is down can
take it: the output stops, and commands held in memory can be lost. Two cases
need it with another voter unready: a halted engine that a diverged one waits
for, and one that is the only one with a memory
([an engine that faults alone](faults.md#an-engine-that-faults-alone)).

To drain a node, run
`kubectl drain NODE --ignore-daemonsets --delete-emptydir-data`, one node at
a time and only while every voter is ready: the store goes with the pod, and
the replacement takes the set's commands from the others. It needs a node
that runs no other voter of the set, else it stays `Pending` until the
drained node is back.

Before rolling back or deleting a pod, read the
[fault record restrictions](faults.md#the-fault-record),
[rollback limits](faults.md#halting-on-a-fault) and
[stale pod after a revert](departures.md#the-pod-a-revert-left-behind).

### A lost node

The pod of an engine or a witness on a node that is gone still shows
`Running` for some minutes, then `Terminating`, and is not replaced until the
node is removed from the cluster.

If more than one voter is unreachable, first try to bring their nodes
back: they can be cut off rather than dead, and without a majority of the
stores the set [restarts empty](replication.md#restart-empty), without its
commands. For a node that stays lost:

1. Power the node off, and make sure that it is off. An engine that still
   runs there can write beside its replacement.
2. Remove it: `kubectl delete node NODE`.
3. The replacement starts on another node that runs no other voter of the
   set, an engine only on the arch of the other engines. Without such a
   node it stays `Pending`: add one.
4. Until every voter is ready, start no update and delete no other pod.

Never delete the pod by force: its replacement would start while the old
engine may still run.

## The lane

Check `startHold` in `/status` even if the engine is [ready](#readiness).

| Condition | What happens |
|---|---|
| `inputs_pending` | The lane waits for inputs. Check the listed flows. |
| `voters_pending` | The set's log gives no timing yet. `heard` lists the voters this engine hears, `needed` a majority. An engine back on an empty store is left out while another slot holds the set's log: it is no voter until a majority of the voters takes it in. With too few, bring back the voters not listed: check their pods, the peer Service's DNS names and the peer ports. At a first start the others show it while slot 0 waits for its inputs: read slot 0's `startHold`. |
| `lane_building` | Start stays held through the first writes. Check `/delivering`. On one engine alone look at its `mfdk_input_state`: with `waiting` its node lacks the flow. |
| `ring_short` | An output's history is too short to write ahead. `startHold` does not show it, and says `lane_building` where the lane follows its inputs: see `replica.start_held` in the log and [`MfdkStartHeld`](../reference/observability.md#dashboards-and-alerts). |
| `opening` | The engine retries a [failed build](#build-errors) while its peers run. |
| [Permanent core refusal](joins.md#in-the-runtime) | The joiner stays up with its state unbuilt. Retries stop. [What to do](joins.md#a-class-3-join) |
| Build failure with no followed input | The process [exits](#exit-codes) with the error's code. |

### Rate and timing

The domain's rate and block come from the descriptor, a parameter taken
at the instance's value. A singleton's schedule has the margin below,
and a tick's hold D, its contact window w and J are 0. C is the declared
`computeUs`, which holds at the largest block, scaled to the configured
block B and rounded up: `C(B) = computeUs x B / B_max`, with `B_max`
the top of the block parameter's range, or the literal block. The
bound and the withhold of each tick, and the write lateness W the
output flows publish
([Flows of the process](mxl-io.md#flows-of-the-process)), follow from
it. Each output writes
the flow id `io.json` gives its port, its geometry resolved from the
instance's config, labelled `<function> <port>` with the
[group hint](nmos.md#port-groups-and-receiver-capabilities) `<group>:<role>`. The first tick is due at least 50 ms after the
lane is set up. A singleton's params come from its
[live reducer](reducer.md) as an engine's do, over the commands its
journal holds.

Each configured input reads the flow id `io.json` gives its port, a family
member as its family declares: the kind, the initial content offset,
the default fill, and the caps, static or from `plan`, whose frame is
the input's frame cap and whose channels its silence's. A silence fill
without a channel count refuses the start. A video, data or event input
reads at the domain's rate. An audio input reads at its flow's sample
rate, which the lane reads from the flow each time it opens it, at start
or when the flow appears or is created again, so a 48 kHz input on a
50/1 domain reads 960 samples a tick. A rate at which a tick can hold no
sample is refused. The input's silence is sized for the sample rate of
the flow the set committed last, whatever this replica opened, and has
no samples before the set committed one. An open the opener refuses is logged once per input and cause, as the
`input.unopened` event `input <port>: its flow is not opened: <field>
is <found>, expected <expected>`, and the input stays filled. A constant fill, of
an input or an output, is the content `Component::constant` gives the
port before the first tick, and an output again when its lane is built
again: one grain of its flow, the same bytes on every replica. The lane checks that an input's
constant is not empty; it does not check it against the input's flow.
Each member of an output family writes its own flow, labelled by its
member name.

`process` reaches member `n` of a family through `FAMILY.at(n)`, for `n`
below `ins.len(FAMILY)` or `outs.len(FAMILY)`: the `n`-th of the
family's configured names in byte-wise order, the order the start resolved,
on the tick thread and in a replay alike. A member past the last is
never asked of the host and never panics: as an input it reads
`Missing`, its state is `Unbooked` and it has no source; as an output
its grain is empty, its audio block has no channels, and its event
writer refuses every event as full.

A singleton's margin M is the largest of its inputs' floors, each less
the input's content offset in input periods, a period being one index
at the input's rate: the floor its flow's lateness tag gives
([Margin floor](verification.md#margin-floor)), else `floorMs`, else two
input periods and at least 12 ms. Without inputs M is 0. M at start
counts an audio input at the rate of its flow there then, and an input
whose flow is absent at the [absent floor](verification.md#margin-floor).
An audio input that opens a flow without the tag raises M to its floor at
the flow's rate, by at most the raise allowance, from the tick after the
open on. The `input.margin` event names the raise only where the open comes
before the flow's commit. Nothing lowers M. The
outputs' W stays at the M of the first start, which a later start
takes from the bootstrap marker. A flow committed for an input later, as
after an [IS-05 activation](nmos.md#connection-api), raises M to its
floor too, at the tick it applies and by at most the raise allowance. The
singleton does not measure its inputs' arrival or raise M from it, so an
input that arrives later than M is filled on every tick.

### Geometry from an input

An output that follows an input's geometry takes it from the input's
committed flow, so its lane is built only once that flow is committed:

```text
start: the leader and the arrival observer run (a singleton: its log
       of one); no lane, no output
  -> every followed input has a committed flow whose definition passes
     the input's caps, the followed geometry and `accept`?
     no:  wait; a signal ends the process, exit 0
     yes: P = the apply point of the entry that gave the last of them
  -> build the lane, each followed geometry from its input's definition
  -> first tick: the first i with T(i) >= P, or, set up later, the next
```

The leader enters a followed input's flow only with its definition.
While no build is recorded, or the recorded build applies after its
floor, it stamps each one past its floor by the lead of the building
flow's latest stamp, `W_arm`, 1 s, or a restamp's doubled lead, and
only once an entry of its term has committed. So one input's flows
apply in the order of the log, after the building flow, and every
replica has built by P. While no build is recorded it enters one that
the input's caps, the followed geometry or `accept` refuses without its
definition, so the build waits for a flow that passes. Until the
recorded build applies, while no engine has processed a tick to
estimate from, it stamps from its clock. Once built it stamps them
warm, at least 50 ms past its floor. The replicated state records the
build, P and each followed flow, as the entry that completes it
applies; the record is never pruned and a snapshot carries it. Every
replica builds on that record and starts at the same tick, also one
that restarts or joins after a followed flow changed; one that learns
of the entry too late, or is still setting its lane up then, starts at
its next tick. `output.built` logs both as the lane is built. The
geometry is taken from the definition's media fields, as
`accept` judges them, and a later flow that changes it leaves the input
`Absent`. After a restart that empties the store, the lane waits for
the flow again.

### A late build entry

The building entry, learned past its deadline by every engine, is
decided by the leader:

```text
building entry late on every engine
  -> a later flow of its input in the log, committed or not, applying
     after it and at or before the restamp point?
     yes: void it `superseded`; the build record moves to that flow
     no:  restamp it past the floor by W_arm doubled at each restamp,
          up to 8 W_arm; the build record moves with it
```

A late flow the build is not on stands. Each decision moves the build
record, so a replica that applies it records the build where every
other one does; an engine that already built its lane on the earlier
entry keeps or builds it again as below. The leader logs each restamp,
`replica.build_restamped`, with its count.

### Waiting for inputs and first writes

While the lane waits the start is held: `/status` carries `startHold`,
naming each followed input still pending and why, `absent` with no
flow on this replica, `refused` with the reason, or `unentered`,
read here and passing but not entered, as when the leader cannot read
it; `/delivering` reports each output `pending`; and
`mfdk_replica_start_held{reason="inputs_pending"}` is 1. A refused flow
is logged once as `input.refused`. One the reader refuses on open is
among them, outside the input's caps or at another rate, its reason the
value found and the one expected. An input's `state` in `/status` and in
`mfdk_input_state` is `refused` for a refused flow and `filled` for an
absent one. The lifecycle reads `held`. A held process has started:
`/startupz` answers 200, and `/livez` follows the supervisor's
heartbeat, as no tick runs yet. It turns ready, so that an install
completes while the lane waits, once the first start's 120 s have
passed, and at once on a later start: a replica whose store held
records at its start, slot 0 that found the bootstrap marker, or a
singleton with a marker or records in its journal or snapshot.
A singleton saves its starting margin and absent inputs in the
marker. A replacement takes both from it. A failed marker read
ends the start with exit 1. With no marker or a hand-written one
without timing a singleton
reads the inputs and can wait up to 120 s even with journal records.

A replica is ready only in majority contact. From its first ready on, a process
keeps `/readyz` through T_unready ([The witness](witness.md#readiness))
unhealthy, so it stays ready while the lane builds and starts. A replica
first turns ready only once the voters it hears directly, itself
included, are a majority of the configured voters, a learner counting for
none: slot 0 leads and commits in the group of one it forms, hears the
engines it adds there as learners, and is not ready before its first
promotion puts a second voter in contact.

Once the build is recorded the start stays held, for `lane_building`,
until every output has written its first tick, or a replica withheld one
for its compatibility key alone: `startHold` names the
reason and, after the MXL domain failed the build, its error, and
`mfdk_replica_start_held{reason="lane_building"}` is 1.

### Compute and guard checks

An engine reports the contact window w its measurements require and the
clock guard g its descriptor declares. The leader raises neither past
the value at which a check the set started with fails:

| check | fails when | the leader enters |
|---|---|---|
| hold | a video, data or event domain: w leaves less of a tick than the least hold, 2.25 ms | w up to there |
| compute | a video, data or event domain: w leaves less of a tick than the compute declared, at the configured block, plus the least hold | w up to there, never below the starting w |
| guard, `guard_tolerance` | an output merged in order: `2g + 0.2 ms` reaches the merge's tolerance, 20 ms | no raise of g |

At depth 1 a tick computes within its hold and is decided in what the
compute leaves of it, so w leaves the sum of the two. Above depth 1 the
compute has a tick of its own before the hold, but the lane blocks on a
tick until it is decided: the one behind a tick held to its last instant
starts so late that it computes within its hold too.

A guard check that the starting timing itself fails is none the set
started with, and counts for nobody. Where the starting w already leaves
less than the compute check asks, w does not rise at all. At depth 1 a
set does not start there: `mfdk check` and the start refuse it as
[`compute_exceeds_hold`](#start-checks). Above depth 1 `mfdk check`
refuses a compute that does not fit beside a window of 6 ms. The leader
goes by its own compute and outputs. Where they fail at the values in
force already, it still enters what the others require up to those
values. A value refused or cut short sets `mfdk_replica_raise_capped` to
1; the engine that requires it runs on at the value in force, which is
then not lowered, and still gets the margin it requires.

An engine that starts judges the guard check by the guard it declares or
the one in force, whichever is larger. It judges once its log holds what
the others committed, and reports the verdict to them. It votes, computes
and commits whatever the verdict; a failed check only keeps it from
ready:

```text
passes                     -> ready, for good in this start
fails                      -> unready while another engine commits
                              that reports no failure
no such engine for 5 s     -> ready, for good in this start
```

Another engine counts while it is heard, does not depart, commits under
the key in force and has its clock verified; one that still [replays its
log](reducer.md#replaying-the-log-at-a-start) commits nothing and does
not count. A roll to a revision that declares a guard past the check so
stops at the first engine it replaces, which commits on. A set whose
every engine fails, as after all were replaced at once, is ready after
those 5 s: it is never locked out by its own check. A guard in force
below the one declared makes no replica commit other content.

The compute is judged at the start against the starting w alone: whether
it fits the w in force follows what the engines measure, so a noisy host
could stop a roll.

While the check alone keeps the engine from ready, `/status` gives
`readyHold`, the check, the value required and the largest allowed,
`mfdk_replica_start_held{reason="start_bound"}` is 1, and
`replica.start_held` is logged once. The engine also reports itself
unready to its peers, so the leader hands the output to no key of an
engine the check holds while the key in force is still computed. Its
departure, the others' departures and the leadership read contact, not
readiness. To Kubernetes it is an unready pod: the PodDisruptionBudget
admits no eviction of a ready engine that its `minAvailable` needs, and
the readiness expression counts it as missing from `ready-min`.

### Which input definition the build uses

The build is on each followed input's definition in force at the
record's apply point, which are those of the log up to the entry that
sets the start tick. While the lane builds, the leader stamps a followed
flow on a tick after the build's apply point and after every followed
flow before it, so a flow entered later meets the running lane, which
refuses one that changes an output's geometry as
`shape_change_breaking` ([MXL I/O](mxl-io.md)). A restamp moves the
record to its own apply point, on the definitions in force there.

An engine holds the entry that builds the lane in time only if its lane
is built by the entry's apply deadline, and builds only on a record
whose entry it does not hold unresolved:

```text
building entry recorded
  -> held unresolved here, learned after its deadline?
     yes: wait for the leader's decision
  -> build on the record
  -> the build refused for the followed definitions?
     yes: `output.build_failed`, no exit; build again
          a replica:   once the record moves, as at a restamp, or, the
                       entry standing and the lane started on the
                       others, held `opening` with backoff from 1 s
                       doubling to 30 s
          a singleton: its own restamp, 2 W_arm after the first
                       failure, 4 after the second, then every 8
  -> built past the entry's deadline, or the record moved meanwhile?
     yes: keep the lane and wait for the leader's decision; the record
          it leaves on the same definitions starts the kept lane at
          that record's start tick, one on other definitions releases
          the lane's writers and member flows and builds again
     no:  the lane runs; a restamp before its first tick moves that
          tick
```

### Build errors

In building a lane that follows its inputs, the refusals listed under
[exit codes](#exit-codes) are failed builds, a member flow that exists
with another definition included, held by a live writer or not. Any
other error ends the process with its own code. An engine whose build
failed after the lane started on the others is a joiner held `opening`:
`startHold` names `opening` and the error, the engine stays unready, no
`mfdk_replica_start_held` series counts it, and once its build succeeds
it joins as any joiner does. A lane that follows no input ends the
process with the error's own code.

A decision that moves the record after a replica handed its lane over
moves the lane's first tick with it while the lane has not started, the
new tick is at least the build lead ahead, and the definitions are the
lane's: the lane's threads start it by compare-and-swap on one word
holding the first tick and a started bit, and the move swaps the same
word. A lane that started first, a new tick too soon to start at, or a
record on other definitions would run on a start tick the record no
longer names: the replica logs `replica.start_moved` and diverges.

## Replicas

At n and 2w the process is one engine of a set: slot `k` of
`MFDK_POD_NAME`, writing the member flow of each output for that slot
([MXL I/O](mxl-io.md)). Its control plane runs on threads of its
own beside the lane ([Threads](#threads)):

```text
store: MFDK_STORE, bound to the config hash     another: exit 78
log, peer channels, contact exchange over TLS
slot 0, empty store, bootstrap marker absent: once it heard every
  other slot, none in a group, creates it and initialises the set alone
slot 0, empty store, bootstrap marker present
  or a ballot or a group epoch in its record: waits for restart empty
every 100 ms, the leader within its quorum:
  the first timing entry, then every peer a learner,
  then the learners that report the set's config hash
  promoted by membership::next
leader thread, every 100 ms, the leader once the timing is in the log
  and an entry of its own term committed:
  a baseline when the rank order or the key changes,
  a decision for each committed entry an engine holds unresolved
tick thread: fence --wait-free ring--> fence thread
             fence <--wait-free ring-- each output decided on the
                                       contact core, the tick's end
                                       recorded as processed
```

The set's timing starts at a contact window w of 6 ms, the descriptor's
clock guard g, 6 ms by default, and the starting margin M, with D taken
from the tick period. A video or data tick below 8.25 ms starts at a w
of `tau - 2.25 ms`, which leaves D its least 2.25 ms: 4.69 ms at 144 a
second. Every engine computes it from the configured rate and block
alone. One of a tick below 6.25 ms is refused, as it leaves less than
the 4 ms of w any engine requires. An engine requires those 4 ms plus
the round trip and the lateness of a period. Where the compute and the
least hold leave w no room to rise, `MfdkMarginCeiling` fires once the
two need more than the starting w leaves them: 2 ms at 120 a second,
0.69 ms at 144, nothing at a tick of 6.25 ms.
At the set's first start slot 0 reads
every input's flow first, waiting up to 120 s for one not there yet, its
start held `inputs_pending` meanwhile: M is the largest floor of the
inputs, an input still absent counting at its absent floor ([Margin
floor](verification.md#margin-floor)). Slot 0 creates the bootstrap
marker carrying that timing, enters it as the first timing entry and adds no learner before
it is in the log. Every start takes the starting timing from the log,
and waits for it, before its schedule and member flows exist: its member
flows publish W and E from it, its lane starts at the margin in force,
and the leader's raises and lowerings are bounded by it. Its log
stopping meanwhile, for a refused write or by the restart rules, ends
the start with the log's exit. A `Restart` enters the marker's timing
again: none forms while the marker is unread or carries none. Where the
marker is absent, as it always is outside a cluster, where no marker
outlives the process, the leader reads the inputs as a first start does,
without waiting for a flow, creates the marker carrying what they gave
and enters that, under the cause `first_start`, for which no timestamp
is exported and no alert fires. A restamp enters the starting timing its
`Restart` entered, whichever leader restamps it. Slot 0 restarted before
its first turn enters the marker's timing as the first timing entry, and
none while the marker is unread. An engine that could not read the
marker at its start reads it again 2 s after each read; a read the API
does not answer ends at the 10 s request timeout, so reads are up to 12
s apart. A tick's hold is D and its window w. A [margin
change](verification.md#margin-floor) moves the lane's read time from
the tick where the change takes effect.

The fence on the tick thread hands each tick to the fence thread and
takes its answer, over two wait-free rings, so it neither allocates nor
locks. It hands over every pending tick past its earliest commit that
the fence decides, oldest first: not one the runtime withheld or one
computed past its bound. Each settle starts after the last tick it
passed, so it looks at each pending tick once. The fence thread decides
them in that order at each turn, every one it can decide by then, so a
turn of 500 us keeps up with ticks shorter than itself, such as 16
samples at 48 kHz. It decides each output of the tick on the contact
core: the tick commits once every output commits and is withheld once
any withholds; a withheld tick is written INVALID. An answer for a
later tick waits on the tick thread until the lane asks about that
tick.

A tick still unanswered at its last instant is dropped. The lane
withholds it then, so its member flows hold INVALID, while the contact
core may still hold it or have committed an output of it. The replica
withdraws from that tick on, as for any tick it withholds, so the set
sees the disagreement. A drop with an output committed is counted with
the late answers: an answer that comes after the lane withheld its
tick is counted when it commits, in `replica.committed_late` and
`mfdk_replica_committed_late_total`, since
the contact core then holds that tick committed while its member flows
hold INVALID. An audio output switches keys only at a tick that starts
on a 1024-sample page boundary. The fence tracks the newest page a
tick completes. At 1920 samples per tick, tick 3 completes pages 5
and 6. The fence uses 6, while the [verifier](verification.md#unit-hashes)
can hash both. A tick withheld for a cause withdraws the
replica: from then it commits a tick only through, on evidence from
every other engine, until a baseline names it.

The leader stamps with a lead of at least `c + w + 2g + M`, c being its
commit time of 4 ms, with the largest w, g and M in force at any apply
point from its estimate E on: every change of timing it stores counts,
committed or not, so an entry stamped while a change is pending is in
time under the values before the change and after it. A replica that
learned an entry after its apply point holds it unresolved, which changes
its digest of each tick, until
the leader decides it. The leader thread checks for a stop before each
write, and each write waits at most 100 ms, so it holds a SIGTERM up by
one write at most. A draining engine reports itself not ready to its
peers.

Slot 0 on an empty store checks the bootstrap marker named by
`MFDK_MARKER`. If the marker is absent, slot 0 waits for a report from
every other slot since contact with that slot last broke. Only when
none reports a group epoch can slot 0 create the marker and start the
set. Without all the reports it stays unready and writes no member flow.

If slot 0 hears a group epoch, casts a vote or loses the race to create
the marker during that wait, it exits 75 with its store intact. On the
next start a vote keeps it waiting for a proposal and a group epoch lets
it join the live set even if the marker is gone. A marker already present
at startup also prevents a second start of the set. In each case slot 0
logs `replica.restart_wait` and withholds every tick until the set adds
it or restart empty forms a new group
([replication](replication.md#restart-empty)). Outside a cluster no marker
outlives the process. A failed request for the marker at first start
ends the start with exit 1.

The marker belongs to one instance of the function. It records the UID
of the release's empty ConfigMap, `MFDK_CONFIG_MAP`, which every
install creates anew and an upgrade keeps, and that ConfigMap owns it,
so the garbage collector deletes it with the release. A marker of
another UID, left by an earlier install under the same name before the
collector removed it, is absent to every start: slot 0, or a singleton,
deletes it on its own UID and creates its own, so a reinstall is a
first start and never takes the earlier instance's values. A StatefulSet
deleted and created again under a live release, or a replaced pod,
finds the marker of its UID.

The store keeps a restart record beside the Raft records: the
incarnation, the highest epoch heard, whether it held a group epoch, and
the number of its newest process. Each start raises that number before
its first report. It first takes an exclusive lock on the store, held
until the process ends and released by the kernel if it dies: a second
process on the same node ends with exit 78. The replica assumes that no
other process uses the store: a network file system may keep the lock on
each node apart, and a copy of the store has a lock of its own, so
neither is detected. A restart record that cannot be decoded ends the
start with exit 78. A store left with records but no restart record, by
an exit in the middle of an emptying, is emptied as the start draws its
incarnation.

An `unbounded` joiner withholds ticks while its state is unbuilt.
It takes a donor's signal state, replays ticks and hands the state to
the tick thread. It then runs in [shadow](joins.md#shadow) until it
can resume. A permanent core refusal leaves it running unbuilt.
For slow [join attempts](joins.md#a-class-3-join), check the
[`replica.replay_too_slow` log](../reference/observability.md#logs)
and [start hold metric](../reference/observability.md#metrics).

Each engine reports its config hash, and the leader promotes a learner,
or swaps a slot's later incarnation in for its earlier one, only while
it reports the leader's; a witness, which reports none, by its role. An
engine its newest configuration does not name a voter, which hears its
group's Raft leader report another config hash, exits 78 before it
joins, so a roll that changes a `breaking` value stops at the first
engine it restarts. Each engine reports the compatibility key it computes under:
the descriptor's key components and the instance's `key` values, with
this core's content and NMOS projection versions, its admission bounds,
the binary's target triple and the CPU baseline of its arch, the
descriptor's raised one where it declares one. It reports the versions
it is built under, the core's content version, the function's compute
version and the state's derivation version, beside it.

The peers and the rest of a replica's set-up come from the
environment:

| variable | |
|---|---|
| `MFDK_CLUSTER_ID` | the instance's cluster id |
| `MFDK_STORE` | the store directory; a singleton's journal directory |
| `MFDK_PEER_LISTEN`, `MFDK_CONTACT_LISTEN` | the log's and the contact listener's addresses |
| `MFDK_PEERS` | `<slot>=<log address>/<contact address>` of every voter, comma separated: an engine by its ordinal, the witness as `w`; the engine skips its own slot |
| `MFDK_PEER_CA` | the directory of the instance CA, `ca.crt` and `ca.key` |
| `MFDK_PEER_HOST` | its host name, which its leaf names and its peers dial its log at |
| `MFDK_API_LISTEN` | optional: the command API's address ([Command HTTP API](../reference/http-api.md)) |
| `MFDK_AUTH_MODE` | optional: who may use the command API, with the variables [its mode](../reference/http-api.md#identity-and-roles) needs |

A peer is named by its slot, not its node id: the node id of the
incarnation running a slot is the one its `Hello` names, so a slot that
restarts on an empty store and draws a new incarnation keeps its entry.

A variable unset or empty, or a value it cannot read, refuses the
start, exit 78, so an engine never runs without the seat its peers
check its leaf by.
The chart renders every one of them for a lockstep or 2 + W instance,
and `MFDK_AUTH_MODE` with its mode's variables only where `auth.mode`
is set ([Chart](../reference/chart.md)); without it an engine starts
and answers otherwise valid REST requests with 401. See [Identity and
roles](../reference/http-api.md#identity-and-roles) for exceptions.

## Threads

| thread | class |
|---|---|
| hard-rt tick | SCHED_FIFO where granted, on its own CPU where the CPU plan pins |
| pull loop | SCHED_OTHER |
| pull clock | SCHED_FIFO at the band's lowest priority where `rt.mode` is `capabilities`, else SCHED_OTHER |
| `replica`, two | SCHED_OTHER: n and 2w, the log, its peer channels and the leader's turn |
| `contact` | SCHED_OTHER: n and 2w, the contact exchange's reports; its FIFO class is not set in this version |
| `contact-io` | SCHED_OTHER: n and 2w, the reports over TLS |
| `fence` | SCHED_OTHER: n and 2w, the fence's decisions, as the lane hands a tick over and every 500 us |
| `leader` | SCHED_OTHER: n and 2w, the leader's namings and decisions, every 100 ms |
| `secrets` | SCHED_OTHER: with a declared secret, its reload every 10 s |
| `cgroup` | SCHED_OTHER: the cgroup's CPU throttling and pressure, every second; the read waits for a lock of the kernel that every container of the node shares, so the main thread, whose heartbeat `/livez` follows, does not make it |

The `fence` and `leader` threads each run until the stop. The main
thread watches both: one that ends before it, as a panic ends it, stops
the lane and ends the process with exit 1, where a dead `fence` thread
would otherwise leave every tick withheld.

The first three block every signal but SIGSEGV, SIGBUS, SIGILL, SIGFPE
and SIGABRT, which a fault raises on them. The main thread, the opener
and the control plane's threads block SIGTERM, SIGINT and SIGHUP only.

The signal state, the `self` of `process`, is built with `Default` on
the main thread before the RT process set-up.

## RT set-up

The process steps run before the MXL domain is opened. Once the lane is
built, its slots and fills are prefaulted and then the memory is locked,
so the lock holds what the build mapped. The inputs open after the
lock, which holds none of their flows' mappings; each input's readable
history is mapped as it opens. Each thread locks its own stack.
[RT set-up](rt-setup.md) lists the steps.

| descriptor | effect |
|---|---|
| `rt.strict: true` | a degraded step of the process or of a thread refuses the start, exit 78, naming each such step |
| `rt.require: fifo` | the process is not ready while a thread that asked for SCHED_FIFO runs without it |

`Describe::rt_strict` and `Describe::rt_require_fifo` declare them.

The domain step counts the MXL domain as held in memory on tmpfs, ramfs
or hugetlbfs, and on the file system types `MFDK_MEMORY_FS` lists, in
decimal and comma separated, as `statfs` gives them in `f_type`. The
chart renders it from the value `mxl.memoryFsTypes`; a value that is not
such a list exits 78.

## Secrets

A secret the function declares with `Describe::secret` is read from
files, key `k` of secret `s` from `MFDK_SECRETS/s/k`, which the start
refuses unset when the function declares one. The runtime reads every
key at the start, before the function's code runs, and every 10 s
after. A mounted Secret changes there once the kubelet
[refreshed it](https://kubernetes.io/docs/concepts/configuration/secret/#mounted-secrets-are-updated-automatically).
A secret one of whose keys cannot be read keeps the values it
holds, and the failure counts in `mfdk_secret_reload_failures_total`.

`mfdk::secret(name, key)` and `mfdk_secret` give a key as last read;
both lock and copy, so they are not for `process`. The value is a
`Secret`, which has no `Debug`, `Display` or `Serialize`, is zeroed when
dropped and compares in constant time. `/status` gives, per secret,
`loadedAt`: when the values in use were read, never a value.

## Readiness

While waiting for inputs, a [held start](#the-lane) can become ready
after 120 s on first start or immediately on restart. A replica still
needs majority contact. Check `startHold` in `/status` and each output
in `/delivering`. A ready process can still show `pending`.
A replica that starts beside others can also be kept from ready by a
[guard check](#compute-and-guard-checks), named in `readyHold`.

Once the lane runs, the process is ready while the tick after its newest written one has not
passed its last instant, past which the lane writes its fill, and under
`rt.require: fifo` only while every thread that asked for SCHED_FIFO
runs it. A tick counts as written once it was computed or filled and
every output's write of it succeeded. A replica's withheld tick counts
only when it was withheld for the replica's compatibility key alone
([Ready while withholding](commit-and-withhold.md#ready-while-withholding)).
The process logs the `readiness` event, `ready` or `not ready`, as it
changes. A singleton is not ready from a SIGTERM on, a replica
from its departure's first `Wait`, `Write` or `Leave`. It also logs
`output.write_failed` for the first failed write of a run of them and
`tick.gap` for ticks a singleton beyond its catch-up budget did not
compute.

## SIGTERM

The main thread waits for SIGTERM, SIGINT and SIGHUP, which every other
thread has blocked. On one it turns unready and stops the lane: the
hard-rt loop returns at its next wake, and the pull thread's next
`next_tick` returns `Stop::Stopped`. Ticks computed and not committed
are not written. Once the thread has ended, the writers are released and
libmxl deletes the member flows. If the thread has not ended or the
writers are not released `T_drain`, 20 s, after the signal, a singleton
ends at once with `_exit(0)`, running no exit handlers, and a
termination message naming the step; its flows stay until a later start
collects them.

A replica departs first ([Departures](departures.md#in-the-runtime)):
it logs `departure.class`, `departing: <class>`, and `departure.step`,
`departure: <step>`, as the step changes, counts
`mfdk_replica_departure_gate_timeouts_total` once the gate's wait ran
out,
and stops the lane at `Leave`. Its release then has 10 s instead of
`T_drain`, ending 1 s before the grace counted from the signal at the
latest, and a `Leave` a deadline cut short exits 0 with a termination
message naming the step.

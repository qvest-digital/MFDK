# Known limits

What an operator or a function's author can meet, by what it costs. Most
entries concern a replicated instance: N engines, or two engines and a
[witness](witness.md). "Keeps state" means a function declared `unbounded`:
its [signal state](joins.md#join-classes) carries from tick to tick.

The engine that writes is the one the leader *names* first. Engines compare
what they write in *units*: a video frame, or 1024 samples of audio. An engine
whose unit differs has *diverged* and stops writing. The *compatibility key*
and the *config hash* are values an engine derives from its version and its
settings, and the *wire version* is that of the protocol between engines.

## Which updates keep the output

For a set:

```mermaid
flowchart TD
  u["an update"] --> h{"new config hash or snapshot format, no wire<br/>version in common, or a command removed or changed?"}
  h -- yes --> f["refused, the old version stays on air:<br/>install anew, commands are lost"]
  h -- no --> k{"new compatibility key?"}
  k -- no --> r["engine by engine:<br/>the output goes on"]
  k -- yes --> s{"keeps state?"}
  s -- no --> p["the output passes over once:<br/>the engines leave no gap unless<br/>one is lost meanwhile"]
  s -- yes --> x["stops at the first new engine,<br/>the old version stays on air:<br/>install anew, commands are lost"]
```

| update of a set | output | commands |
|---|---|---|
| same config hash, compatibility key, snapshot format and wire version, and every command the set runs unchanged | kept | kept |
| a larger N (`mfdk.component.replicas`) | kept by the engines, while the merged output can have a short gap at each of the [two upgrades](../guides/customize.md#change-the-number-of-engines), below | kept |
| a smaller N | kept by the engines, while the merged output can have a short gap, below; from 7 to 3 [through 5](../guides/customize.md#change-the-number-of-engines) | kept |
| new compatibility key, no state kept | kept by the engines, while the merged output can have a short gap, below; the content changes at one tick, and a fault during the update can interrupt it | kept |
| new compatibility key, state kept | the update stops, the old version stays on air; a new installation interrupts it | lost with the new installation |
| new config hash, or a command removed or changed | the same, with exit 78 | lost with the new installation |
| new snapshot format, or no wire version in common | the same, but the [roll gate](../reference/chart.md#roll-gate) refuses it before a pod is replaced | lost with the new installation |

| update of a singleton | output | commands |
|---|---|---|
| without the [`persistent`](../reference/descriptor.md#profile-and-mode-keys) profile | interrupted while the pod is replaced | lost |
| `persistent`, same config hash and [journal format](reducer.md#a-singletons-journal), and every command it ran unchanged | interrupted while the pod is replaced | kept |
| `persistent`, new config hash or journal format, or a command removed or changed | stays off, exit 78, until the update is [reverted](../reference/chart.md#after-a-refused-or-stuck-upgrade) or installed anew | kept by a revert, lost with a new installation |

An upgrade of a singleton installed before its StatefulSet had
`podManagementPolicy: Parallel` is refused with `field is immutable`, and the
old pod stays on air. Without `persistent`, run `kubectl delete statefulset
RELEASE-COMPONENT --cascade=orphan` and then the same `helm upgrade`; a
`persistent` one is installed anew.

[Change classes](change-classes.md) says which change is which.
Start an update only while every engine is ready, but for one
[halted by the function's code](faults.md#what-ends-a-halt). With two engines
and a witness, the update of a halted one can interrupt the output.

- **A set between the two upgrades that grow it.** It runs with the old count
  of engines and settings for the larger one. The output bears the loss of as
  many engines as before, but a [restart
  empty](replication.md#restart-empty) after the whole set was lost needs a
  majority of the larger count: all three engines from 3 to 5, four of five
  from 5 to 7. An engine that restarts turns ready only while it hears that
  majority too.
- **A `helm rollback` to a larger N.** The new engines stay unready and no old
  one is replaced, while the output goes on. Go back with `helm rollback NAME
  REVISION` to a revision of the smaller N, then grow the set in two upgrades.
- **An engine lost while the output passes to a new key.** The output has a
  gap; [the durations](#gaps-while-a-key-changes) are below.
- **A new version that keeps failing.** Each time its engines turn ready they
  get the output again, with a gap at each try. Revert the update.
- **A completed update that added a command.** Once the last old engine is
  gone it cannot be reverted: the old version lacks the command and exits 78.
  Going back then takes a new installation.
- **A state field removed, renamed or retyped.** The update stops with exit 78 at
  the first new engine that reads a stored state with the field, and passes
  where none [holds it](change-classes.md#rules). It takes a new installation.
- **An engine that missed a read, of a function that keeps state.** The last
  engine with a good state waits for another only while the others have
  diverged. One that missed a read and was not compared since counts as good,
  so the last good state can leave and the content jumps once. Start an update
  only while every engine is in the
  [state](../reference/observability.md) `producing`, not `fence_held`.
- **A late witness.** While one engine is away the other needs the witness for
  every tick, so the output can miss single ticks, and seconds of them on a
  badly loaded node. Look at `MfdkWitnessLate`
  [before an update](../reference/chart.md#a-late-witness).
- **A witness too far away.** Keep the round trip between the witness and every
  engine below 12 ms with audio and up to 60 ticks a second, below 7 ms at 100
  and below 5.3 ms at 120 ticks a second, and
  [lower](witness.md#how-far-away-it-may-be) where the delay is uneven or the
  clocks differ. Past it the witness turns unready and updates of the engines
  are refused. Move it nearer to the engines.
- **1 ms ticks and a slow link.** With little or no margin and frequent
  commands, a witness or an engine whose round trip is longer than 4 ms plus the
  margin makes the output lose ticks when a replacement joins. No update is
  refused for it. Move it nearer to the engines.
- **Every engine holds its start, crashes or waits in the kubelet's restart
  back-off for over 60 s.** The [roll gate](../reference/chart.md#roll-gate)
  then takes the set for down and lets an update go. The update deletes the
  stores in memory, also one that still holds the commands and the state. The
  back-off alone lasts up to 5 minutes. Bring the engines up first.
- **Interlaced outputs.** The content can change between the two fields of
  one frame.
- **Readers of the merged output.** The merged output goes on without being
  opened again only where the reading node can replace a member flow of the
  merge in place. Elsewhere the merge is built again as an engine is replaced,
  and on every node as the definition of the output's set changes. Its readers
  then open the output again. A function built with the MFDK does so once its
  input's head stood still for 2 s, or 50 ticks if that is longer, and
  reads the [fill](mxl-io.md#input-state-and-source) until then.
- **The merged output as it passes to a new key.** The merge can lack some
  tenths of a second that an engine wrote, on some nodes and not on others.
- **The merged output as the number of engines changes.** Each node builds the
  merged flow again when the list of members changes, and again when the flow
  of a new member first appears there. So growing a set by two engines
  interrupts it once at the first upgrade and once or twice at the second, and
  shrinking it interrupts it once. Its readers open it again. Measured on five
  nodes with mxl-k8s 1.1.0-rc.76, not guaranteed: up to 45 ms of audio at 1 ms
  ticks missing at each upgrade, and of a data flow at 50 ticks a second at most one
  tick, once five. The engines missed no tick.
- **The start of a merged flow.** Wherever a node builds the merged flow
  anew, also as its first reader there opens it, the first tick of audio can
  start with silence. A reader that looks back past that tick finds silence
  too, although the engines wrote content then. A video or data flow starts at
  the newest grain, and a read of an earlier one fails.

### A refused update

- **An old engine that stops before the way back.** Its pod keeps its
  settings, so on Kubernetes 1.36 an engine whose container restarts joins
  again. Where all old engines start again at once, as after a stall of a host
  they share, none has a memory, and a new version that only finds no signal
  state to copy can take the output over from the
  [initial state](commit-and-withhold.md#no-engine-with-a-memory).
  Secrets are not part of it: where the refused update also turns
  sign-in off, Helm has deleted the client secret, and such an engine does not
  start again. On 1.37 the StatefulSet controller replaces the pod as soon as
  its container stops, with one of the new version, as on any version a pod
  that was deleted or evicted. Which other versions do so was not tested
  ([Kubernetes versions](../reference/chart.md#kubernetes-versions)). With a
  witness no old engine is then left, and of three engines only one. Where the
  new version exits 78, the output ends, and the set can start anew on the
  refused version, without its commands. Where it only finds no signal state to
  copy, the output passes to it once the last old engine is gone, from the
  [initial state](commit-and-withhold.md#no-engine-with-a-memory) and with the
  commands. Roll back at once.
- **A changed output `id`.** It ends the merged output under the old id at
  once, before an engine is replaced, also where the update is then refused
  ([`mfdk.io`](../reference/chart.md#generating-a-chart)).
- **Readers of the merged output.** Where the refused update changes the rate,
  they open the output again, a pause of about 2 s, and once more at the
  rollback.
- **Going back.** Use `helm rollback` of
  [Helm 4](../reference/chart.md#after-a-refused-or-stuck-upgrade), and the set
  keeps its commands. An upgrade to the old version instead can be refused by the
  [roll gate](../reference/chart.md#roll-gate), which counts the failed engine
  as down. Without a witness, delete a pod of the failed version that
  [stays](departures.md#the-pod-a-revert-left-behind), but only while
  [every other voter is ready](runtime.md#an-unready-pod). The
  [steps](../reference/chart.md#after-a-refused-or-stuck-upgrade) are in the
  chart's reference.
- **A chart rendered without the cluster.** Applied to a running instance it
  [replaces](../reference/chart.md#refusals) the certificate authority, the API
  token and the session key its engines use. Install and update with Helm against
  the cluster.
- **A new witness that does not start.** Its image cannot be pulled, for example,
  or its version is incompatible and
  [no gate ran](../reference/chart.md#roll-gate). The engine to be replaced next
  waits for it for 11 minutes and then leaves, and the last engine alone writes
  nothing. Go back before.

### Gaps while a key changes

In simulated updates, with switch points up to 320 ms apart. Blocks of 1001 or
2002 samples have them [21.4 s apart](commit-and-withhold.md#where-a-key-can-switch).

| case | gap |
|---|---|
| the leader is lost around a naming | up to 1.1 s: 600 ms to the election, 100 ms to the next naming, 80 ms until it applies, 320 ms to the switch point |
| the only replica that commits crashes | up to 0.62 s: 300 ms until its silence shows, 320 ms to the switch point |
| the log of a replica falls behind for 400 ms around a naming | up to 0.2 s |

## Two contents for one tick

A set withholds a tick rather than write it differently. These cases remain.

- **State kept, and engines that do not hear each other.** The engine a
  [naming](commit-and-withhold.md#the-rank-order) puts first can go on air
  beside one it does not hear, over a link that loses reports or carries them
  one way. Both write until a whole unit is compared, up to 1 s for video. An
  L2 output is never compared, so there both write until the link is back or a
  report tells one of them.
- **State kept, and an engine that stood still.** It can wake just before a
  naming that puts another engine first and go on air on the one before. Both
  write until a unit is compared.
- **State kept, and a read missed at the wrong moment.** The engine on air
  misses a read just as another returns on a unit from before it. The other
  writes beside it until a report tells it of that tick, a few ms in simulation
  with hashed outputs.
- **State kept, and only L2 outputs.** Nothing compares the memories of the
  engines. One whose memory went another way can go on air with it, for example
  after a read missed or a [memory
  reset](commit-and-withhold.md#a-reset-of-the-memory) while another engine
  joins, a command that applied late, or a snapshot taken in while it runs. Two
  engines then write different content until one of them joins again. To avoid
  it, declare an output that shows the memory `Identity::L3`, equal bit for bit
  on every engine: the first unit of it that differs takes an engine off the
  air. An NMOS sender that is switched off compares nothing meanwhile. Or run
  the function as a singleton, which has no second writer.
- **State kept, a wrong memory, and units that look equal.** An engine that
  joins while the engine it copies resets its memory can end up with another
  memory. Hashed outputs do not show it while they look equal, as on black or
  silence, and one equal unit puts the engine on air. From the first unit that
  differs both write, until that unit is compared: about 140 ms in the
  simulation where every unit is hashed whole, and up to about 1 s longer for
  [sampled](verification.md#unit-hashes) video. The engine then leaves and joins
  again.
- **A difference nobody compares.** L2 outputs are not compared, video is
  [sampled](verification.md#unit-hashes), and engines that are all silent or
  black look equal whatever state they hold. If one engine is wrong, delete
  its pod, but only while
  [every other voter is ready](runtime.md#an-unready-pod).
- **Two engines, or less than a majority that agrees.** There is no third
  opinion: where two differ, the engine named first stays on air, also if it is
  the wrong one. Both write until the first unit that differs is compared,
  about 0.1 s where every unit is hashed whole. A majority does not prevent
  these first 0.1 s: a clean tick goes out before anything is compared. It
  decides who stays. In the simulation it takes up
  to 2.4 s where the engine named first is lost or itself withdrawn, until the
  naming that follows, or where a third engine hangs, whose unit the comparison
  waits for. An engine that returns with other content writes it until its
  first whole unit is compared.
- **A fault that comes and goes.** With less than a majority that agrees, an
  engine that lost returns once its units are equal again, also on black or
  silence, and writes other content again for about 0.1 s each time the fault
  is back. Delete its pod, but only while
  [every other voter is ready](runtime.md#an-unready-pod).
- **Suspect audio ticks that recur beside an engine that lost.** Where less than
  a majority agrees and no state is kept, a naming can put the engine that lost
  first again. Both then write until the suspect ticks stop, as no whole audio
  page of the other is left to compare.
- **A function that breaks its promise.** One that keeps something from tick to
  tick and is declared `stateless`, or that uses a clock or random numbers,
  gives different content on each engine. See
  [the rules for compute code](../guides/first-function.md#2-change-the-computation).
- **Most clocks wrong alike.** Engines trust the time most voters agree on.
  If most are wrong, engines can write different content. Monitor time
  synchronization on every node.
- **A parameter wrongly declared `roll`.** If its value reaches the content, old
  and new engines write different content during an update. The build does not
  [check it](change-classes.md#rules). Declare it `key`.
- **A changed default of a state field.** Stored states leave out fields at their
  default, so an updated engine reads the new default where the others hold the
  old one. Keep the default, or add a new field.
- **Inputs or ticks slower than about 1.5 a second.** Two engines can both write
  a tick with different content where an input without a
  [write-lateness tag](verification.md#margin-floor) runs at about 1.5 grains a
  second or slower at depth 2, or about one at depth 1, and its MXL domain's
  history is raised to about five of its grains, 5 s at one a second. An engine
  keeps the record of what a tick was read with for 2 s. Where the margin, one
  tick more at depth 2, and `D + w + 2g` (28 ms by default) reach 2 s, a tick is
  decided after its record is gone. The margin of such an input is two of its
  periods, or its `floorMs`, which can reach 2 s at any rate. MXL's default
  history of 200 ms holds no grain of a flow below five a second, so such an
  input is not read. A first start on a history too short for the margin exits
  78, `history_short`. The kubelet starts the container again, and a set then
  turns ready with the input refused. With one long enough nothing refuses the
  rate.
- **A small clock jump.** A jump of up to half the clock guard, 3 ms by default,
  or of up to one tick where that is shorter, goes unnoticed. The rules need two
  verified clocks to lie within twice the guard of each other; clocks already at
  its edge can then be further apart.
- **Pods deleted by force, or a lost node.** An engine that still runs where
  Kubernetes no longer sees it can write beside its replacement. Follow the
  [steps for a lost node](runtime.md#a-lost-node), and replace one pod at a time.
- **A gap in an input copied from another node.** Where the copy does not show
  it, one engine can read the gap as content.

## The output stops or pauses

- **A first start with an absent input and a large margin.** The output of a
  set can go dark once, right after it is ready: for 1.86 s in a run with a
  `floorMs` of 1000, not at all in one with the default. It recovers by itself.
- **A restart on empty stores with an absent input.** Where a majority of the
  voters, or all of them, start again with empty stores, the set begins with
  the input up, unlike at a first start. Its reads fail until the engines' vote
  takes it down, and a function that keeps state can [reset its
  memory](commit-and-withhold.md#a-reset-of-the-memory) meanwhile: a short
  pause.
- **No majority.** Without a majority of voters that hear each other nothing is
  written. It resumes once they do.
- **Every engine diverged and none can recover.** This takes a fault that
  halted all of them, or snapshots that all hold a command dropped later, or one
  engine halted on a command that stands while all others hold such snapshots
  ([how](replication.md#an-engine-that-diverged)); `MfdkReplicaDiverged` fires.
  Delete every pod of the set: it starts on its default state, without the
  commands.
- **Every engine faults at one tick without a command.** The output stays off
  until a command applies or, for a function that takes none, every pod is
  deleted: [what ends a halt](faults.md#what-ends-a-halt).
  `MfdkProcessFaultUnattributed` fires in a set. After a crash a restart of the
  containers does not help: each engine halts on its fault record again.
- **A late command beside an engine that hangs.** Where a command commits too
  late at the only engine that writes, the output stays dark until the hang of
  the other ends: the set's leader waits until that engine has processed the
  tick. The kubelet restarts the hung engine's container once its
  [`/livez`](../reference/observability.md#health) failed three times, 10 s
  apart: about 40 s after a hang in the function's `process`. A process that is
  stopped as a whole does not serve the stop signal either and is killed only
  after its grace period: about 4 min in a set of N, 13 min with a witness.
  Delete no pod for it.
- **The only engine with a memory hangs.** The others wait for it while its
  reports go on. The kubelet restarts it as above, and the set then starts from
  the initial signal state.
- **The only engine with a memory halts on a command its state lacks.** Its
  `reduce` failed on a command that already stood, and no other engine has a
  memory any more. New ones wait for it, and the output is dark. [Delete the
  halted engine's pod too](faults.md#an-engine-that-faults-alone), once a new
  one votes. If the halted one had to write a snapshot before, the output stays
  dark, also for a function without a signal state: delete every pod of the
  set, which loses the commands. Replacing the halted engine while another one
  commits avoids both. A halted engine without a memory, as after a restart whose join
  did not complete, is not waited for: the next case holds.
- **The last engine with a memory is lost.** After 1 s without one the set
  starts from the [initial signal
  state](commit-and-withhold.md#no-engine-with-a-memory). The pause is 1 to
  2.5 s in the simulation, and longer where an engine first finishes the replay
  of a copy.
- **A bad read, a `Suspect` result or, once a command ended the halt, a panic
  of `process` on every engine that keeps state.** The set [resets its
  memory](commit-and-withhold.md#a-reset-of-the-memory): a short pause and a
  jump, at 1 ms ticks one jump per engine. An engine does so at most once in
  60 s; in between, or once such a tick was written, a wrong memory leaves the
  output only as fast as the function forgets its input.
- **A read missed by the engine on air.** With state kept, that tick is written
  only once every other engine has reported on it. It is dark while one of them
  is taking a state.
- **An input that arrives at the edge.** With state kept, engines can judge one
  late input differently, each [by its own copy](mxl-io.md#reading-by-index).
  Those that fail more ticks of it than the engine on air can diverge, leave
  and [join again](commit-and-withhold.md#bad-ticks-and-carried-state).
- **An engine hangs or a link breaks as the writing engine withdraws.** The next
  naming comes 1 s after the last, so the pause can last 1 to 2.5 s.
- **The new leader is lost while the old one leaves.** In a set of three, a
  leader that is told to stop hands the lead over and stands in no election
  after that. If the engine that took over is lost before the third one has
  every log entry the leaving one holds, no leader can be elected and no command
  commits. The output goes on where the two compute alike, and is dark while one
  of them holds an entry undecided. It ends once the lost engine is back on its
  store. If the third one has every entry, it is elected and commands go on. The
  leaving one stays up to 66 s after its stop signal, 186 s where it waits at
  [the gate](departures.md#the-gate). After that nothing is written in either
  case until the lost engine is back with its store; without it the set
  [restarts empty](replication.md#restart-empty), without the commands. Do not
  replace its pod to end this.
- **One engine down and the clocks of the rest apart.** No majority of clocks
  agrees, and nothing is written until they do or the engine is back.
  `MfdkClockSpareLost` fires [before that](verification.md#two-voters-apart),
  while every engine still runs. A time daemon that lengthens its poll interval,
  some up to half an hour, can let two nodes drift several ms apart: set a
  fixed short interval.
- **Merged audio as another engine takes over.** The merge takes a page of
  1024 samples from one engine that wrote it from its first sample on. Where
  an engine takes over in the middle of a page and the other one stops at
  once, the merged output can lack the rest of that page, up to about 21 ms at
  48 kHz, although an engine wrote every tick.
- **A tick no engine wrote.** A reader of an output merged in order can also
  miss the next grain.

## Commands

- **A majority of voters restarts with empty stores.** Every command since the
  start is gone, and `MfdkRestartedEmpty` fires. Send them again.
- **After a stall.** One slow voter makes commands take about 100 ms longer for
  2 s; two stalls within ten minutes keep it so while both lie in that time.
  `MfdkApplyLeadAtCap` fires where it lasts.
- **A command moved after it came late.** It applies after commands accepted
  later, unless a later `set` of the same key replaced it.
- **A command that takes effect or is undone at once.** After decisions that
  contradicted every engine, each computes its commands again from its log, and
  the content can jump as the output returns.
- **No answer.** A command can commit though its answer was lost. Send it again
  with the same `Idempotency-Key`, which counts for
  [15 minutes, or less under many commands](commands.md#admission).
- **A slow disk under a singleton.** Its commands wait for the disk, its
  output does not. See [its journal](reducer.md#a-singletons-journal).
- **An answer that no longer holds.** A command that crashes most engines is
  taken back, also where one engine had already
  [answered it](faults.md#the-leaders-verdict).
- **Two clients cancel one NMOS activation.** The second can be told 500 though
  the activation is cancelled. Read `/staged`.
- **An NMOS cancel sent to an engine that lags.** An engine whose log does not
  hold the activation yet answers 200 and cancels nothing. Send it to the
  address the Device [lists](nmos.md#connection-api), and read `/staged` there.
- **Two clients change one NMOS port at once.** Each PATCH takes the port's
  staged state as a whole, so the later one can undo a field, or the
  activation, of the [other](nmos.md#connection-api), which was answered 200.
  Read `/staged` and `/active` afterwards.
- **During an update.** A command only the new version knows answers 409 until
  the last old engine is gone.

## Operation

- **A function in C.** Only the example is packaged as an image:
  [no tool](../reference/c-abi.md#image) writes the lock a C function needs
  to start.
- **Less redundancy while an engine is away.** Until a replaced or repaired
  engine is back, the set survives one fault less. Of two engines the one left
  is compared with nothing.
- **An engine that leaves and joins again.** A late command, a command taken
  back or a bad read can leave one engine with another state, and a fault can
  [halt one alone](faults.md#an-engine-that-faults-alone); it exits 75 and
  takes the set's state. If it repeats, `MfdkReplicaRejoining` fires. Where
  `replica.diverged` in its log has a `fault_stage`, the function's own code
  faults there; else look for a slow or overloaded node.
- **An input that comes late on one node.** An engine that keeps state and
  missed a read its peers made leaves and joins again, which takes a start of
  the process and the join. After more than 10 times in 10 minutes the
  kubelet's restart back-off, up to 5 minutes, comes on top. Keep the node's
  load down, or install anew with a larger `timing.raiseMs`, up to which the
  set can wait longer for its inputs.
- **An engine that hangs in its start after a rejoin.** The startup probe does
  not run again where an engine rejoins in its container, and `/livez` answers
  200 until the engine's supervisor runs. A hook of an extension ends the start
  at its [deadline](extensions.md#hooks); another call that never returns does
  not. The engine then serves no metrics and `MfdkDown` fires. Delete its pod
  while [every other voter is ready](runtime.md#an-unready-pod).
- **A cut link between two engines with a witness.** Where state is kept, one of
  them writes and the other waits until the link is back.
- **A voter stopped again right after its container restarted.** If it restarted
  in place after it had left, and the leader has not heard from it since, its
  second departure is [not granted](departures.md#a-start-on-the-store-it-departed-with).
  It ends without one, at most 66 s after its
  [wait at the gate](departures.md#the-gate) has run out.
- **A lost node.** Its engine is replaced only once the node is
  [removed from the cluster](runtime.md#a-lost-node).
- **Pods deleted directly, node shutdown, eviction by the kubelet.** The
  disruption budget covers [none of them](departures.md#the-gate), so they can
  take the majority. An evicted engine also waits at most 66 s for another to
  take the only good state; past that the state is lost.
- **A node that stops draining container logs.** An engine or a witness there can
  wait as it writes a log line. Its `/livez` then answers 503, and the kubelet
  restarts the container though the function did not fail.
- **Host stalls.** An engine that falls further behind than its
  [catch-up budget](scheduler.md#a-ticks-instants) exits 75 and joins again. The
  budget is one tick for video and data and two for audio, and at least as many
  as cover 10 ms. A standstill of the budget and one tick more is enough: two
  ticks of video at up to 100 ticks a second, 11 ms at 1 ms ticks. The engine
  is then away for a start of the process and the join. After more than 10
  times in 10 minutes, rejoins for any other cause included, the kubelet's
  restart back-off, up to 5 minutes, comes on top. A stall once a minute is at
  the edge of that. While one of three voters is
  away, a stall of another one leaves no majority: the output can miss ticks for
  about as long, or, if the stalled engine exits, until it is back. If every
  engine that has the memory exits, the memory
  [begins anew](commit-and-withhold.md#no-engine-with-a-memory); the commands stay.
  Engines on one machine can stall at once: run them on separate nodes, with
  their CPU reserved. On a virtual machine its host can also stop a CPU, which
  neither a reserved CPU nor real-time priority prevents. Measured on one type
  of machine: about 30 ms once a minute, longer than the budget at 1 ms ticks.
  An overcommitted host stops them more often and for longer, up to seconds: a
  singleton then writes runs of invalid grains, where a program without a
  deadline writes them late. The node's steal time shows such stalls. In a set a function too slow for its tick
  leaves the same way, with `mfdk_tick_load_ratio` near 1; a singleton stays
  and writes its fill.
- **Lateness past the allowance.** Inputs and contact get at most
  `timing.raiseMs` more time than at the start. Past it an input that comes
  later is replaced by its fill, a tick whose contact comes later is withheld,
  and `MfdkMarginCeiling` fires. Remove the cause, or install anew with a larger
  value, which interrupts the output and loses the commands.
- **A switch to a flow of another format.** An input that an output takes its
  geometry from keeps the old format in a set until the leader entered the new
  one, and its reads of the new flow fail. The leader looks every 100 ms, once the
  engines read the new flow, and enters the format at least 50 ms ahead: about
  0.2 s after the switch. Where the flow it leaves changed its own format right
  before the switch was accepted, the new flow can be refused as long, even in
  the format in use.
- **An input without a flow at 25p or 24p.** Its
  [absent floor](verification.md#margin-floor) of two periods can need more than
  MXL's default history of 200 ms. A first start with another input there then
  exits 78, `history_short`, or a flow connected later is refused. Set the longer
  [history](../reference/check.md#history) before the install.
- **Engines far apart.** A dial to a peer has 250 ms, so voters further apart
  than that do not connect. A new engine hears nobody while DNS still gives the
  address of the one it replaced.
  Long before that the contact window is too short: an engine needs 4 ms plus
  the round trip and the lateness of a report, the largest
  `mfdk_peer_rtt_seconds` to an engine and `mfdk_contact_send_jitter_seconds`
  on it. The window starts at 6 ms and rises by `timing.raiseMs`, 1 ms by
  default, and at 100 video ticks a second it is never above 7.75 ms. With the
  defaults keep the round trip between engines below about 3 ms.
- **A refused start while names do not resolve.** An engine of a set that finds
  a cause to refuse its start while it looks up a peer's name exits only once
  the lookup ends, 10 s where the name server does not answer. Until then it
  logs no cause.
- **State kept, and short ticks.** A function that keeps state and offers a set
  runs no video, data or event tick below 12 ms, so none at 100 frames a second.
  Depth 1 is refused for the tick, depth 2 for the state
  ([admission](../reference/descriptor.md#admission)), also where it is installed as a
  singleton. Audio is not affected. Offer only the singleton, or keep no state,
  and declare depth 2.
- **A process killed while it creates a flow.** The folder `.mxl-tmp-...` it was
  building stays in the MXL domain with the memory taken so far, up to that of
  the whole flow, and each such kill adds one. Neither the MFDK nor libmxl's
  garbage collection removes it. Delete the folder once no process creates a
  flow there.
- **NMOS takes no credentials.** Whoever reaches the port
  [can switch ports](nmos.md#connection-api).
- **Crashes outside MFDK's threads.** A crash on a thread the function or a
  library started is [not recorded](faults.md#recording-a-crash), so it can
  repeat on every engine.

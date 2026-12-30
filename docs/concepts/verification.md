# Verification and observations

A replica writes output only while its clock is verified, its content
matches the others', and the set agrees on its timing. The code is in
`mfdk-replica`: `contact` (the clock guard, the reports), `verify` (unit
hashes and verdicts), `observe` (the timing, liveness and clock rules
and the state they build), and `withhold` (what an unverified clock does
to a tick); the windows and the step detector are in `mfdk-time`.

```mermaid
flowchart LR
    R[engine reports] --> CG{clock within g<br/>of a majority?}
    CG -- no --> WH[withhold every tick]
    CG -- yes --> H[hash each unit]
    H --> L[leader: verdict per unit]
    L -- minority differs --> UV[UnitVerdict: diverged]
    R --> O[leader: requirements, votes]
    O --> T[Timing]
    O --> IL[InputLiveness]
    O --> IH[InputHistory, InputFlow]
    O --> CV[ClockVerdict]
```

## The clock guard

Each report and its echo give four timestamps: the report's send time,
its arrival, the echo's send time and the echo's arrival. A voter keeps
the last 128 such exchanges per peer and takes the offset from the one of
lowest round trip. A peer counts as within g when that offset plus its
one-way delay, half the round trip, is at most g. What is compared is
the TAI clock itself, so a node whose kernel holds another TAI offset
shows here as one whole seconds away.

A voter's clock is verified while, in every set of its configuration, a
majority, itself included, is within g of it among the voters it does
not hold silent. Two voters within g of a third are within 2g of each
other, the bound the fence holds to. A tick decided while the clock is
not verified is withheld, and the voter withdraws. The report carries
the result, and the leader's [E](commands.md#stamping) counts a peer's
processed end only while the peer reports its clock verified and is not
[judged out](#clock-verdicts).

### Two voters apart

Two voters more than g apart do not verify each other, and both can still
be verified by the others:

```text
three voters, g = 6 ms

  0 ---- 3 ms ---- 1 ---- 3.1 ms ---- 2     0 and 2: 6.1 ms apart
  all three verified; without 1, neither 0 nor 2 has a majority:
  nothing is written
```

So a set of three engines, or of two and a witness, has no spare then:
the next voter that stops, also in a roll, can stop the output. Each voter
exports `mfdk_clock_peer_verified` per peer, by the rule above, and
`MfdkClockSpareLost` fires once at least n - 1 of the n voters have half
of their peers or more outside. For three voters that is one such pair,
for five it takes four voters with two peers outside each.

`mfdk_clock_offset_seconds` alone does not tell: it leaves out the one-way
delay, so a pair can be outside with an offset just below g.
When the alert fires:

1. Find the pairs: `mfdk_clock_peer_verified == 0`, by `pod` and `peer`.
2. Measure the clock of each voter's node against one and the same time
   server. The offset a node's own time daemon reports does not show the
   error: it is measured against the servers that daemon follows.
3. Mend the clock of the node that is off. Where every clock is right, the
   network delays one direction more than the other: compare
   `mfdk_peer_rtt_seconds`.
4. Until the alert clears, do not stop a voter that both of a pair verify.
   The [roll gate](../reference/chart.md#roll-gate) refuses an upgrade that
   takes one, in a set of any size. In a set of three, a voter of the pair
   itself can go: the other two verify each other.
5. If an upgrade cannot wait, set `mfdk.rollGate.skipOnce` to the chart
   version you install. It skips every check of the gate. In a set of three
   the output then stops while the voter between the pair is replaced; in a
   set of five or seven with one pair apart it goes on.

### Steps

A scheduler, the tick thread in hard-rt and the clock thread in
soft-rt, reads the TAI clock between two reads of `CLOCK_MONOTONIC_RAW`,
which no time daemon slews, at each wake, and `Watch` compares each reading with the previous one
(`Steps::wake`). A step is a jump of TAI against the monotonic clock
past the allowance, `min(tau, g/2)`, plus the wider of the two
brackets. Every scheduler counts its steps in `ClockSteps`, a
singleton's at the g its descriptor declares, and the runtime logs the
count as it grows.

A voter, engine or witness, also reads its clock each time it takes its
contact core: before it decides a tick and before it builds a report
(`Contact::wake`). There a step is TAI moving more than `g/2` in all
against the monotonic clock since the last reading or since the oldest
exchange the clock is verified with, half of both brackets counted in, so
jumps too small to be a step add up to one. An exchange counts for 1 s, in
which the clocks drift apart by far less. A reading whose bracket is wider
than `g/2` cannot tell: it is taken again, four times at most, and the
clock is not verified until a narrower one is taken.

```text
scheduler wake --step, count n--> ClockSteps --> decider: Contact::clock_step
decider, verified again at TAI r --release n at r--> ClockSteps
lane: tick k whose earliest commit is before r, or any before the
      release --> withheld(clock)
```

A step fences a replica's ticks. Its decider takes the step before it
decides a tick, and withholds every tick whose earliest commit,
`due + K`, comes before the voter is verified again, however late the
tick is decided; once verified, it releases the fence, and a tick whose
earliest commit is at or after the release commits as before. The lane
reports such a tick withheld with the reason `Clock`, and writes no
commit for it from the count on, also not one the decider answered
before it took the step. A step counts from the scheduler's next wake
after it; a pull host's function thread commits between its clock
thread's wakes, so a tick it commits after the step and before that wake
is not fenced. On a step, `Contact::clock_step` drops every exchange the
voter holds, and its reports carry the step instant; each peer drops the
exchanges measured across it. The voter stays unverified until fresh
exchanges place it again, so a step that leaves its clock more than g
from every peer keeps its ticks fenced for as long as the offset lasts.
An echo of a report the voter sent before its step is no exchange, and
neither is a peer's report sent before it received the report it echoes.

After a backward step no tick is computed twice: the next tick to
compute stays the next one, and each sleep of the hosts lasts a tick
period at most. A sleep reads TAI when it starts and sleeps the time
left, at most a period, on `CLOCK_MONOTONIC`, which a step does not
move, so a step before or during a sleep lengthens it past neither. The
scheduler idles a period at a time until the clock reaches that tick's
due time again. After a forward step the ticks it jumped are due at once
and computed in order, within the catch-up budget: a replica withholds
each with the reason `Clock`, late or not, and a singleton writes each
by its lateness. Beyond the budget a replica stops as `Beyond` and a
singleton resumes at the newest due tick ([scheduler](scheduler.md)).

### Clock verdicts

The leader, an engine or a witness, judges every voter's clock, its own
and the witness's included, and enters what it finds as a `ClockVerdict`
(`observe::ClockJudge`). It measures each against its own clock by the
exchanges above; a voter it holds silent, or with fewer than 128
exchanges since a clock step on either side, is not measured.

```mermaid
stateDiagram-v2
    [*] --> counted
    counted --> out: off the median by more than max(g, 4 MAD)
    out --> counted: within g of the median, or its ground is gone
```

A clock is off only if it is so wherever within its one-way delay each
offset lies, the median's included, so a delay alone judges none out.
With delays above about g/2 to most voters none may be judged at all;
each voter's own check still runs. A clock is within g by the rule of
that check: its distance from the median plus its own one-way delay is
at most g, whatever the others' delays. So a lone engine beside the
witness is cleared once it verifies itself, however late the other
engine returns. Between the two bounds nothing is entered. A cause also has to hold for
1 s, over which the leader takes its turns without a gap of 1 s; a new
leader starts that count again.

- **Out**: only while the voters measured within g of the median and not
  judged out are a strict majority of every set of the configuration. So
  a verdict never takes a majority out, two voters never judge each
  other, and at two engines and a witness one voter at most is out.
- **Cleared**: once the voter is within g of the median with a strict
  majority; once the configuration no longer names it; or once the voters
  not judged out are no strict majority any more, as after others left.
- A voter judged out that is not measured stays out.

The leader reads the committed verdicts from its state, so it repeats
none, and enters one that did not commit again after another 1 s; until
it commits, its voter counts as out for the majority above. While a
voter is judged out its processed end does not count in another voter's
E, and a naming the leader enters leaves it out. The leader's own
processed end counts in its E by the same two rules, or while no other
engine's does, or, once it has built its state, while no other engine
that has built its own counts. A verdict changes no vote and withholds
no tick; the voter's own check of its clock does that.

The leader logs each verdict it sees committed as `clock.verdict`, and
`/replicas` gives the voters judged out as `clockOut`
([observability](../reference/observability.md)).

## Unit hashes

The merge switches members at a grain or a page, so each replica hashes
that unit with XXH3-64 and reports its hash and entry fingerprint.

| essence | hashed per unit |
|---|---|
| video | the header and 32 lines drawn by the instance seed and the index; the whole grain for the first grain of each TAI second |
| audio | the page's sample bit patterns, channels interleaved per sample |
| data, events | the header and the first `maxBytes` (default 4096) of the slot, which the writer zeroes before each write |

The next whole grain reveals a difference only if it persists until
then. A change to unsampled lines in a single frame can go undetected.
Use `verify: full` to hash every video grain in full.

A grain is numbered by its tick and an audio page by its page
index, so a tick longer than a page that completes two reports two
units. A peer's hash of a unit counts once the peer committed the tick
that completes it, the tick that holds the unit's last sample.

A replica's verifier thread hashes what it committed, off RT, read back
from its own member flows (`mfdk-runtime`'s `verifier`):

```text
lane --committed tick--> supervisor --tick--> verifier
verifier --reads its member flows--> verify::{video, audio, data}
         --UnitRecord--> Contact::record_unit --> reports to peers
```

A grain is hashed once its tick is committed; one written INVALID does
not read and records nothing. An audio page is hashed once the tick
that holds its last sample is committed, and only when every tick that
holds one of its samples was: a withheld tick wrote zeros. A unit is
read again after it is hashed, and the hash is dropped when the read
fails: the writer reopened the grain slot, or reached the samples a
ring on, while it was hashed. The header fields hashed are the grain's
index and length, and the instance seed is the first eight bytes of the
instance's config hash, alike on every replica of the set.
`verify: full` on a video output hashes every grain whole.

Both committed and shadow units carry the entry fingerprint of the
tick that completes the unit. It is zero for an empty tick. Otherwise
it is XXH3-64 over the commands the [reducer](reducer.md) applied,
in order, each encoded as the little-endian log index (eight bytes)
and position in the batch (four bytes). A batch can apply in parts.
The runtime retains the last 256 ticks that applied commands. It skips
a unit whose fingerprint has expired.

An L2 output is not hashed: its replicas compute alike, not bit for
bit, so it records no unit and no verdict judges it. Once the lane
finds another writer of an output's member flow, no more units of that
output are recorded. A member flow that does not read back is logged
and not hashed, and the process runs on. The output then records no
unit of a committed tick on this replica, so while the replica has not
withdrawn the leader gives no unit verdict on that output for the whole
set, and outside shadow no hash of that output resumes the replica. The
supervisor queues committed ticks for the verifier, at most the ticks
of as many units as a report carries, and never waits on it. It counts
each tick it could not queue and logs the count at most once a second,
`<n>` the ticks since the record before, as `verifier.behind`:
`<n> committed ticks not hashed: the verifier fell behind`.

### Verdicts

The leader waits for a unit report from each active engine on the
current key. Withdrawn engines take no part. With a [baseline](commit-and-withhold.md),
the leader compares only reports with the baseline's entry fingerprint.
A strict majority of those reports wins. Otherwise the baseline hash
wins and the leader logs `replica.no_majority_hash`.

The `UnitVerdict` lists the engines that agree and names those that
disagree. A separate flag says whether the winners form a strict
majority of all configured engines. On commit, a named replica
diverges and withholds until resync if the flag is set. Otherwise it
withdraws and can [resume](#resume), but not on a naming from before the
verdict. Until then its ticks count as other content than any peer's, with a
state or without: it commits one only where every other engine withheld it,
holds it at a later rank or is silent. A verdict that first verifies
an engine is committed even if it names nobody.

**Two engines with a baseline.** The flag is always set. If both report the same
fingerprint but different hashes, neither hash wins outright. The
baseline breaks the tie. The other engine diverges on commit.

**No baseline.** A strict majority of all configured engines must
agree on both fingerprint and hash. With two engines a disagreement
then yields no verdict.

### Resume

Each tick a withdrawn replica decides that completes a unit started
after its last withheld tick ended, it compares its hash of that unit
with those of the peers that committed the tick. Equal to every one on a
whole unit, it resumes: it commits from the next tick it decides, also
in the middle of an audio page. Different from one, it diverges only
when the peers it compared with agree with each other and are a strict
majority of the configured engines, or, in a set of two engines, when
the one is the baseline in force at that unit and a committed verdict
agreed with it. In shadow, an engine of a function that carries state
diverges from one peer alone too, if that one is not withdrawn: what is
on air is the set's. Short of that it stays withdrawn, and no equal unit
resumes it in the same comparison: a single peer that is itself wrong,
while the others are withdrawn, diverges nobody. An engine without a
state that differs from one not withdrawn then counts as if a verdict
had [named it](#verdicts), since no verdict names a withdrawn engine.
One such engine is enough, also where several withdrawn ones agree
against it. A sampled video hash never decides. The verifier hashes a
unit only after its tick is committed, so the replica keeps the unit
with the peers it saw committing the tick, and compares it each time it
records a hash or folds a report, against the records of those peers and
of any seen committing it since, until it decides. A peer's status of
the tick may have left its reports by then. A unit the replica recorded
sampled is dropped. A withdrawn replica commits a tick only through on
evidence, which is what it then hashes.

A replica in shadow withholds every tick, and a withheld tick is
written INVALID or as zeros, so its bytes never reach the member flows
the verifier reads back. While the replica is in shadow its unit hashes
therefore run on the tick thread: the lane shows each such tick to the
fence before it writes it, and the fence hashes what `process` computed
with the verifier's sampling and units (`verifier::Shadow`), so a
shadow unit's hash equals the one the verifier records for the same
bytes committed. It does so only for a tick shadow alone withholds:
not halted, departed, named at, diverged, degraded, suspect, held with
a digest other than that of a lost comparison, mismatched, late or fenced
by a clock step. The decider
records each hash as the replica's own unit, which resumes it as above.

```text
lane --withheld in shadow--> Fence::withheld --> Shadow, tick thread
  --UnitRecord--> decider --> Contact::record_shadow_unit --> compare
```

These hashes are the replica's own and in no report: a hash of a tick
it withheld takes part in no verdict, before it resumes or after. Up
to as many as a report carries are kept, those of the units it awaits
first: with every one kept of an awaited unit, a newer one is not.
Under `verify: full` every grain withheld in shadow is
hashed whole on the tick thread. A unit the ring from the fence to the
decider has no room for is not recorded, and is logged as
`replica.shadow_unrecorded`:
`<n> units withheld in shadow not recorded: ring full`.

A voter whose outputs are all L2 has no hash to resume on. A naming
may never put it first. If it withdraws while its key is in force and
it has not diverged, it enters shadow. It leaves shadow unverified
after withholding a whole unit on every output. Each unit must be
computed entirely in shadow after the join completes, with state built,
the log applied through the known commit and the voter's key in force.
A skipped tick invalidates the page it falls in. A class-3 hand-off
starts the join again. The voter commits from the
tick after it leaves shadow.
A class-3 voter that [missed a tick](commit-and-withhold.md#bad-ticks-and-carried-state)
since it joined diverges there instead, once a peer commits whose state it
can take.

Each time the supervisor looks at the lane, every 10 ms, it logs
`replica.withdrawal`, `withdrawn` or `resumed`, when the replica withdrew or
resumed since its last look; a withdrawal and a resume between two
looks log nothing.

## Timing

M, w, g and D hold one value per set. Each engine reports what it
requires:

| value | required by one engine |
|---|---|
| w | `2p + p99.99 round trip + p99.99 period lateness + 2 ms` |
| g | the g its descriptor declares, `clock: {guardMs}` |
| M | the largest p99.99 of `readable_at - T(j+1)` over its inputs, each over its own arrivals, plus 2 ms |

A clock farther than g from a majority leaves its engine unverified; it
raises no g. The p99.99 values look back over 300 s, from 10 000
samples. An input's arrivals are also kept for at least 11 000 times
its period rounded down to the ns (`Window::keeping`): an input arriving
fewer than 10 000 times in 270 s still counts as measured, with 1 000
arrivals to spare for the rounding, the jitter of the times arrivals are
recorded at, and arrivals never recorded. At 25p each arrival counts for
440 s to 489 s. An input's arrivals count in 1 ms buckets up to 64 ms
and in 32 buckets per doubling from there, up to 4.096 s; an input later
than that requires a margin no timing meets.

The arrival observer (`mfdk-runtime`'s `arrivals`) polls the heads of
a process's inputs about every millisecond, off RT, on a libmxl
instance of its own, in every profile. An index arrives when it first meets the policy
the lane reads its input by: a video grain once all its slices are
valid, a data grain once one is, samples once the head has passed them.
libmxl records the time of a discrete flow's newest write after it
stores the head and the grain's header, so a grain is timed by that
record as the poll after the one that found it arrived reads it: the
time of the commit that completed the grain, or of a later one. libmxl
records no write time for a continuous flow, so each tick end an audio
input's head passed is timed by a clock read after the poll read the
head, late by at most the poll period: a 1 ms sleep, the poll, and the
thread's wake-up. Every index the head passed between two polls is
timed, each by the newest write or the clock read. The lateness is
signed: an index written before its end, by a writer ahead of the
clock, is timed below 0. Every profile exports each input's least
lateness per window, its commit window
([observability](../reference/observability.md)); a replica also takes
the lateness, from 0, into the margin it requires.

```text
poll p --grain i arrived---------> poll p + 1: newest write - T(i + 1)
poll p --head passed tick end e--> clock after the head read - T(e)
       --> mfdk_input_commit_lateness_min_seconds, every profile
       --> Contact::record_arrival --> M required, in the reports
```

The leader enters the first timing from the floor, w from the table and
g and M from the descriptor. It takes the requirements in the order of
what they add to the lead, `w + 2g + M`, least first, and raises at once
to every w, g and M the set's [compute and guard
checks](runtime.md#compute-and-guard-checks) still allow on top of those
taken. One they do not allow is cut short or refused and sets
`mfdk_replica_raise_capped`; the engine runs on at the value in force
and every other raise enters. A value is lowered only
after the requirement stayed below it for 300 s, never below the
floor, and M by at most the catch-up budget less one tick an entry,
each step after its own 300 s ([Scheduler](scheduler.md)). While an
engine voter is not heard, no lower w or M is entered: the lowering is
due again after another 300 s
([Evidence](commit-and-withhold.md#evidence)). D is
`min(10 ms, tau - w)` for video and data and 10 ms for audio. A tick
first looked at past its hold is withheld, so for video and data w stays
at or below `tau - 2.25 ms`, which leaves D at least 2.25 ms at any rate. An
engine that requires a longer w gets that much, and
`mfdk_replica_raise_capped` is 1 meanwhile. The lead cap is
`max(50 ms, c + w + 2g + M + tau)` with `c = 4 ms`; the entry carries it
in whole ticks, at least two. A `Timing` entry applies from its apply
point once the voter holds it in time.

### Margin floor

Under `margin: auto` the margin of an input read from output U is at
least `W_U + 2g + J_w + 2 ms`, plus U's tolerance when U's merge is
ordered. W_U is U's write lateness and J_w the write jitter.

The leader computes each input's floor from the definition its
committed `InputFlow` entry carries, so every replica reads one value:
W_U is that definition's `urn:x-mfdk:write-lateness-ns` tag, signed.
U's tolerance is 20 ms, half the skew budget the chart gives every
[merged output](../reference/chart.md#merged-outputs) taken in order.
It counts unless the definition's
`urn:x-mfdk:ordered-merge` tag is `false`, as for an output merged by
first arrival and for a singleton's. The latencies of a mirror between
nodes and of publishing the merge are U's to cover in the raise
allowance its W carries. Where the entry carries its digest alone, or the definition no
tag, the floor is the input's `floorMs`, else two input periods and at
least 12 ms. Either is less the input's content offset in input periods.

An input whose flow is absent when the first start's wait ends, as one
connected later over [IS-05](nmos.md#connection-api) is, counts towards
the starting margin at its absent floor: its `floorMs`, else the larger
of two input periods and what the flow of a replicated generator needs,
at the domain's own rate, block and depth and the default raise
allowance. With a guard of 6 ms that is 53.2 ms for audio, whose merge is
ordered, 40 ms at 50p and 80 ms at 25p. The outputs publish that margin
for the instance's life, so they are as much later as it exceeds what the
inputs that were there need. A continuous input's content offset is not
taken off, as its flow's rate is not known. At 25p and 24p the floor can need
a longer [history](../reference/check.md#history) than MXL's default of
200 ms: on that one a start with another input there can exit 78,
`history_short`, and a flow connected later can be refused for it.

When an `InputFlow` commits, the leader enters a timing that raises M
to the largest floor of the flow each input reads and those scheduled
after it, up to the raise allowance. A flow another replaced counts no
more from the replacement's apply point.
The rest is refused, and counted in
`mfdk_replica_raise_refused_total{field="margin_ceiling"}` and
`mfdk_replica_raise_capped`, in a set only for a floor from the tag. A lowering
of M after 300 s below the requirement stops at these floors, and a
floor at the M in force cancels it.

The raise is a [`Timing`](#timing) entry. An engine that does not hold
it by its apply deadline holds it unresolved: its ticks from the apply
point on are [degraded](commit-and-withhold.md#one-tick) by that entry,
so none it read by the lower margin is committed beside one read by the
higher.

For example, raising M from 4 to 6 ms moves the read from 4 to 6 ms
after tick end on both [hosts](scheduler.md#threads-and-rings) from
the change's apply tick. With other terms fixed, the minimum stamping
lead rises by 2 ms. The leader already allows for pending raises
when [stamping](runtime.md#replicas). The flow's
`urn:x-mfdk:earliest-commit-ns` tag keeps its starting value.

## Inputs

Each engine reports which inputs it reads, one bit per input. The leader
counts the engines whose report it holds from a voter it does not hold
silent, directly or relayed one hop, so a report counts by its arrival
on the leader's clock, never by the sender's. In a set of three this is
every engine a majority hears; in a larger set an engine that one voter
relays counts too. An input goes down once more than half of the
engines of every set report it unreadable, and up once more than half
report it readable; an engine not heard counts neither way, so the
survivor of two engines decides alone. The vote holds 50 ms in whole
ticks, at least two, before the leader enters `InputLiveness`. From its
apply point the input's fill is state.

A set's first start whose wait for an input's flow ended without one takes
no vote on it: slot 0 enters the input down before the first timing entry,
so every engine reads its fill as state from the first tick on.

An input goes up for the whole set at one tick, but each engine reads its
first grain once the flow is readable on its own node. An engine with a
memory that reads later than the one on air misses those reads: it
withholds, takes that engine's state and rejoins with exit 75. The output
goes on from the engine on air meanwhile.

Each activation of the input, also one to the flow it already reads,
makes the vote hold anew. From where the leader's entries would apply at
or after the activation until the clock reaches it, no vote counts: the
engines still report the flow the input leaves, which says nothing of
the one it reads next.

Engines also report each input's readable history, `(grainCount - 1)`
grains of its flow, and a digest of its flow definition, with the apply
point of the activation it read them under. The leader enters, from the
records of the engines it counts that were read under the activation in
force at the entry's apply point:

- `InputHistory`, the least history over the engines, when it differs
  from the one in force at the entry's apply point;
- `InputFlow`, the digest more than half of the counted engines report,
  when it differs from the last committed digest. The digest leaves the
  flow id and the tags out, so the same digest is entered again when
  either changed in the leader's own definition, as for an upstream that
  went from a singleton to a replicated output. An engine counted
  without a record of the input counts against every digest.

```mermaid
flowchart LR
    E1[engine: digest A] --> L{more than half<br/>of the engines?}
    E2[engine: digest A] --> L
    E3[engine: digest B] --> L
    L -- no --> N[nothing entered]
    L -- "yes: A" --> O{leader's own<br/>flow is A?}
    O -- yes --> W["InputFlow A + definition"]
    O -- no --> D[InputFlow A, digest alone]
    W --> R[replica: own digest A?]
    D --> R
```

At each tick's apply deadline the reducer reads the input state in force
at the tick's start, judges a newly committed flow, and pushes each input
whose state or flow changed to the tick thread before it covers the tick.
A committed digest is judged until a definition of it judges it, and that
judgment holds until another digest is committed:

```text
refused flow             -> Absent, each refused flow logged as input.refused
InputLiveness down       -> Filled(fill)
otherwise                -> Live
```

A singleton is a log of one. It enters the same observations from what
its own arrival observer sees, as a set of one engine would, with no quorum
to wait for. It enters them as it
[reduces a tick](reducer.md#when-a-tick-is-reduced), to apply at that tick,
so a change in what it sees reaches `process` with the next tick it
reduces. Until then an input it lost still reads live, and its reads
fail. The log is the [singleton's journal](reducer.md#a-singletons-journal):
a container restart replays it.

No replica fetches a definition it lacks. A replica compares the
committed digest with its own flow's: one that reads another flow does
not read the input the set reads. The flow applies from the entry's
apply point, so a tick reads the flow in force at its start. What a
replica makes of the committed flow, `accept` and a followed geometry
among it, is in [MXL I/O](mxl-io.md#committed-flows).

Live reduction and [join replay](joins.md#in-the-runtime) both check
the committed readable history against `M + d + C + catchup * tau +
50 ms - E_up`. The check uses the margin in force, the input offset,
the compute and catch-up budgets, a 50 ms reserve and the upstream's
signed earliest commit (zero if unknown). Only the first start exits
with `history_short`. A later shortfall makes that input absent until
it fits again. The other inputs keep running.

The committed observations and clock verdicts are part of the state
snapshot.

## The admission check

`Admission::check_jitter` takes the wake jitter J measured where the
function runs into the latency bound `C + J`; `Admission::check` takes
it as zero.

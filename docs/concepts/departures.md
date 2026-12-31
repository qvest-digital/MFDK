# Departures

A voter that gets SIGTERM leaves its set through a hand-over: it hands
the leadership over first if it leads and a successor is there, then a
`Departure` entry names the point A it writes until. The others'
content continues from A without a splice. `mfdk-replica`'s `depart`
module holds the classification, the departure's steps and the
hand-over by silence; the contact core holds the gate.

## The sequence

```mermaid
stateDiagram-v2
    [*] --> Classify: SIGTERM
    Classify --> Leave: stop, all departing
    Classify --> HandOver: leads, a successor there
    Classify --> Wait: follows, leads alone, or unknown and no peer produces
    HandOver --> Wait: another leads, or no successor left
    Wait --> HandOver: leads, a successor there
    Wait --> Write: its Departure committed
    Write --> Leave: A plus the skew budget passed
    HandOver --> Leave: past the bound
    Wait --> Leave: past the bound
    Leave --> [*]: writers released, exit 0
```

A successor is an engine voter of the newest configuration, not held
silent, that neither departs nor reports itself diverged
(`Contact::successor`). A diverged leader, and a witness where no such
engine stays, [hand over to a departing one
too](#the-hand-over-by-silence). `Drain` returns the step for each
instant: `HandOver`, `Wait` (unready, the departure reported in the
contact reports), `Write { until: A }`, or `Leave`, naming the step a
deadline cut short. A voter whose own `Departure` committed withholds
every tick from A, or from when it learnt of the commit if that was
later, for the skew budget, so the merge reads it as skipped from there.

Once its writers are released, however it came to leave, an engine sends
one last contact report and then none: it decides no tick, while its
process still joins its other threads. The others then hold it silent, so
a tick that needs [evidence](commit-and-withhold.md#evidence) does not
wait for that.

## Classes

The API read that classifies a departure has 500 ms (`CLASSIFY_BUDGET`).
The StatefulSet controller deletes the first pod of a roll before it
writes the update revision to the status, so while
`status.observedGeneration` is below `metadata.generation` the voter
reads again every 50 ms, unless it stops: a status taken early would
make the roll an eviction, which has no gate. All departing, from the
contact reports, overrides any answer but a stop or a roll; without an
answer by then the class is
all departing or `Unknown`. A StatefulSet the API no longer has was
deleted, a stop, also where its pods were orphaned to run on: one of
them evicted then leaves without handing over. An `Unknown` departure looks again at each step until
its `Departure` committed: once every other engine reports a
departure, classed neither roll nor resync, it is all departing and leaves, so a stop whose SIGTERMs land farther apart
than the budget does not wait out the gate. A `Roll` stays gated,
whatever its peers report.

| class | from | gate | hands over | asks for a `Departure` |
|---|---|---|---|---|
| stop | `spec.replicas` 0, StatefulSet or instance deleting or gone | no | no | no |
| roll | revision not the StatefulSet's update revision, ordinal below `spec.replicas` | yes | yes | yes |
| all departing | every other engine voter reports departing, none of them for a roll or a resync | no | no | no |
| scale-in | ordinal at or above `spec.replicas` | no | yes | yes, then the voter is removed |
| eviction | any other API answer: eviction, drain, node shutdown | no | yes | yes |
| unknown | no API answer within the budget | yes | if another engine produces | yes |
| resync | a diverged engine beside a donor, not a signal ([replication](replication.md#restart-empty)) | yes | by silence, as diverged | yes, then it exits 75 |

A witness classifies against its own StatefulSet of one replica or
none, so it never scales in. A committed scale-in `Departure` puts its
voter in `Contact::leaving`, which the leader passes to
`membership::next` to remove voters in pairs. The voter stays there once
removed, for as long as the voter holding the list runs, so no leader
adds it back as a learner though `MFDK_PEERS` still names it. Once an
unknown `Departure` committed, the leader reads `spec.replicas` as the
classifier does, again while the API does not answer, and puts the
voter there too when its slot is at or above it: otherwise a scale-in
the API missed at SIGTERM would stay outstanding and hold every later
gated `Departure`. One read is in flight at a time, across turns, and a
turn takes its answer once it came, so a slow API holds up no
membership change.

## The gate

A departing voter reports `departing` with its class and whether it
waits at the gate, in the direct part of its report. The leader stamps a
`Departure` at its floor, the earliest apply point the set can make, for
each request `Contact::grant` passes:

```text
ungated request ----------------------------------------> Departure
gated request --(none outstanding, for a resync no
                 gated one but an overdue resync;
                 a roll or unknown:
                 every voter of the newest configuration
                 in contact; a resync: the voters heard
                 without it a majority of every set, a
                 donor commits, every other engine heard,
                 built, not filling, and committing,
                 withdrawn, diverged, withholding for its
                 key alone, or away for its own resync
                 for over 120 s)-------------------------> one Departure:
                                                          witness first,
                                                          then lowest id
the leader's own, gated or not, while another voter
asks or its Departure is outstanding -------------------> waits
a resync while a voter departs for another cause -------> not asking
the last engine of sound state beside a diverged one ---> not asking
```

The last engine whose state is sound waits for the resync that takes this
state: at its gate up to the gate's bound, and in an eviction, which has
no gate, up to the end of its drain, 66 s. Past that it leaves, and the
set stays dark if no resync was done. A decision on a late command can
diverge an engine that holds it [unresolved](commit-and-withhold.md), so
that one counts as sound again only once it processed a tick with the
decision. The same holds for an engine whose reports could not show the
command, as where its log fell behind and brings the command and the
decision at once.

A `Departure` is outstanding while the configuration still names
its voter and the leader's log holds it, the leader stamped it in this
term, or the voter reports it committed. A rolled voter leaves the
configuration only once its replacement is swapped in, so the next roll
waits for the replacement, unless the voter itself
[starts again on its store](#a-start-on-the-store-it-departed-with). It
waits for an evicted voter's replacement in the same way: at 2 + W the
witness's StatefulSet and the engines' each roll on their own, and the
evicted engine is in contact until it left.

An evicted leader without a successor waits too, for the replacement of
a voter whose `Departure` is outstanding: at 2 + W the two engines would
otherwise take the state with them. It waits up to the end of its drain,
66 s.

An eviction takes no gate, so the gate does not keep a voter from
leaving while a rolled one is away. For an eviction through the API the
PodDisruptionBudget does: it covers engines and witness together, counts
no pod being deleted as healthy, and admits an eviction only while a
majority stays. It does not cover a pod deleted directly, a node
shutdown or an eviction by the kubelet, and the disruption controller
learns of a delete a moment after it.

Which old-revision pods a Parallel StatefulSet roll deletes first
depends on Kubernetes. From 1.37, with the feature gate
`MaxUnavailableStatefulSet` on, its phase 1 deletes every one that is
not available. With the feature gate off the roll goes from the highest
slot down, one pod at a time. On 1.35 and 1.36 with it on, the roll
deletes none while a pod of the set is unavailable. The departures' gate
keeps the deletes of phase 1 from taking two voters at once. The chart's
roll gate holds an upgrade until the engines not yet available, ready
for less than their `minReadySeconds`, leave a majority of the voters up
when they go at once, with the witness when it rolls too. The gate sees
an engine ready only from its own first poll, so every upgrade that
rolls engines waits at least `minReadySeconds` and one poll, and one
begun right after an install or a whole-set restart waits for the set to
settle. When every voter rolls, the leader has no successor: it leads
on, passes the others' rolls first and keeps the log going for their
replacements, and the first replacement to join takes the leadership
over.

| bound | value | applies to |
|---|---|---|
| `T_GATE` | 120 s | a gated wait, and how long a resync waits for the return of one that left for its own before it |
| grace less `DRAIN` and 10 s | 660 s at a 736 s grace | a roll at 2 + W: the witness's gated wait, and an engine's whose wait finds the witness out of contact at `T_gate` |
| drain (`depart::DRAIN`) | 66 s: up to 60 s from one [switch point](commit-and-withhold.md#where-a-key-can-switch) of the outputs to the next, and 6 s for the hand-over | everything after the gate, or after SIGTERM without one |

Past its gate bound a voter reports its departure ungated, which the
leader stamps at once, but for a voter that is
[back unheard](#a-start-on-the-store-it-departed-with), and
`Drain::timed_out` reports `departure_gate_timeout`.

## A start on the store it departed with

A departure ends with the process that asked for it. A container
restarted in place starts on a store whose log holds its own committed
`Departure`. The new process does not depart, so it drops the entry and
runs as after a kill: it replays its log and commits the ticks after. The
others never stopped counting it for the `Departure`: they stop on its
silence and count it again once they hear it.

The `Departure` stops being outstanding, and the voter can be granted
another, once a voter hears the new process report a commit index at or
past the entry and either no departure of its own, only a resync, which a
process asks for on its own, or a departure whose `Departure` has not
committed: the new process got a SIGTERM before that voter heard it
back. A report of the process that departed does not read so: before its
commit index reaches the entry it lies below it, and from then on it
reports its `Departure` committed. One whose log passed the entry by a
snapshot never learned of it: it still writes and asks, and can be
granted another as well. A leader that stamped the entry in its current
term grants another only once it heard a report of the voter with no
departure or only a resync.

## The hand-over by silence

openraft 0.9.26 has no leader transfer. While a successor is there a
departing leader appends nothing, and once a successor in contact
matches its last log index, it turns its heartbeats and its own
election off. An engine whose log is as new as the leader's can then
win the election; at 2 + W the witness may win first and hand over
again. A witness that leads hands over the same way once a successor
caught up, and so does a diverged engine leader beside an engine that
commits ([replication](replication.md#restart-empty)). Its successor may
be an engine that departs, while the log holds no `Departure` of it: an
engine that resyncs takes the leader's state, so a sound one has to lead.

openraft draws a voter's election timeout once, as its process starts, so
the same voter campaigns first each time. Were the first two both
diverged, or one diverged and one the witness, they would hand the lead to
each other for good, and no leader would stay to stamp a `Departure`: the
witness stamps none at all. So a diverged engine beside an engine that
commits keeps its election off for 4.2 s from each new leader it learns
of. That is a sixth longer than the bound of a silence below, 3.6 s: where
the engine that commits does not campaign either, the silence of a
diverged leader ends first, at the latest after one more change of leader,
and it leads on and stamps. The election goes on again past that: a sound
engine whose log is behind cannot win.

A departing engine whose state is sound has to lead where no other sound
engine stays, so that a diverged engine or a replacement can take its
state. It turns its election on again, also after it handed over, and a
witness that leads hands over to it. It grants the others' resyncs before
it departs itself. Its election goes off again once a sound engine that
stays is back, or while it hears no majority of the voters.

Without a successor a departing leader leads on, appending
and stamping, and its quorum gate keeps running.

```mermaid
sequenceDiagram
    participant L as departing leader
    participant E as engine voter
    L->>L: Exchange::hand_over: nothing appended
    L->>E: entries up to its last index
    E-->>L: matched at its last index
    L->>L: heartbeats and election off (Silence)
    Note over E: election timeout, 300 to 600 ms
    E->>L: vote request of a new term
    E->>E: leads; grants and stamps L's Departure
```

`Silence` runs on the contact thread beside the quorum gate, which
leaves the heartbeats to it while a hand-over runs. Its heartbeats come
back on once another voter leads, or once no successor is left, one held
silent counting as gone, until one catches up again. A silence that no
other leader ended within six election timeouts at their longest (6 x
`election_timeout_max`, 3.6 s) ends too, the election on again: a
follower campaigns at most two after the last message from a leader,
openraft's leader lease and an election timeout, and two later again
once it saw a greater log in a lost campaign, so a successor's first
campaign comes within four; the fifth covers a second campaign after one
lost to a lease or a split vote, and the sixth the vote's round trip and
a late timer. Then the leader leads on,
appending, for as long before it hands over anew, so a successor that
never campaigns leaves the set led.

A departing leader with no successor left also turns its election back
on. A successor that lost a campaign while the leader was silent holds
a newer term. Once the leader holds it silent, the leader appends
again, and the successor may miss those entries. Back in contact, it
deposes the leader and cannot win on its older log. The deposed leader
campaigns again, so a voter with the newest log wins, and it hands over
once the successor caught up.

```text
leads, a successor caught up --> silent: heartbeats and election off
silent, another leads        --> heartbeats on, election stays off
leads, no successor left     --> heartbeats on, election on
follows, the last sound one  --> election on
follows, no longer the last  --> election off again
silent for a hand-over       --> heartbeats and election on, leads on
diverged, a new leader       --> election off for 7/6 of a hand-over
```

## In the runtime

An engine's main thread and the witness's take SIGTERM and start the
departure with `depart::begin`, then take a step with `depart::drive`
every 10 ms (engine) or 100 ms (witness) until `Leave`:

```text
SIGTERM
  report departing, unclassified
  read the API: classify on its answer, or from contact once
  CLASSIFY_BUDGET passed
  each step: leads? the Departure, others in contact? a successor?
    HandOver          Exchange::hand_over; an engine stays ready
    Wait, Write       an engine turns unready, and stays so
    Leave             an engine stops the lane, releases its writers;
                      the witness stops its log; exit 0
```

The leader's turn stamps every `Departure` the gate grants
(`Leader::depart`), and its membership turn passes `Contact::leaving` to
`membership::next`. While a voter scaled in is still a voter, the voter
count it steps towards is the configuration's less those voters, at most
`MFDK_ENGINES`, so they are removed. Once they are out, `MFDK_ENGINES`
holds again: other learners that caught up and report the set's config
hash are promoted towards it, the voters removed never are. A set scaled
from 5 to 3 stays at 3 while it has no such learner.

`mfdk_replica::kube` reads the pod's StatefulSet from the API server
named by `KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT`, with
the service account's token and CA (`MFDK_SERVICE_ACCOUNT` names
another directory), and `MFDK_NAMESPACE`, `MFDK_STATEFULSET`,
`MFDK_POD_NAME` for the ordinal and `MFDK_REVISION`. Deleting is the
StatefulSet's `deletionTimestamp`. Without `KUBERNETES_SERVICE_HOST`
there is no answer, and the class comes from contact.

| bound | value |
|---|---|
| grace (`depart::grace`) | the gate and `DRAIN`, plus 10 s: 196 s at N, 736 s at 2 + W, the pod's `terminationGracePeriodSeconds` |
| skew budget (`timing::SKEW_NS`) | 40 ms; 0 for the witness |
| the release after `Leave` | `MARGIN`, 10 s, ending 1 s before the grace counted from the signal at the latest; past it `_exit(0)` with a termination message |

A `Leave` that a deadline cut short exits 0 with a termination message
naming the step; a release past its bound names that step as well.

While a ready engine of another compatibility key could follow it, the
last ready engine of the key named last gets its `Departure` only once
the log holds a naming of that other key. It waits up to 1 s
(`leader::HOLD`) for one that is built and neither diverged nor departing
but not ready, which it may be for a few ticks after a stall; one not
heard for 0.5 s no longer counts. No `Departure` applies before
the outputs switched to the key named last
([Version mismatch](commit-and-withhold.md#version-mismatch)).

## The pod a revert left behind

When a failed upgrade is reverted, the StatefulSet's current and update
revisions are equal again, and a pod still on the failed revision that
never turned ready can stay in a set. Kubernetes 1.37 replaces it by
itself; a singleton's is replaced on 1.36 too. At 2 + W the engine that
leads within its quorum removes it (`kube::Remedy`, every 5 s):

```text
each StatefulSet, engines' and witness's, currentRevision == updateRevision
  each pod <set>-<ordinal> below spec.replicas
    on another revision, no deletionTimestamp, not ready
      since T_DEL (30 s) on the monotonic clock, as this leader judged it
        read the set and the pod again, still so with the same uid
          DELETE with preconditions.uid, the pod's own grace
```

In a forward roll the two revisions differ, so it deletes nothing, and
a pod still starting on the update revision is never judged. A voter
that does not lead within its quorum forgets what it judged, and a new
leader starts its `T_DEL` anew; so does a StatefulSet whose reads failed
in a turn, while the other set is still judged. Each request reads the
service account token anew, as the kubelet rotates it, and has 10 s to
answer; the errors are logged as `remedy.api` as they change. The chart grants the
pods get and delete only at 2 + W, for the engines' two pods and the
witness's one.

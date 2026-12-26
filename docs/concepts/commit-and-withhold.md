# Commit and withhold

Every engine replica computes every tick of every output and decides on
its own whether to commit it or withhold it. The replicas must never
commit one tick with different content. The code is in `mfdk-replica`:
`withhold` (the decision per tick), `contact` (statuses and evidence),
`baseline` (the rank order), `leader` and `decide` (the leader's turn
and its decisions), and `answer` (the client's answer).

## One tick

A tick of an output has a start, an end and a due time. K, D and w are
the durations of [A tick's instants](scheduler.md#a-ticks-instants);
D and w are those of the [timing](verification.md#timing) in force at
the tick's start.

```text
commit no earlier than   due + K
commit bound             due + K + D
end of the hold          due + K + D + w
```

```mermaid
stateDiagram-v2
  [*] --> fenced
  fenced --> committed: passed, nothing degraded, not withdrawn
  fenced --> held: passed, degraded or withdrawn
  fenced --> withheld: commit bound reached
  held --> committed: evidence from every other engine replica
  held --> withheld: other content committed, or committed on this one's silence
  held --> withheld: end of the hold
  committed --> [*]
  withheld --> [*]
```

A tick is degraded by an input read that failed, an input that [repeats
a grain](mxl-io.md#input-state-and-source), an entry held unresolved or
still awaited past its apply deadline, a peer in contact that left an
apply point up to the tick unlisted while the replica's log lacks what it
left out, an entry the replica decided a tick without, or a command `reduce`
[faulted on](faults.md#retrying-past-an-undecided-fault) that awaits its
verdict. Its digest names what [it was read
with](contact.md#a-decision-on-ticks-already-read) and the replica's key:
replicas of one key that read it alike compute equal digests, and replicas
of two keys never do, since an entry one lacks can be the naming that parts
them. A tick first looked at past its commit bound is withheld even if it
passed the fence: the bound is what the other replicas count on. A tick
whose result is suspect, or whose output lacks its writer, never commits
through.

The sequence of one tick on replica R, degraded alike on R and L, with
Q stalled:

```mermaid
sequenceDiagram
  participant R
  participant L
  participant Q
  Note over R,Q: due + K: R and L passed the fence, entry e unresolved on both
  R->>L: report, status held, digest d
  L->>R: report, status held, digest d
  Note over Q: stalled: no report for w + D + min(M, 2 ms), the last sent before end - w
  R->>L: report: Q silent, sent at or after due
  L->>R: report: Q silent, sent at or after due
  Note over R: L holds with digest d, Q silent by a majority
  Note over R: commit through, counting Q's silence
  R->>L: report, status committed, silence Q
  Note over Q: resumes, reads committed on its silence
  Note over Q: withholds the tick, withdraws
```

## Bad ticks and carried state

A tick is bad when a read of it failed or repeated a grain, an entry it
needs was unresolved, its result is suspect, it ran without the denormal
mode, or it was read before the engine installed a snapshot. A function
that carries state from tick to tick (class-3) keeps what a bad tick
took. Its next ticks read what the peers read, and have the same digest,
but can have other content: a digest covers what a tick read, not the
state it ran on.

```mermaid
stateDiagram-v2
    [*] --> commits
    commits --> doubt: withheld a bad tick,<br/>or one a peer committed<br/>under another digest
    doubt --> doubt: hears no better engine:<br/>commits through by rank alone
    doubt --> shadow: saw a peer commit
    shadow --> doubt: hears no better engine
    shadow --> commits: a whole unit equal,<br/>or a new naming puts it first
    shadow --> diverged: a whole unit differs<br/>from the one on air
    diverged --> shadow: takes the set's state
    doubt --> commits: a new naming puts it first
```

A class-3 engine that withheld a bad tick counts its state as in doubt
(`Contact::missed`). So does one that withheld a tick for any other cause,
such as lateness, once a report shows it committed under another digest,
or once the tick left the reports and neither a peer told that it
committed it alike nor every other engine that it withheld it: an engine
that was cut off cannot know what the others committed meanwhile.
So does one that took a state from a donor and has not compared a unit yet.
Until it resumes, it holds its ticks under a digest no peer has
(`Contact::apart`), so no peer's commit is evidence for its own, nor its
commit for a peer's. A tick it had already [reported held](#evidence)
before it knew of the bad one carries the digest a peer may have committed
it on, so the engine withholds that one.

The state on air is the set's. The engines in doubt come back with it:

- Beside a peer that commits, an engine in doubt goes into
  [shadow](joins.md#shadow) and compares the first whole unit begun after
  the bad tick. Equal, it commits again. Different, it diverges, also where
  that peer is the only one that commits, and takes that peer's state as a
  [joiner](joins.md#a-class-3-join) does, one engine at a time. For that it
  [exits 75](replication.md#restart-empty) and its container starts again,
  so a repair takes a start of the process and the join. The kubelet backs
  off a container that restarts often.
- With every state in doubt, one engine commits by its rank, at equal ranks
  the lowest id. The content can jump there. It keeps its state unless
  every engine it hears missed a read; then it
  [resets it](#a-reset-of-the-memory) first.
  The next naming puts that engine first, which ends its doubt, and the
  others then take its state.
- An engine in shadow over a doubt commits by its rank again once it hears
  no better engine (`Contact::shadowed`): none that reports a tick
  committed, and none whose state is not in doubt. One of another key, one
  that departs or one whose clock is not verified cannot commit and is no
  better engine. If the engine on air
  stops, the output is dark until its silence counts, not until a naming.

What this costs: an engine with a right state stays out until the first
whole unit too, up to 1 s for video hashed whole once a second. Reads missed
more often than that keep an engine out, since no unit is whole.

A naming resumes the engine it puts first without a comparison. A class-3
engine withdrawn when a naming that puts another first applies is therefore
in doubt too. A naming an engine knew before it took a state never resumes
it.

A naming is stamped while no engine is heard committing, and one can
resume on a unit before it applies, or commit unheard by the leader. The
class-3 engine named first then stays out, as if it had learned the naming
late, where it hears that engine commit (`Contact::leaves_naming`): it
resumes on a unit, or at a later naming. While its own state is in doubt,
that holds beside an engine that told it committed a tick the one named first
withheld too, also by its rank alone, since others resume on that one's
units. The newest report of an engine not
held silent can trail the tick by `2 (w + D + min(M, 2 ms) + g)`, and counts
up to that.

A commit by rank can also be under way, unheard, as the naming applies. The
engine named first therefore resumes only once it passed the fence for the
tick, since it hears nobody while it is cut off, and each engine it hears told
what became of every tick it withheld (`Contact::withheld_untold`). One that
replays its log decides no tick, so it is not waited for. The engine named
first waits up to the bound of each tick. A tick it held already as the naming applied can
still go to another, so that one resumes it only by committing through.

Two engines can lose the link between them while both reach the witness.
Each report relays the `own` of every voter its sender hears
([`heard`](contact.md)), so the leader and the engine named first
learn from the witness that the other one commits. For a class-3 function
both heed it:

```mermaid
flowchart LR
  E2[engine on air] -- "report" --> W[witness]
  W -- "heard: processed, not withdrawn" --> E1[engine withdrawn]
  E1 --> L["leads: names no engine that does not commit"]
  E1 --> F["named first: stays out"]
```

The withdrawn engine then stays out until the link is back, or until the
other one withdraws or stops and a naming follows. Only a word that came
holds a naming back: without one the leader names as if nobody commits.
No second engine goes on air by that. While the witness is stopped neither
engine passes the fence, and while its reports do not reach the leader the
leader does not. For the engine named first a relayed `processed` counts as
far behind the tick as a direct one.

A class-1 engine carries nothing, so its next tick is right again: it
withholds the bad tick and commits through on equal digests after it.

A tick the runtime withholds itself, done after its bound or computed
without its params or the denormal mode, is not handed to the fence. The
next tick that is names the end of the newest bad tick before it, and an
engine that never decided that one counts it as withheld. An engine that
carries state is withdrawn from the first such tick on, so a naming of another
that applied since puts it in doubt, and reports the ticks withheld, as one its
fence finds late (`withhold::passed_over`): another can have committed one from
its own state on this one's silence. Before it decides the next tick it
compares them with the newest reports, and is in doubt where a peer committed
one on another digest, or where one's time has passed and an engine did not
tell what it did with it. A run of such ticks longer than about three holds,
90 ticks of 1 ms, puts the state in doubt whatever the reports tell: they no
longer list its oldest ticks.

The comparison needs a hash. An engine of a class-3 function whose outputs
are all L2 has none, so after a bad tick it always diverges and takes the
state of a peer that commits.

Known limits, in which a class-3 set can still commit a tick with two
contents, until a unit is compared:

- A naming resumes the engine it puts first unverified. One that does not
  hear the engine that commits, over a link that loses reports, nor learns
  of it from another voter, commits beside it.
- The engine on air misses a read just as another resumes on a unit from
  before it. The other commits beside it until a report tells it of that
  tick, and is in doubt again then.
- An output of L2 alone has no comparison that ends such a split.

A tick the engine on air misses a read of needs the word of every other
engine. One in contact that decides the tick too late, as it is taking a
state, leaves that tick dark. Reads missed faster than a repair cost such
ticks.

A command that commits past its apply deadline at the only engine that
writes, while the other engine hangs, keeps the output dark until the hang
ends: the leader decides such a command only once every engine it hears
processed past it.

A state that holds garbage, such as a filter fed a grain that went bad
while it was read, is carried on where an engine resets no more within the
60 s, or where a tick from a missed read was committed: it leaves the output
as fast as the function forgets its input.

### A reset of the memory

A misread is a withheld tick that the engine may have computed otherwise
than the set did:

| The tick was computed from | A misread |
|---|---|
| a grain that went bad while it was read | always |
| anything, and `process` returned `Suspect`, such as for a device error | always |
| a read that failed or repeated a grain, in a tick the [runtime withheld itself](#bad-ticks-and-carried-state) | always |
| a read that failed or repeated a grain, and a peer committed the tick on another digest | yes |
| the same, and a peer committed it on the same digest | no: both filled the gap alike |
| the same, and every other engine withheld it, or a majority held it silent since before the fence | no: the tick was never on air |
| the same, and an engine never told what it did with the tick | yes: it may have committed it |

A tick computed without a command that `reduce` faulted on counts as one from a
failed read.

An engine whose state holds one tells its peers so in the digest of its ticks.
While one engine heard has a state without a misread, no engine resets. When
none has, the engine about to go on air, by its rank or by a naming, starts
again from the initial signal state, the `Default` of the function
(`Contact::ask_reset`):

```text
tick        T-1       T                R-1      R          R+1 ...
engine 1    misread   would commit:    withheld initial    commits by
            withheld  withheld, asks            state,     its rank
                      for a reset               commits
engine 2    misread   withheld         withheld shadow,    first whole unit
            withheld                            sees the   differs: takes
                                                commit     engine 1's state
```

- R is the next tick the engine's reducer steps, which the tick thread has
  not begun. The swap is that of a [restart
  empty](reducer.md#restart-empty).
- The engine withholds every tick before R, and no naming or equal unit
  resumes it until then. So no peer can resume on a unit of the old state.
- From R on it still commits by its rank alone, and the others take its
  state. Two engines that reset at one tick compute equal units and need no
  transfer. An engine that reset and then sees a better one commit takes
  that one's state. At ticks of 1 ms engines can go on air from resets a
  few ticks apart before one hears that another committed, so the content can
  jump once per engine that resets, all within
  `2 (w + D + min(M, 2 ms) + g)`.
- A naming that applied by R says nothing of the state from R on, so it
  resumes no engine that reset. A later one does.
- The commands keep their effect, those applied before R too: they are in
  the product state, which the log decides and a reset does not touch. Lost
  is what `process` gathered in the signal state: the gain of a limiter, the
  pictures of a delay, a held picture.

The output is dark from T until R, or until the engine that commits first
reaches its own R: 3 ticks at 50 ticks a second and about 45 ms at 1 ms
ticks in the simulator, with M 10, w 8 and g 6 ms.

An engine resets at most once in 60 s. In between it goes on air with the
state it has, as if a peer had one without a misread. So where reads are
missed all the time the output does not pause again and again: an operator
sees one `replica.memory_reset` and one step of
`mfdk_replica_memory_resets_total` a minute per engine at most, and between
them content that holds the fills of the missed reads.

### No engine with a memory

An engine that starts, also again on its own store, has no memory: it takes
the set's from an engine that has one. Once the last such engine is gone, or
the processes of all start again at once, no engine can hand a memory over. An
engine without one then starts from the initial signal state, as in a reset
(`Contact::ask_first`), after 1 s, at any tick rate, in which

- it heard of no engine with a memory, of any key, directly or through another
  voter, nor of one that [replays a copy](joins.md) of it; and
- a majority of the voters heard it.

It counts as an engine in doubt: one commits, by its rank, and the others take
its state. An engine of a key the set does not run then can also be first: the
leader names its key ([Handing the output back](#handing-the-output-back)). A
`Restart` still to apply gives a whole new
[group](replication.md#restart-empty) its memory instead.

An engine that stands still or is cut off for less than 1 s keeps its memory.
After longer its memory may be replaced: it hears another commit, stays out and
takes that one's state.

## Evidence

A held tick commits through once every other engine voter of each set
of every configuration [in force](contact.md#the-fence) for it gave
evidence: also one that left and may have committed the tick before. A
voter gives evidence when it:

- withheld the tick;
- holds the tick at a lower rank, or, for an engine whose state is
  [in doubt](#bad-ticks-and-carried-state), at the same rank under a
  higher id;
- holds or committed it with an equal digest;
- is silent: a majority of every such set, this voter included, held it
  silent in reports sent at or after the tick's due time, and none of
  them received a report it sent at or after the tick's fence point, the
  tick's end less w.

That a voter withheld or holds the tick counts only in a report that
echoes one this voter sent at or after the tick's fence point. A replica
whose clock runs ahead withholds a tick long before that point, and may
restart on a right clock and commit it. Over a link that carries reports
one way only, a status is therefore no evidence.

A voter that committed the tick with another digest, or committed it
through counting this voter's silence, makes it withhold. A voter's own
view of a peer's silence is not enough: cut off from that peer alone, it
would commit through content the peer committed differently. The
simulation's cut-link case commits a conflict when silence counts on one
view.

A replica that passed [the fence](contact.md#the-fence) for a tick is
therefore never counted silent for it: it may have committed the tick,
though no report says so. When a replica is lost while the others hold
their ticks degraded, they withhold those due within `w + M` of its last
report that it did not report itself, M the margin in force.

Both rules hold for one process of a replica, and assume one thing of
the next one, which the contact core does not enforce: it decides no tick
that the process before it committed, held or withheld past the tick's
fence point until the others stopped holding it,
`w + M + K + D + w + 2g` after that point; K is one tick at depth 2. Back
earlier, it could commit clean a tick the others count as withheld, or
withhold one the process before committed, which the others count as
evidence. The runtime's first tick is due at least 50 ms after its start,
which keeps this unless the clock was set back in between.

A voter that does not know yet that a change of w or M committed decides
by the values before it. After such a change the later due time and the
earlier fence point count for a voter's silence, until that voter reports
that it follows the change: its log committed the entry, and it holds
nothing up to it unresolved. Of the timings before a snapshot a replica
knows the largest values, which the snapshot carries, and counts by those.
A replica that has such a change only listed, or is told that entries its
log may lack are left out, counts no silence from there on.

The leader therefore enters a lower w or M only while it hears every
engine voter. If an engine stops for good right after a lowering, before
it reported that it follows it, the others count its silence by the old
values until it is replaced. When M fell by more than `D + w`, that
silence comes too late for a tick, and the others withhold every tick
that needs it, the degraded ones, until then. Clean ticks commit.

Ticks are decided in order. While one waits for evidence, the replica
already reports the later ones held that it would hold in their turn:
past `due + K` and before their commit bound, past the fence, and degraded or
due while it is withdrawn. A tick shorter than a report's round trip
would otherwise queue up behind the ones before it until it is late. A
held tick commits through or not at all, and keeps the digest and the
rank it was first held with, so a status reported ahead stays true. At
1 ms ticks an output has up to 31 statuses in the reports, in at most 16
runs. A tick is reported ahead only while every run fits, so it never
crowds out the status of the tick the others wait for.

Each report carries the sender's recent statuses in runs per output, and
the entries it holds unresolved; [Contact and the fence](contact.md) has
the fields.

## Withdrawal

A withheld tick withdraws the replica from that tick's start on, on
every output. So does a commit through that counted this replica's
silence, which it also withholds. Withdrawn, a replica commits only
through on evidence, and after a [bad tick](#bad-ticks-and-carried-state)
a class-3 one only by its rank. It resumes after a whole
[unit](verification.md#unit-hashes) that started past
its last withheld tick hashes equal to every peer that committed it
([verification](verification.md)), or where a committed rank order
names it.

## The rank order

The leader names the order in a `Baseline` entry, best first; rank 0 is
the baseline. The entry also carries the baseline's compatibility key
and the versions that key is built under (content, compute, derivation,
compared in that order).

```text
named:     in contact, clock verified, not excluded, state built
order:     not filling, then ready, then not diverged, then
           verified, then by id; verified: a committed verdict agreed
           with this incarnation since a verdict last named it or it
           last reported its state unbuilt or diverged
first:     none named yet: a committing replica that reports a key,
           else the top named
           while the baseline commits: the baseline
           once it left, diverged, fell silent, or another replica
           committed through on its silence: the top committing
           replica, else the top named, among those whose hash
           equalled its own on the last unit the leader judged,
           unless it diverged, and none for a leader that judged no
           unit yet; with none such, no baseline: the leader judges
           by strict majority alone, and the engines of the first
           unit one agrees on are those the next baseline is named
           from
           once it stalled: the same; it stalled when it withheld for
           a cause from the apply point, or when a counted replica
           processed past the start bound while it committed nothing
           with none heard committing: the engine whose newest tick is
           committed all the same, by its rank, since any other
           stays out beside it; with none, and no other named: the
           baseline, named again unchanged, since only a naming newer
           than its withdrawal resumes a voter; one diverged or gone
           is never named again; from the third naming in a row that
           nobody commits after and with none on air by its rank, any
           other candidate, on base or not
held back: for a class-3 function, one of the same key that would put
           first an engine that does not commit, while a voter the
           leader hears relays that one it holds silent commits
hangs:     what it last processed lies more than a tick and
           2 (w + D + min(M, 2 ms) + g) behind the newest engine heard,
           though its reports go on; the leader counts it as silent then.
           A clock not verified or judged out sets no newest, nor does an
           engine that replays its log
apply at:  the floor the entry is stamped at; for each further naming in
           a row made while no engine heard commits, 1, 3, then 7 leads
           past it, so an engine slow to learn one learns the next in
           time; never before a naming logged earlier
P:         per output, the first switch point at or after the apply
           point
start:     the end of the first whole unit from P on every output,
           + D + w + L, checked for overflow
stalled:   withheld for a cause from the apply point, or the start
           bound processed by a counted replica while the baseline
           did not process its first unit from P; unlike E it counts
           unverified clocks, so it lapses with none verified too
naming:    on a change of order or key, or the baseline named again,
           one in flight until it is in force, or 1 s past its apply
           point, when it is known lost; one naming the baseline again
           counts as in force only then
```

A committed run counts as committed through on the baseline's silence
only once it reaches P, and only from a peer not held silent, so a
departed voter's last report renames nothing.

A naming counts for a replica once its own log committed it. One it knows
of otherwise, stored or listed in a peer's report, degrades every tick
from the naming's apply point on once the apply deadline passed, as any
entry does ([The apply deadline](contact.md#the-apply-deadline)): the
replica cannot tell which key such a tick is of. It then commits none
that a replica of another key commits.

A sole voter commits unnamed. A replica that learned an order past its
apply deadline ranks after every named one. A replica that reports no
compatibility key differs from none: it commits under a naming of any
key. It is named only in a set where no replica reports a key, so no
naming carries a key nobody computes under.

### Version mismatch

A replica whose compatibility key differs from the baseline's computes
nothing that commits: from the first switch point at or after the
naming's apply point, it withholds every tick. A switch point is a tick
start that is also a unit start on every output of the domain: every
grain, and with audio among them the first tick that starts a
[page](verification.md#unit-hashes), so the old key's last page and the
new key's first are whole. It decides each such tick as any other and
withholds it where it would commit. The key alone does not withdraw it,
since it computed under another key, not wrongly; every other cause
does. The leader counts it as not committing, and its unit hashes take
no part in a verdict.

```mermaid
stateDiagram-v2
  state "mismatched, withdrawn" as withdrawn
  [*] --> mismatched
  mismatched --> mismatched: a tick withheld for the key alone
  mismatched --> withdrawn: a tick withheld for any other cause
  mismatched --> committing: a naming of its key names it first
  withdrawn --> committing: a naming of its key, learned in time, names it first
  mismatched --> shadow: a naming of its key names another first
  withdrawn --> shadow: a naming of its key names another first
  shadow --> committing: a whole unit equal to the committed one
  shadow --> committing: no output hashed, a whole unit computed in shadow
  shadow --> committing: a later naming of its key, learned in time, names it first
```

A naming resumes a withdrawn replica only when it applies at or after
the start of the withdrawal. One withdrawn later, which happens only on
audio between the apply point and the first page boundary, stays
withdrawn, and the leader renames the baseline once it stalls.

Where ticks are shorter than the hold, a withdrawn replica's undecided
ticks queue up, each to the end of its hold, beside an engine that is not
silent and gives no evidence: one heard through another voter alone, one that
decides no tick yet, as it starts or replays its log, or one that hangs
(`Contact::hangs`). From the due time
of the tick the next naming applies at, it then withholds the ticks before
that one, whichever replica the naming puts first: that one decides the tick
in time, and hears what became of every tick it withheld.

The replica a naming of its key names first commits from each output's
switch point unverified: no replica of its key commits before it. Every
other replica that was mismatched until that naming proves a unit
before it commits.

The key the leader names:

```mermaid
flowchart TD
  T{"a ready replica at the roll's target revision, of another key and versions equal or higher?"}
  T -- "yes: two, or one in a set of two engines" --> N["name its top ready replica"]
  T -- no --> D{"the last ready replica of the baseline's key departs, and a ready one of another key stays?"}
  D -- yes --> P["name that key, of the highest versions if several"]
  D -- no --> B{"the baseline stalled or fell silent, no engine commits, and one of another key could?"}
  B -- yes --> G["name that key: the output goes back"]
  B -- no --> K{"a live voter carries the baseline's key and versions?"}
  K -- yes --> S["keep the baseline's key"]
  K -- "no, for 3 s" --> M["name the highest versions live"]
```

Each report carries a digest of the revision its sender's pod runs,
`MFDK_REVISION`. While the engines' keys differ, the engine that leads
reads the target, its StatefulSet's `status.updateRevision`, every 0.5 s
(`replica::follow_target`), and forgets it once the keys agree or it no
longer leads. The new key is named as soon as two of its replicas are
ready, or one in a set of two engines, so a naming of the new key is in
force before the last old-key replica leaves, whether the versions rose
or stayed equal: a change of a `key` value, the NMOS projection version
or the target triple raises none.

Without the target, outside a cluster or while the API does not answer
(`replica.target_unread` in the log), the old key stays until its last
ready replica departs.

As the last ready replica of the baseline's key departs, whatever the
cause, the output passes to a ready replica of another key, of any
revision and also of lower versions (`baseline::successor`): amid a
revert or a second roll, in a drain of the node of the only replica that
commits, and at the end of a roll back to lower versions. Of several
keys, one with two ready replicas goes first from three engines on. The
leader stamps that naming first and the `Departure` once its log holds
it:

```mermaid
sequenceDiagram
  participant N as new key, commits alone
  participant L as leader
  participant O as old key, withholds
  N->>L: departing
  L->>O: a naming of the old key, from switch point S
  L->>N: Departure, applying at S or later
  Note over N,O: N commits up to S, O from S on
```

S follows from the namings in the log (`Contact::switched`), so a new
leader grants no earlier than the one that named. With no ready replica
of another key the departure waits up to 1 s for one that may turn ready
again ([Departures](departures.md#in-the-runtime)), and not at all
without one.

### Handing the output back

The key named last can turn out to commit nothing: its replicas learned
the naming or a command too late, diverged, or are gone without a
`Departure`. Once the baseline stalled or fell silent and no engine
commits, the leader names the key of an engine that could
(`baseline::stand_in`), of any versions: one that stays before one that
departs, then the key with the most of them. The output misses the ticks
until that naming applies.

An update of a whole set changes the content once, at one switch point,
and leaves no gap. A revert after that changes it a second time. If the
replicas of the update's key commit nothing each time they are named, it
changes at each try. The output has a gap in these cases, with switch
points up to 320 ms apart:

| case | gap |
|---|---|
| the leader is lost around a naming | up to 1.1 s: 600 ms to the election, 100 ms to the next naming, 80 ms until it applies, 320 ms to the switch point |
| the only replica that commits crashes | up to 0.62 s: 300 ms until its silence shows, 320 ms to the switch point |
| the log of a replica falls behind for 400 ms around a naming | up to 0.2 s in simulated rolls |

A replica that diverged meanwhile takes the state of the set again by a
[resync](replication.md#restart-empty), also beside committing engines of
the other key.

Where no engine of another key could commit, the output stops until one
can. If no baseline is named and no live voter carried the key in force
for 3 s, the leader names the highest versions live.

### Where a key can switch

- Of an interlaced output a tick is one field, so the key can change
  between the two fields of a frame.
- With audio in the domain, blocks of B samples start on a page every
  `1024 / gcd(1024, B)` ticks. At 48 kHz that is every 64 ms for 48
  samples, 320 ms for 480, 960 and 1920, 9.4 s for 441, and 21.4 s for
  1001 and 2002. A departing replica that alone commits waits that long,
  and its [time to leave](departures.md) follows from it. A replicated
  instance with more than 60 s between two switch points
  (`depart::SWITCH_MAX`) is refused [at start](runtime.md).

### One content to a tick

Passing the output between keys adds no way to give a tick two contents,
in whatever order namings, departures, resyncs and elections come:

- The key of a tick follows from the log alone: the last naming that
  applies by the outputs' last switch point. Two replicas that hold the
  same namings find the same key, since rate and block of a domain with
  an output enter the [config hash](../reference/descriptor.md#digests-and-keys)
  and place the switch points. The replicas of any other key withhold the
  tick. So it does not matter which key a leader names, when, or whether
  the key named before still commits.
- A replica that lacks a naming holds each tick it could apply to as
  degraded. It commits none of them as equal to a tick of another key,
  since the digest of a degraded tick holds the replica's key, and by rank
  only one of two replicas commits.
- Each leader has the newest log of a majority, a diverged one and a
  departing one too, so a hand-over between them drops no naming that
  committed.
- A fresh incarnation takes the namings with the leader's snapshot. It
  commits after a naming that puts it first, or after a unit equal to
  that of each committing replica of its key.
- A late command that an engine in contact applied stands, since ticks
  with it may be committed, unless that engine diverged before the
  command's apply point and so withheld each of them. An engine that read
  past the apply point without a command that stands diverges, and
  withholds.

### Ready while withholding

A replica of another key than the baseline's is
[ready](runtime.md) though it writes nothing: otherwise the roll would
stop at the first replica it replaced, and the replicas of the old key
would turn not ready once the output passed to the new one. A tick
counts for it when the key alone withheld it (`withhold::for_key_alone`):

- its join was done by the tick's start;
- it would have committed the tick but for its key. A fresh replica of
  the new key is in shadow, where no unit of another key can be
  compared: there the tick counts when its inputs were read, its clock
  is verified, it was built before its commit bound, and a majority is
  in contact.

A tick withheld for any other cause does not count. So `/readyz` of a
replica in a roll says that it could take over, not that it writes;
`atClock` in `/delivering` and the `member` state in `/status` say
whether it writes. No time bounds this: after the hand-over the replicas
of the old key withhold until the roll replaces them, and only a ready
one can take the output back. With a limit, a revert after it would find
none. So a set whose leader cannot name a baseline stays ready too.

A replica of a function with signal state takes that state from a peer
of its own key. The first replica of a new key has none, so it is never
built and never ready, and the roll stops at it with the old key still
committing. If the engines of the old key are then lost, it starts from the
[initial state](#no-engine-with-a-memory) and the output passes to its key.

## The leader's turn

```mermaid
flowchart LR
  RX[received commands] --> Q[queue]
  Q --> T[turn]
  C[contact: E, floor, slack] --> T
  H[Hello digests from voters except reported witnesses, plus learners] --> T
  T -- "EnableCommands" --> LOG[log]
  T -- "Commands, at most 128 KiB each" --> LOG
  T -- "refused" --> A[answers]
```

The leader checks [which digests it can enable](commands.md#enabling-commands)
using the announcements from voters and learners. It excludes a witness
only once it has received its role report. The leader raises the contact
core's floor P from the estimate E, stamps commands and packs them into entries.
Without an estimate the queue waits, and so it does while a member or
learner the leader hears reports a config hash other than its own.
The receiving replica still enforces the [receipt deadline](commands.md#receipt).
After 2 s without both stamping and local admission it returns HTTP 503
`not_applied`. Retry with the same payload and `Idempotency-Key`.

A command is refused before the log when:

| refusal | condition |
| --- | --- |
| `idempotency_expired` | keyed, and received more than the retention less 60 s before E |
| `command_unavailable` | the digest is not enabled and lacks a [required announcement](commands.md#enabling-commands) this turn |
| `schedule_full` | the pending set has no room for it once E released what it passed |

## Decisions

Being withdrawn is no evidence: a withdrawn voter still commits through,
so only its status shows what it did with the tick. A voter keeps each
status in its reports until `2g` past the tick's hold end, giving each
output one run in turn, so a slow output's status is not crowded out by
a fast one's. A held tick keeps the digest it was held with.

An entry an engine voter holds unresolved stays out of that voter's
timeline. After a restart empty, a peer can still report indices from
the previous group. The leader waits until its own log has committed
the index before deciding it, so a report cannot settle a future entry.
While its log holds a fault's Void of a command of the entry that it has
not applied, it waits for the Void: a decision before would let the
voided command stand.

The leader decides each such entry once, in a `Decide` entry
with a verdict per command, once each command is decidable: some voter
applied it, its apply point is at or after the point a restamp gets, or
every engine voter in contact processed past its apply point. The log
holds at most one `Decide` per entry: the leader counts an entry decided
once its `Decide` is in the leader's log, committed or not, or handed to
it in the current term, since a second one would find the commands the
first moved as taken out and diverge every replica.

```text
applied by a voter that held it in time  -> stands
apply point at or after the restamp point -> stands
its lock released before it applied      -> void, activation_late
asked to be refused when late            -> void, command_late
a later `set` sets an overlapping key    -> void, superseded
restamped 3 times                        -> void, command_late
otherwise                                -> restamp at the earliest point a decision gets
```

A cancel is decided by its target instead, which a late command with a
pending cancel waits for: see [cancel and locks](commands.md#cancel-and-locks).

A voter that diverged before the command's apply point does not count as
one that applied it. It withheld every tick that holds the command, and
the command standing for it would diverge the sound engines that lack it.

A later command is one later in the leader's log that applies after the
late command's point, at or before the restamp point. Two keys overlap
when one is the other or a JSON Pointer prefix of it by whole segments.
Only a command declared `effect = set` counts; a `step` depends on
what it applies after and voids nothing. A command whose lock released
is never restamped: a command admitted since may set what it sets. A
restamped command
moves to its new apply point under the deciding entry, which the fence
holds like any other. The decision's commit settles the decided entry in
the contact core, except that one which restamps or voids a command
[degrades the ticks read before
it](contact.md#a-decision-on-ticks-already-read). A replica whose state a decision contradicts, a
command it applied restamped or voided, or one it held back past its
apply point standing, is diverged: the first tick it steps from that
state diverges its contact core, which withholds every tick until a
resync.

## Answers

The receiving replica answers a command once its apply point is final
there: at its commit if held in time, otherwise at the commit of the
decision on it. A restamped command waits for its new point. A decision
can revise an answer given in time while no replica holding the command
in time has applied it; once the receiving replica processed past the
apply point the answer stands. A client that waits for the output is
answered once the output flow consumers read holds the tick with the
apply point.

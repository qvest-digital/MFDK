# Contact and the fence

Every voter sends every other member of its configuration a contact
report each period p = 1 ms. The reports, not the log, decide whether a
voter may commit a tick and whether it knew an entry in time. The code
is in `mfdk-replica`: `report` (the codec), `contact` (the core),
`exchange` (its threads) and `quorum` (the quorum gate).
`crates/mfdk-sim` runs the core in a deterministic simulation.

## Threads

```mermaid
flowchart LR
  subgraph V[voter]
    O[owner] -- "stored, committed, configurations, floor" --> C
    C["contact thread, every p on CLOCK_TAI"] -- encode --> OUT[outbox per peer]
    IN[inbox per peer] -- "decode, fold" --> C
    R[openraft] -- "metrics: quorum ack" --> C
    C -- "heartbeats on or off" --> R
    IO[contact I/O thread] --- OUT
    IO --- IN
  end
  IO -- "TLS, contact listener" --> P[peers]
```

The contact thread wakes at each multiple of p on the TAI clock, and
sleeps no longer than p, so a step of that clock back does not stop its
reports. It folds the newest report from each peer, builds and encodes
one report per addressee, and runs the quorum gate. A newer report
replaces one not yet sent or folded. The thread does not allocate while
the core stays within its capacities: a configuration that fits a
report, 16 timings, 256 tick statuses, 4160 known entries and 1024 kept
ones. An entry stays listed until every counted voter reports a commit
index at or above it. An engine checks that at each tick it decides, the
witness at each wake. Once this voter applied an entry, or the leader
decided it, it moves from the known entries to the kept ones, which a
period reads only for a voter that lacks one. So a voter that is gone
makes neither the walk nor the report grow, and no more than 1024
entries are kept for it. A voter restarted on its store lists the
entries above its snapshot again, though some may be uncommitted. One
applying before the restart stays awaited until its commit is known,
degrading every tick meanwhile; it then counts as held in time if the
voter processed no tick since the restart, and as unresolved otherwise.
`tests/contact.rs` counts every allocation on it. If the contact thread
or the contact I/O thread ends before the exchange is dropped, the
process aborts.

The contact I/O thread runs the reports over TLS with client
certificates and the same `Hello` as the log's channels, on a listener
of its own. The peers and their contact addresses are fixed when the
exchange starts; reports from any other node are dropped. A write that
does not drain within the w in force drops the connection, and the next
report dials again. A dial has 5 s for the handshake and `Hello`, as
the acceptor gives it, and a peer is dialed again 100 ms after the last
dial ended. Each peer has a sender of its own, so a slow or unreachable
peer delays no other. A failed accept is tried again after 100 ms. A
peer that refused this voter's wire version is not dialed until its
backoff passed, on these connections and the log's alike.

Every engine and witness of every instance sends one report a period to
each peer, whatever the tick rate. Measured per voter over loopback, on
a shared virtual machine without real-time scheduling, an idle set:

| engines | sent | TCP segments | contact and contact I/O thread |
|---|---|---|---|
| 3 | 0.55 MB/s | 3200/s | 12 % of a core |
| 5 | 1.4 MB/s | 6600/s | 17 % of a core |

The contact core measures the round trip to each peer and how late each
period started. The histograms count in buckets of 50 us over the last
300 s. Reports leave from the contact I/O thread, so the hop to it is
part of the measured round trip and not of the period lateness.

## The report

| field | content |
|---|---|
| `from`, `process`, `seq`, `sent_at` | the sender, the number of its process (higher after each restart), its period counted from 1 in that process, its TAI send time |
| `echo` | the addressee's newest report the sender has: its `process` and `seq`, when it arrived, and the latest instant at which the sender held the addressee silent or counted it silent, which never falls; none until the sender's clock was verified once |
| `names` | how the sender's newest configuration names the addressee's slot: by the addressee's incarnation, as a voter or a learner; by another incarnation of the slot, as a voter in a half of a joint configuration that lost its majority as the sender heard it; or neither ([Replication](replication.md#restart-empty)) |
| `silent` | the voters the sender holds silent, not heard for w + D and up to 2 ms of M more, while its clock is verified; with each the latest send time of a report it received from it |
| `committed` | the sender's commit index |
| `config` | the newest configuration in the sender's log, both halves of a joint one, with its log id |
| `listed` | entries the sender stores above the addressee's commit index with an apply point before now + cap + w, and whether each changes the timing: at most 64, lowest apply point first |
| `unlisted_min` | the lowest apply point left out of a full listing, and the last entry left out of it |
| `unlisted_through` | the last entry up to which the sender cannot list every one above the addressee's commit index |
| `floor` | the highest stamping floor the sender has seen |
| `slack` | slack records since the sender's last period: per entry, once, its apply deadline less the instant the sender's log committed it |
| `own` | role (engine or witness), readiness, the w its measurements require, and an engine's processed end, whether a fault halts it, its p99.99 build time, and the start of its withdrawal |
| `heard` | the newest `own` of each voter the sender hears directly, relayed one hop |
| `status` | sender's status of its recent ticks per output, in at most 16 runs: held, committed or withheld, with digest, rank and the voters whose silence a commit through counted |
| `unresolved` | log indices of the entries sender holds unresolved: at most 64 |
| `standing` | what the restart rules read of the sender: its incarnation's start, group epoch, vote while it may vote by rule 4, whether its pod held a group epoch, whether it leads within its quorum and over a voter majority of the instance, and whether it is its group's Raft leader ([Replication](replication.md#restart-empty)) |
| `port` | the sender's newest record of one NMOS port, each port's in turn: what its [status monitor](nmos.md#in-a-set) judged, its counts and the set's totals as it holds them |

Every field has a fixed capacity. A report is at most 13 KiB: the
frame header of the log's channels, length and group epoch
([Replication](replication.md)), then postcard. A voter in a group
takes reports of its epoch and of replicas in no group; a replica in no
group takes every report. The restart rules use these reports to
identify peers, check their configuration and hear their votes.
A vote can set the frame epoch before the first log entry arrives.
The contact core takes a report only when its header and standing
both name the receiver's group and it carries a configuration.
A commit from that group still counts for catch-up after the peer
falls silent. A new group may never reach the old log's commit index.

## The fence

A voter R commits tick i, from T(i) to T(i+1) and due at due(i), only if
in every set of every configuration in force, a majority, R included,
echoed a report R sent at or after T(i+1) - w. An echo does not count
from a voter that held R silent at or after due(i) - g or that cannot
tell yet, nor from one that
names a configuration R's log does not hold yet, nor for a report R sent
before a step of its clock. Nor does an echo of a report of an earlier
process of R, which counted its reports from 1 as well.

```mermaid
sequenceDiagram
  participant R as voter R
  participant V as voter V
  R->>V: report process 2, seq 41, sent at t
  V->>R: report echoing process 2, seq 41, with when V last held R silent
  Note over R: V counts for a tick ending at or before t + w,<br/>unless V held R silent at or after due - g
```

In force for the tick are the newest configuration in R's log and each
earlier one, until a later one was known committed at
`T(i+1) - w - 2g`, with the largest w and g any timing of the set had.
What another voter's report names adds none: a voter whose log is stuck
holds up no one else. R has to be a voter in every set of those in
force: a voter that joins commits its first tick, and one that leaves its
last, while every other voter asks it for
[evidence](commit-and-withhold.md#evidence).

```text
  joint(old, new) stored    joint known committed    new known committed
          |                          |                       |
old  -----+--------------------------+---- w + 2g ---->|     |
joint     +--------------------------------------------------+-- w + 2g -->|
new                                  +-------------------------------------
```

R withholds the ticks that end within w + 2g after it took a snapshot,
since it cannot tell which configurations came before the snapshot's.
How long ago a configuration was replaced is counted on
`CLOCK_MONOTONIC_RAW`, from R's first clock reading after the change,
and taken off the TAI clock as the decision reads it, so a step of the TAI
clock shortens nothing. R drops an earlier configuration a second and
M + w + 2g after it was replaced, and withholds a tick it decides later
than that and still needs it for.

A voter outside its own newest configuration, and not a learner, sends no
reports.

A tick that passed the fence stays R's, however late R writes the commit:
no majority can count R silent for it. A voter's silence counts for a
tick only from voters that received no report it sent at or after the
tick's fence point T(i+1) - w ([Evidence](commit-and-withhold.md#evidence)).
The voters that let R pass and the voters that count it silent share one:

```mermaid
flowchart LR
  V{"the shared voter V"}
  V -- "R's report came first" --> A["V never states the silence for the tick"]
  V -- "V stated the silence first" --> B["V's later echo carries the instant:<br/>R does not count it"]
```

A report whose send time lies more than 1 s past the receiver's clock
counts neither for the fence nor against a silence.

A voter may not know what it told before: an earlier process of it did, or
an entry of a peer it dropped. So it keeps one instant for all its peers:
2g past the first period its clock was verified in, never changed after.
It says of no peer that it heard it, or held it silent, only before that
instant. Until then it states no silence, and its echoes count for no
fence. When it drops a peer it keeps what it told of it under the peer's
id for 2 s, and a new entry of the peer starts from that. Then the instant
rises to it for every peer, late enough to void no echo of theirs.

```text
process starts    first verified            2g later
      |                 |                       |
      +-- no silence ---+-- silences stated as heard up to here
      +-- echoes void --+-- echoes void for ticks due up to g past here --+
```

The 2g in these rules takes two verified clocks to lie within 2g of each
other, which the contact core does not enforce: it verifies each clock
within g of a majority, and does not note a later jump of up to `g/2`.

## The apply deadline

An entry with apply point A has its apply deadline at A - (w + 2g) on
the replica's own TAI clock. Each update first turns every awaited entry
whose deadline has passed unresolved, and only then takes the new
knowledge, so a commit learned at the deadline never counts as in time.
Nor does one learned after the reducer read a tick from A on, which lacks
the entry: a clock step of at most g/2 back is not noted and can put the
deadline ahead again. A read made while a restored entry awaits its commit
takes nothing and does not count: the engine still
[replays its log](reducer.md#replaying-the-log-at-a-start).
A report counts at its arrival, or at its fold if that is later.

```mermaid
stateDiagram-v2
  [*] --> Awaited: learned before its deadline
  [*] --> Unresolved: learned at or after its deadline
  Awaited --> InTime: committed in the own log before the deadline
  Awaited --> Unresolved: deadline passed, or the tick at A read
```

An entry is held in time only once this voter's own log committed it,
since the reducer applies nothing else. A report makes an entry it lists
known, and never committed: a voter whose log falls behind while reports
still arrive holds each such entry unresolved from its deadline until the
leader decides it, and withholds the ticks from its apply point on that
no other voter degrades alike. A report lists only what the sender's log
holds: entries the log drops for a new leader's are no longer listed.
Committing an entry, with an apply point or without, drops every other
entry known at its index.
A tick is degraded from the apply point of an unresolved entry on, from
the `unlisted_min` of a voter not held silent on while this voter's log
lacks the entry it names, and where the log lacks the `unlisted_through`
of one.

The fence is safe only if the voter that echoes lists each entry it stores
and the other lacks. Where it cannot, it says so, and the other withholds:

| the addressee lacks | the report |
|---|---|
| up to 64 entries | lists them, decided and applied ones too |
| more than 64 | lists the 64 with the lowest apply points, and names the next apply point and the last entry left out: ticks from there on are degraded |
| one of more than 1024 kept entries, lowest log index dropped first | `unlisted_through` that entry: every tick is degraded |
| a decision or a fault's Void that takes a command back | `unlisted_through` that entry, which has no apply point to list, from when the sender stores it |
| an entry at or below the snapshot the sender installed or restarted on | `unlisted_through` the snapshot's last entry, since the sender's log no longer holds them all |

Either entry counts only while the addressee's log lacks it. A log that
holds it holds every entry before it in the sender's log too, or its commit
index is past them, and those it does not hold lost their place: the
addressee stored each entry left out that can still commit, and holds each
unresolved if it came past its deadline. So a commit index that lags, or a sender that has not heard the
addressee yet, degrades no tick, however long the log is. The log holds the
entry once its commit index reaches it, or once it stores an entry the same
leader wrote at or after it.

The sender stops naming the entry once the addressee reports a commit index
at or past it.

A voter that installs a snapshot while it runs withholds every tick its
reducer may have read before: those that start up to the old `w + 2g` past
the install. What they lack is settled by the snapshot, so nothing
unresolved would degrade them.

A change of w or g in the log applies from its apply point, once the
voter stores it and holds it in time. An entry is judged by the earliest
of its deadlines under

- the timing in force at its own apply point and index;
- each change before it, in apply point and then index, that is not
  settled, and the change it makes itself;
- each change logged before it that applies after it, settled or not.

Under a later deadline, a voter could hold an entry in time that its
reducer had already read the tick without, or that a peer on the other
values fenced the tick without. The last case needs no late voter. The
leader stamps a change one lead cap ahead, so entries logged after it
apply before it:

```
log order    c, then e
time order   A(e), then A(c), then a tick S that holds e
```

A peer cut off just before e was logged can pass the fence of S by the w
of c. Were e judged by the w before c alone, this voter could take e in
after that and commit S with it.

### A decision on ticks already read

The leader can take back a command that a voter it does not hear applied: a
decision moves or drops it, or a fault's Void does. The ticks one voter read
without the command then stand beside ticks another read with it.

```text
apply point      decision commits on R      R's newest read tick
     |-- R lacks the command --|------ still lacks it ------|-- clean
     |-- Q has it, and has not heard of the decision ---------...
```

- A voter that commits the decision or the Void has every tick its reducer
  may have read by then in doubt, up to the apply guard past the commit
  (`Contact::in_doubt`).
- A voter whose log lacks it is told of it by each voter that stores it, so
  each tick is in doubt there until its log holds it.
- A voter that stores it has every tick in doubt until it commits: it may
  have applied the command.

The reducer reads an observation of an input, and a change of M, once it
commits, whatever is held unresolved. One that commits past its apply
deadline puts the ticks read by then in doubt from its apply point on, also
once its decision lets it stand.

A tick in doubt commits [on evidence](commit-and-withhold.md) alone. Its
digest names what the tick was read with (`Commands::read`): each command
applied to the state so far, in order, the observations in force and M. Two
voters compute equal digests only where they read the tick alike, whichever
entries put it in doubt.

A change held unresolved stands once the leader decides it. The voter
then takes it from its apply point on; where it changes M, the ticks read
by then stay degraded. A voter that has not stored the
change yet keeps the old values, and is listed the change until it
reports it committed: it holds it unresolved and withholds. Where that
lowers the guard, an entry whose old deadline had passed by then keeps
it, since the reducer has read its tick. No entry is judged again: one
logged after the change was held by the earlier deadline from the start,
and every voter that took the change stores each one logged before it.

## Measured w

The w a voter's measurements require is

```
2p + p99.99 round trip to its engine peers + p99.99 period lateness + 2 ms
```

each over the last 300 s, in ten slots of 30 s, once it holds 10 000
samples. A spike raises w at once and stops counting once it is older
than the window. Engines measure only other engines when setting w.
The witness measures its own round trips to engines to check whether
it is [late](witness.md#readiness).

## The quorum gate

openraft 0.9.26 keeps a leader no quorum acknowledges, and a leader
whose heartbeats still arrive keeps its followers from electing. The
contact thread runs a gate on its voter's metrics each period:

```mermaid
stateDiagram-v2
  Open --> Shut: no quorum ack for longer than the election timeout, heartbeats off
  Shut --> Reopening: majority contact, heartbeats on
  Reopening --> Shut: contact lost, heartbeats off
  Reopening --> Open: quorum ack within the election timeout
  Shut --> Open: leads a new term, heartbeats on
  Reopening --> Open: leads a new term
```

The timeout is the minimum election timeout. A leader no quorum has
acknowledged in its term yet is timed from when the gate first saw it
lead. Majority contact requires a majority of every counted set to
be in contact: it echoed a report sent within w, or within the silence
w + D + min(M, 2 ms) while each of its last 128 exchanges places its clock
[within g](verification.md#the-clock-guard) of this voter's and is fast
enough for that ([limits](witness.md#how-far-away-it-may-be)). A tick waits
for its echoes up to its bound, so a voter that far away still lets it
pass. The local voter counts where named.
A peer supplies an echo only while named as a voter in its own
configuration, including while in shadow. A restart-only answer
invalidates its previous echo. Initial readiness counts distinct
configured voter slots in contact. Resync requires a majority in contact in
each set of the local configuration without the departing voter.

`Exchange::may_lead` is true only
while the gate is open. While a hand-over by silence runs, the gate
leaves the heartbeats alone.

With heartbeats off, the others elect within the leader lease, which is
the maximum election timeout, plus one election timeout; a test in
`tests/library_checks.rs` holds a leader whose answers are lost to that
bound.

## The simulation

`crates/mfdk-sim` runs the real contact core and command timeline of
each voter, and the leader's real decisions, on one seeded clock and
network, so every schedule replays exactly. Each engine reads a tick's
content `w + 2g` before its start, as the runtime's reducer does. Voter
0 leads the log, stamping entries at or above a floor that only grows,
until a case scripts a leader change. By default a voter's clock counts
as within g while its offset from true time is, so the cases cover clock
offsets up to 2g between voters; a case can take the contact core's own
clock verification instead, under which a voter off by more than g
withholds. Either way the echoes of a voter the core never verified count
for no fence. The cases also cover stalls of the contact, the log, the
commit path or the whole process from below w to 2 s, a follower cut off
from both the reports and the log while it still decides ticks, a new
term that overwrites an entry on the old leader, raises of w and g
stamped as the runtime stamps them, with commands logged after a raise
that apply before it, a witness, and a cut of one report link. Each voter
decides its ticks with `withhold::step`, so the cases cover commit
through as well. Each asserts that no two voters commit one tick with
different content.

Tests draw random faults and random late reads by seed: every change runs
60 seeds of each, and the workflow `sim-nightly` runs 3000 of each on main
each night or when started by hand, with the failing seeds of the random
faults in its summary. Of the faults that include missed reads, with audio
pages or video, it runs 1000 seeds, most of them twice. Those may split a
tick only as [Limits](limits.md#two-contents-for-one-tick) says of a read
missed at the wrong moment.

Further cases change the number of voters through a joint configuration
in the log, with one of them stopping at any step of it, and lower w.

Other cases roll every engine slot, at N = 3, N = 5 and 2 + W, to another
compatibility key, in a StatefulSet's order, with the real leader naming the
baselines and granting the departures, and each voter ready by the engines'
own rule. Every tick is committed, and the output changes key only at a
grain or audio page boundary: in a whole roll, also with the API away; with
the roll reverted, to equal and to lower versions, or sent on to a third key
at any time; with the only replica that commits drained, also while a
stalled replica is the only one that could follow; and with the leader lost
at any of these steps. The exception is a lost leader. A naming in
flight can be lost with it. A command in flight can diverge the replicas of
the committing key that learned of it late, when a replica of the other key
had applied it. The output then stops until the next leader names a key, up
to 1.1 s in these cases. If the only replica that commits stops without a
departure, no voter commits for up to 0.62 s. A debug build, as for every
change, makes a few of these runs; a release build, as in `sim-nightly`,
makes them all.

Sets of five and seven engines run the same few cases at 50 fps and at 1 ms
ticks, without and with state kept. No tick is missing while the engines
restart one by one on the same version, during an update, and while one
engine is cut off and another restarts. An update to a new compatibility key
with state kept stops at the first new engine. After a majority stopped at
once, the output returns within 100 ms of the last engine needed.

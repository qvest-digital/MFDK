# The witness

A 2 + W set runs two engine replicas and a witness. The witness is the
third voter: it stores the log, votes and reports contact, and runs no
function code. It holds no function state, so it stamps no apply point
and never commits an entry that carries one. A rule counting voters (the
fence, silence, elections) counts it; a rule counting engine voters does
not.

```mermaid
flowchart LR
  E1[engine 1] <-- log, contact --> E2[engine 2]
  E1 <-- log, contact --> W[witness]
  E2 <-- log, contact --> W
  W -. no snapshot sent .-> E1
  W -. no snapshot sent .-> E2
```

## Its state and snapshot

The witness applies every committed entry and keeps only the timing in
force ([M, w, g and D](verification.md#timing)) and the voters judged out by
[clock verdicts](verification.md#clock-verdicts), from the log's entries
or from an engine leader's snapshot. Its snapshot holds the last applied
log id, the membership and those two: metadata only, which lets openraft purge its
log. Its network declines every snapshot send, so no engine is sent it;
an engine below the witness's log start waits for an engine leader.

An engine leader's snapshot streams in without its function state: the
witness keeps the bytes before and after it, at most `witness::BOUND`,
drops the function state's as they arrive and stores its own encoding of
what it took. Its memory therefore does not grow with the function's
state size. From the install on its contact core runs on the timing the
snapshot carried. A snapshot it cannot read is refused, exit 78.

```text
engine snapshot: format | config hash | admission | pending | boundary |
                 function state (dropped) | last applied | restamps |
                 fault Voids | diverged | observed -----------+
                                                              |
witness store:   log id, membership, timing, clock verdicts <-+
```

## Store bound, log cap and purge

| value | | |
|---|---|---|
| `witness::BOUND` | 16 MiB | the store bound; a write past it is `store_full`: the store is emptied, exit 70 |
| `witness::LOG_CAP` | 9 MiB | past it, engines out of contact no longer hold the log |
| `witness::SNAPSHOT_BYTES` | 4 MiB | log between two metadata-only snapshots |

openraft's automatic purge is off on the witness. It purges with
`trigger().purge_log`, never above its own snapshot, and only below the
lowest snapshot index an engine voter of its configuration reports in
its contact report (`snapshot_index`), so either engine can catch up
from the witness when the other is lost. A voter reports the snapshot
its store holds from its start, a restart included. An engine voter not
heard yet counts with no snapshot, so it holds the purge. Past the cap
only the engines in contact count; an engine that missed more rejoins
from an engine leader's snapshot. The witness checks the cap every 100
ms, so the log passes it by what the leader appends within that time.

## A stranded log

```text
witness leads
  and an engine in contact needs entries below its log start
      (openraft asked to send it a snapshot, which is declined)
  and every other engine voter is held silent (not heard for w + D + min(M, 2 ms))
-> no engine holds the state at the log start:
   empty the store, exit 70 log_stranded
-> next start: no incarnation recorded, a fresh one is drawn
```

`store_full` takes the same way out: the store is emptied before the
exit, so the next start draws a fresh incarnation with room to append.

A voter's id is `node_id(cluster id, slot, incarnation)`; the witness's
slot is `w`. The store records the incarnation, and emptying the store
removes it, so a voter that forgot what it acked never answers as the
voter that acked it.

## Readiness

The witness is joined once its log holds the newest commit it knows of,
it knows the timing in force and its clock is verified; it is then
ready once the voters it hears directly, itself included, are a
majority of the configured voters, a learner of its configuration counting
for none. From then on it turns unready only after
`witness::T_UNREADY_NS` (5 s) without being healthy: in majority
contact and its clock verified. Once joined it is no longer refused as a
joiner by a peer without a common wire version.

The witness is late while the w its own measurements require, by the
[engines' rule](contact.md#measured-w) over its engine peers, is above the
w in force. The leader does not raise w for it: two engines up decide
their ticks without it, and a longer w leaves them less of a short tick to
decide in. A late witness stays ready and `MfdkWitnessLate` fires:
[what that means for an upgrade](../reference/chart.md#a-late-witness).

### How far away it may be

Keep the round trip between the witness and every engine, with its delay
split evenly, below:

| ticks | without a margin M | M of 2 ms or more |
|---|---|---|
| 50/1, 60000/1001, audio | 12 ms | 12 ms |
| 100/1 | 7 ms | 9 ms |
| 120/1 | 5.3 ms | 7.3 ms |

Where all of the delay is in one direction, 6 ms is the most, or the figure
above where that is lower.
The clocks' real offset takes twice itself off the 12 ms and once off the
6 ms. The slowest of the last 128 exchanges counts, about 128 ms of them, so
a single late report takes a far witness out of contact for that long. A
witness that answers within w is in contact whatever came before.

The figures are for the starting w and g of 6 ms each. They come from two
conditions, which every one of those exchanges has to meet:

- clock offset + half the round trip <= g. Past it neither side can tell
  whether the other's clock is within the guard. A delay in one direction
  alone reads as a clock offset of half of it: the four timestamps cannot
  tell it from a wrong clock.
- round trip + 3 report periods of 1 ms <= w + D + min(M, 2 ms), with D the
  hold a tick waits past its due time: 10 ms, or the tick less w where that
  is shorter. Past it the witness's echo can miss a tick's bound.

Past either, an engine left alone would withhold ticks until the
replacement commits, so no engine is let go. Out of contact for 5 s, the
witness turns unready, and the roll gate refuses an upgrade that rolls an
engine. Past the first condition `MfdkClockUnverified` fires after 1 min,
and [`MfdkClockSpareLost`](verification.md#two-voters-apart) too, that one
also where a single engine is past it.
For the second only `MfdkNotReady` does, after 5 min and where
kube-state-metrics is scraped. A witness in contact now and then stays
ready, and neither may fire; an engine told to stop then goes on writing
until an instant of contact lets it go, or its bound is over.

With ticks of 1 ms, little or no margin and frequent commands, a witness or
an engine whose round trip is longer than 4 ms + M makes the output lose
ticks when a replacement joins: that is all the time a command has to
commit. No gate refuses such an upgrade.

Between engines the clock condition is the same. Their w rises with their
round trip, up to the raise allowance (`timing.raiseMs`); past that
`MfdkMarginCeiling` fires.

## Leading and handing over

The witness stays electable, since it can hold a newer log than a
surviving engine. While it leads it stamps no apply point; the one entry
its rules append is a [clock verdict](verification.md#clock-verdicts).
Once an engine voter in contact matches its last log
index it appends nothing and turns its heartbeats off, so that engine
wins the next election; see [Departures](departures.md). At the
departure gate a witness's roll passes before an engine's. A witness
names no baseline.

On SIGTERM it departs (`Witness::depart`): it classifies against its own
StatefulSet, hands the leadership over if it leads, waits for its
`Departure` to commit, a roll at the gate up to 660 s, and exits 0, with
a termination message naming a step a deadline cut short.

## The binary

`mfdk-witness` is one static binary per arch, built for
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, that needs
no libc beside it. It loads no libmxl. It reads its configuration from
the environment:

| variable | |
|---|---|
| `MFDK_CLUSTER_ID` | the instance's cluster id |
| `MFDK_STORE` | the store directory |
| `MFDK_PEER_LISTEN` | the log's listener address |
| `MFDK_CONTACT_LISTEN` | the contact listener address |
| `MFDK_PEERS` | `<slot>=<log address>/<contact address>` of every voter, comma separated, an engine by its ordinal; the witness skips its own slot `w` and reads the contact address |
| `MFDK_PEER_CA` | the directory of the instance CA, `ca.crt` and `ca.key` |
| `MFDK_PEER_HOST` | its host name, which its leaf names |
| `MFDK_NAMESPACE`, `MFDK_STATEFULSET`, `MFDK_POD_NAME`, `MFDK_REVISION` | its pod, which a departure classifies against |
| `MFDK_OPS_LISTEN` | the ops listener's address, `0.0.0.0:9090` when unset |

It exits 0 once departed, 78 for a configuration, store or wire version
it refuses, 70 for `store_full` and `log_stranded`, and 1 otherwise. A
variable of the first seven rows that is unset or empty is a
configuration it refuses.

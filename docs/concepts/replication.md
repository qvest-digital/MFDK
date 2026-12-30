# Replication

A replicated function instance keeps one Raft log per replicated
component. Every voter holds a copy of the log, and the voters agree on
it before anything in it acts. The log is openraft, pinned at 0.9.26, in
the crate `mfdk-replica`.

This page covers the log's storage and the channels between voters.
[Contact and the fence](contact.md) covers the reports voters exchange
beside the log.

```mermaid
flowchart LR
  subgraph A[voter A]
    RA[openraft] --> SA[(store: format, log, snapshot)]
    RA --> MA[state]
  end
  subgraph B[voter B]
    RB[openraft] --> SB[(store)]
    RB --> MB[state]
  end
  RA -- "control: votes, appends" --> RB
  RA -- "transfer: snapshot chunks" --> RB
```

## The store

Each voter keeps its log, its vote and its latest snapshot in one
directory, the pod's `emptyDir` with `medium: Memory`. No voter has a
persistent volume.

- The store survives a container restart in the same pod. A new pod
  starts with an empty store.
- A write reaches the store's files before openraft is told it is done.
  Nothing is fsynced, since the files are memory. The store does not
  check that they are: `medium: Memory` is what keeps a store from
  outliving a node reboot.
- The store holds one storage format. A store of another format, or one
  with a record that does not decode, is refused with exit code 78 and
  left as it is. A record cut short at the end of the log was never
  acknowledged and is dropped.
- The store has a bound: two snapshots, one built or received beside the
  current one, plus 8 MiB of log. With the default maximum state of
  1 MiB and the MFDK's own 1 MiB that is 12 MiB. A write past the bound
  is refused whole, with the error `store_full` and exit code 70.
- A store emptied in place, for `store_full` or a stranded log, loses
  its incarnation, snapshot, log and vote. One that held any of them
  first records that it did, and no later emptying removes the record,
  so an emptied store is never taken for one that held nothing yet.
- A store whose log is purged past its snapshot has no state for what the
  log lacks. Its process ended while it emptied the store, or before the
  snapshot it was receiving was written. The next open empties it in place.
- The bound counts bytes, and tmpfs charges each file in whole pages.
  The `emptyDir`'s `sizeLimit` is twice the bound, so kubelet eviction
  never comes before `store_full`.
- A snapshot comes due after 6 MiB or 4096 entries of log above the
  last one's last entry, and `Store::snapshot_when_due` asks openraft
  for it. openraft then purges the log below it and keeps 8 entries.
  An entry's body is at most 128 KiB, so the kept entries' bodies take
  at most 1 MiB, and the log's 8 MiB share of the bound holds them, the
  6 MiB up to the next snapshot and 1 MiB that arrives while it is
  built. That 1 MiB also covers each record's log id and framing.
- A purge rewrites the log with what it still holds when that copy fits
  beside the log within the bound, which gives the bytes back. Otherwise
  the log stays as long as it was.

openraft applies committed entries in log order to the function's
replicated state. A snapshot is that state, encoded, with openraft's
metadata. A voter builds one only when asked, off the state machine's
task, so a snapshot can be installed while one is being built. The store
never replaces a snapshot with an older one, by last log id.

A snapshot whose state does not decode, or that belongs to an instance of
another config hash, is refused: at start, with exit code 78; at
install, the snapshot is not written, the store is marked refused,
openraft stops, and the replica exits 78. The log is purged up to that
snapshot by then, so the next open empties the store.
[Joins](joins.md) covers what a snapshot carries and what an install
changes.

## Channels

A voter dials each peer twice, both connections over TLS with client
certificates (see [Peer certificates](#peer-certificates)).

| channel | carries |
|---|---|
| control | votes and appends |
| transfer | snapshot chunks of 1 MiB |

A snapshot on the transfer channel never holds up a heartbeat on the
control channel. An accepted connection whose client presented no
certificate is dropped, whatever the TLS acceptor allows, and so is one
that has not finished its handshake and `Hello` within 5 s. A failed
accept, such as one out of file descriptors, is logged as
`replica.accept_failed` and tried again after 100 ms. TCP keepalive
probes every connection dialed or accepted, here and for the contact
reports, once it is idle for 60 s, so one whose peer's host died is
closed, after the probes the node's kernel is set to send. A joiner that
waits for its donor's core on it then tries again.

Messages are postcard. The `Hello` is a frame of a 4-byte
little-endian length; every later frame is at most 4 MiB, a 4-byte
little-endian length, then the sender's group epoch as 8 bytes
little-endian, 0 for a replica in no group, then the body:

```text
| len u32 LE | epoch u64 LE | postcard, len bytes |
```

A frame of another group's epoch is refused before its body is
decoded: a call closes its connection, and the refuser sends the sender
a refusal on its own contact stream, a frame of its epoch and no body.
A replica in no group takes the epoch of the first call it admits,
written to its store before the call is decoded, so the leader that
adds it gives it the epoch. It admits every report, of any epoch: it
is in no group a report could fence, and the restart rules read every
slot's. Slot 0 starting the set draws the first
epoch, 1 to 2^32 above the highest epoch it heard. A call carries a
request id, and answers come back in any order. A call that openraft gives up on while it is written closes
its connection, and the next call dials anew. One it gives up on once
written leaves the connection open, and the answer that comes later is
dropped. Once nothing was read on the connection for 5 s since the
first call given up, the next one given up closes it: a peer whose
host died sends no FIN or RST, and is dialed anew. A dial runs on its
own within 5 s, the bound the acceptor gives the handshake and
`Hello`: a call that openraft gives up on while the dial runs leaves
it going, and the next call takes the connection it makes.

An address has 250 ms to take a dial, here and for the contact reports.
The address of a pod that is gone may answer nothing. Each dial looks the
peer's name up again, so the next one reaches the pod's successor once
DNS names it.

openraft gives each append one heartbeat interval and may ask for up to
300 entries in it. An append carries only the entries that fit in its
budget of at most 1 MiB, and at least one entry; a success then matches
those entries, and openraft sends the rest at once in the next append.
An append the deadline cuts off halves the budget, down to 64 KiB, and
one that carried at least half the budget within a quarter of its
deadline doubles it again. A batch therefore never has to cross within
one heartbeat, only one budget of it. An entry is sent whole, so it must
fit in one frame.

```mermaid
sequenceDiagram
  participant L as leader (openraft)
  participant N as network
  participant F as follower
  L->>N: append entries 1..300
  N->>F: entries 1..k, within the budget
  F-->>N: success
  N-->>L: partial success up to k
  L->>N: append entries k+1..300
```

A refused connection counts as unreachable, after which openraft backs
off. So does a peer that refused this voter's wire version: it is not
dialed again for 1 s, then 2 s, doubling to 30 s, until a connection to
it succeeds. Any other failure, a timeout included, is retried at the
next heartbeat.

## Hello

Each side of a connection first sends a `Hello`:

| field | content |
|---|---|
| `node` | the voter's id in the log |
| `wire` | the wire versions it speaks, `min` to `max` |
| `digests` | per command, the digest it knows the command under |
| `slot` | the slot it runs, which a dial by slot checks |
| `incarnation_seq` | when its incarnation started, on its TAI clock in ns |
| `seat` | the cluster id, slot and incarnation `node` derives from |

The connection uses the highest version both sides speak. With none in
common, both sides drop the connection and report the refusal to their
owner, once per peer until a connection to it succeeds. Nothing reaches
either store over it. What follows depends on the side:

| side | after a refusal |
|---|---|
| a replica joining the set | exits with code 78 before writing anything |
| a voter running in the set | keeps running; the roll stops at the joiner |

The [roll gate](../reference/chart.md#roll-gate) refuses such an upgrade
before it replaces a pod.

The owner says whether its replica is joining when it creates the
endpoint, and marks it joined later.

A later wire version only appends fields to `Hello`. postcard ignores
the bytes after the fields it reads, so every build reads `node`, `wire`
and `digests` from a later build's `Hello`, and reads a `Hello` without
`seat` from wire version 1. This build speaks version 5 alone: earlier
versions do not say in a report whether a fault halts the sender, those
before 4 do not name the route an input was read under, and
those before 3 do not number a voter's processes, which
[the fence](contact.md#the-fence) needs.

## Peer certificates

The chart renders one CA at install in the Secret
`<release>-<component>-peer-ca` (`ca.crt`, `ca.key`), P-256 and valid for
five years, and none on upgrade: the `keep` resource policy holds the
Secret. Every voter mounts it at `MFDK_PEER_CA`.

Each voter trusts every certificate in `ca.crt` and issues its own leaf
from the newest one whose public key is that of `ca.key`, in memory; no
leaf is written to disk. The leaf is P-256, valid from 5 minutes before
its issue for 24 h, for server and client authentication, and names:

| SAN | value |
|---|---|
| URI | `urn:mfdk:peer:<namespace>:<release>-<component>:<slot>`, the slot an ordinal or `w` |
| DNS or IP | `MFDK_PEER_HOST`, the name the voter is dialed at |

Every 10 s a voter re-reads `MFDK_PEER_CA`. It issues a new leaf when
the trust bundle or signing certificate changes or the leaf reaches
8 h. A failed read keeps the last CA and logs `replica.peer_ca_unread`.
A failed issue keeps the current leaf, increments
`mfdk_peer_leaf_reissue_failures_total` and logs `replica.peer_leaf_unissued`.
The voter tries again at its next read of the CA. Each logs once as it
starts failing.

### Rotate the peer CA

Make a new P-256 CA certificate and key, here for five years:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -days 1825 -subj /CN=mfdk-peer-ca -keyout new.key -out new.crt
```

Then write the Secret `<release>-<component>-peer-ca` three times, here for
the release `timecode` and its component `tcgen`, with `jq` installed and
the release's namespace as the default of `kubectl`:

```sh
put() {
  jq -n --arg key "$1" --rawfile pem "$2" '{stringData: {($key): $pem}}' |
    kubectl patch secret timecode-tcgen-peer-ca --type=merge --patch-file=/dev/stdin
}
kubectl get secret timecode-tcgen-peer-ca -o jsonpath='{.data.ca\.crt}' | base64 -d > old.crt
cat old.crt new.crt > both.crt
```

1. `put ca.crt both.crt`: `ca.crt` holds the old and the new certificate;
   `ca.key` stays.
2. `put ca.key new.key`: every voter issues its leaf from the new
   certificate.
3. `put ca.crt new.crt`: `ca.crt` holds the new certificate alone. Then
   delete `new.key`.

Every voter has to hold one write before the next is made, else some
refuse the leaves of others. No metric or log line shows which
certificates a voter trusts, but a new pod reads the Secret as it starts.
So after each write replace the voters, the witness included, one at a
time, each only once
[every voter is ready](runtime.md#an-unready-pod) again:

```sh
kubectl delete pod POD
kubectl wait --for=create --for=condition=Ready pod/POD --timeout=300s
kubectl get pods -l app.kubernetes.io/instance=timecode
```

The last command has to show every voter `1/1`. Do not wait for the
StatefulSet's `availableReplicas`: it can still count the deleted pod. The
output goes on, and the set keeps its commands. After the second write
`mfdk_tls_cert_expiry_timestamp_seconds{cert="peer_ca"}` gives the new
certificate's expiry on every voter.

Do not roll back to the revision of the install after that: it holds the
old CA. The rollback ends in a conflict, or puts the old CA back with
`--force-conflicts`. Upgrade to the old version instead, as after a
[revoked key](../reference/chart.md#revoke-a-key).

TLS checks that a peer's certificate chains to a certificate in
`ca.crt`. After the `Hello` exchange, a seated voter checks the peer's
certificate against its `Hello`:

```mermaid
flowchart TD
  o{"our Hello carries a seat?"} -->|no| t["admitted: TLS alone"]
  o -->|yes| c
  c{"certificate names a slot?"} -->|no| r
  c -->|yes| s{"Hello carries a seat?"}
  s -->|no| r["dropped"]
  s -->|yes| i{"seat's cluster is ours, its slot the certificate's?"}
  i -->|no| r
  i -->|yes| n{"node = node_id(cluster, slot, incarnation)?"}
  n -->|no| r
  n -->|yes| h{"Hello's slot is the seat's?"}
  h -->|no| r
  h -->|yes| ok2["admitted"]
```

A voter holding the leaf of slot 1 cannot speak as the node of slot 2
nor answer a dial for slot 2. A vote, append or snapshot call whose
vote names another node than the admitted one closes the connection, as
does a forwarded command whose receipt names another replica.
A voter without a seat binds nothing beyond the TLS its caller
builds; the runtime and the witness refuse to start without one. Every
voter holds the CA key, so one instance is one trust domain; the
binding keeps misrouted connections and other instances out, not a
compromised voter.

## Restart empty

A group is one Raft log and its voters, numbered by its epoch. A
replica is in a group while it holds a group epoch and an entry, and
fresh for the restart rules otherwise: one that took an epoch from a
RequestVote whose proposer then died, and holds no entry, is fresh to
the rules and their reports while its frames still carry that epoch.
A group that keeps a quorum never restarts: a voter that loses its
store rejoins it as a new incarnation. When a majority of a group's
voters lose their stores at once, the set restarts empty from its
instance under a new epoch. `mfdk_replica::restart` holds the rules,
fed each slot's latest report received since the slot's contact last
broke:

1. Quorum. A group commits only on a quorum, as Raft does.
2. Join. A fresh replica joins no group of an epoch below the highest
   group epoch it heard, in a report or a refusal.
3. Empty. A replica is empty when it is fresh, or when every half of
   its newest configuration lost its majority: at most half the voters
   a half names still run the incarnation it names. A slot is gone when
   heard running a later incarnation than the one named; the replica's
   own slot is gone when the configuration names another incarnation of
   it. A leader of a joint configuration not yet committed judges by the
   old half alone. A joint configuration is also lost when one half is,
   the replica does not lead, and every slot not gone answered a report
   the replica sent after it saw that half lost, reporting neither a
   newer configuration nor leading. Leading here is the Raft role, with
   or without a quorum; rule 4 reads leading within a quorum.
4. Restart.

   - **Join a live group first.** A fresh replica neither proposes nor
     votes if a slot at or above the highest group epoch heard leads
     with a quorum. A nonempty slot at such an epoch also holds the
     replica back, except when its newest configuration is joint and
     a half naming another incarnation of the replica's slot as a
     voter has lost its majority as seen by that peer.
   - **Check for first start.** Without a known group epoch, only slot
     0 starts the set, through the bootstrap marker carrying the
     starting timing. If slot 0 finds that marker on an empty store,
     it can propose even if every record of the group was lost.
   - **Propose.** An empty engine that heard every other slot and a
     group epoch (or slot 0 with the marker and every other slot heard)
     adds an increment in [1, 2^32] to the highest epoch heard. A vote
     for another live proposal prevents this. If the group does not
     form within 20 to 40 report periods, the engine proposes again
     above every epoch heard.
   - **Vote.** An empty replica votes only upwards, for the highest
     proposal heard directly from its proposer and above every other
     epoch heard.
   - **Form the group.** A majority of configured slots voting for
     the proposal forms a group of all slots, each at the incarnation
     the proposer heard. A proposer already holding a group epoch at
     or above the proposal forms nothing. Otherwise the proposer counts
     the epoch of the group it forms as heard.
5. Floor. A vote for another replica's epoch E bars the voter from
   every group below E and its entries, through joining E and through
   rule 6. It lapses when that slot runs another incarnation or reports
   neither the proposal nor E; a fresh replica whose floor lapses draws
   a fresh incarnation.
6. Newer epoch. A replica in a group that hears a newer group epoch, in
   a report or a refusal, empties its store and joins fresh, keeping
   the highest epoch it heard. An epoch heard only in a vote never does.

A report carries what the rules read of its sender: its incarnation's
start, its group epoch, its vote while rule 4 lets it vote, whether its
pod held a group epoch, whether it leads within its quorum, whether it
holds the Raft leader role, and whether its newest configuration names
the addressee's incarnation, another incarnation of the addressee's
slot, or none.

`mfdk_replica::rejoin` runs the rules each turn of an engine and of the
witness. A fresh proposer forms in place: it takes the epoch and
initialises its log with every slot. Every other act stops the voter
on its emptied store with exit 75, apart from a full store's 70. It
logs `replica.rejoin` with the rule and writes `rejoin: <cause>` as the
termination message, and the next start joins fresh. The
[preflight](rt-setup.md#preflight) makes an engine's next start at once, up
to 10 times in 10 minutes; past that, and for the witness, the kubelet
restarts the container:

```
rule 6, newer epoch          -> leave: empty the log, keep the record -> exit 75
rule 4, forming, holds a log -> leave                                  -> exit 75
rule 5, floor lapsed, fresh  -> empty the store, incarnation dropped    -> exit 75
diverged, a donor commits    -> empty the store, incarnation dropped    -> exit 75
rule 4, forming, fresh       -> take the epoch, initialise every slot
```

The restart record counts each rejoin before exit 75. A store emptied
for a rejoin counts `fresh` for rule 5, `leave` for rule 6, `form` for
rule 4 or `diverged` for a resync. Slot 0 at first start keeps its store
and counts `group` for a group epoch, `vote` for a ballot or `marker`
for a lost race to create the marker. An engine that stood still past its
[catch-up budget](scheduler.md#a-ticks-instants) keeps its store too
and counts `stalled`. The record outlives the exit, so
`mfdk_replica_rejoins_total{cause}`, which each start exports from it,
rises across the engine's starts, and `MfdkReplicaRejoining` fires
on a pod that rejoins more than twice in 30 min.

### An engine that diverged

An engine that diverged takes the set's state again as a fresh
incarnation, once it is built. One not built yet takes a donor's state at a
tick it processes, and leaves only where it
[halted on a fault of its own](faults.md#an-engine-that-faults-alone), since
it then processes none.
While an engine peer of its config hash commits, of any
compatibility key, and has no `Departure` in the log, it asks for a
resync `Departure`. The leader commits one through the departure gate
([departures](departures.md)) while the voters it hears other than that
engine are a majority of every set, itself, the witness and diverged
voters included, since a diverged voter keeps its store and its vote.
Another engine must commit, and every other engine must be heard, built
and not filling, and be committing, withdrawn, withholding for its key
alone, or diverged and waiting for its own resync. A withdrawn engine
keeps its store and its vote too, and resumes once the fresh incarnation
commits beside the others, on the first unit equal to every committing
peer's. An engine down, unbuilt, filling or still
[replaying its log](reducer.md#replaying-the-log-at-a-start) holds the
resync. The committing engine's key does not matter: the fresh
incarnation joins on the leader's snapshot, which all keys share, as the
first replica of a new key does.

One that departs for another cause goes first, except the last engine
whose state is sound: its departure waits for the resync that takes this
state, up to the bound of its gate. Without that a roll would replace it
and leave only engines that cannot commit.
The gate holds every other gated `Departure`, a roll's included, until
the configuration swaps that slot's new incarnation in or removes the
slot, so voters leave one at a time on every view. An engine that has not
come back 120 s (`T_GATE`) after its resync `Departure` applied no longer
holds the next resync. That one passes if the voters heard without it are
still a majority: two of five can be away, but in a set of three the
other diverged engine stays, since the engine that commits would lose its
quorum.

At the apply of its own
resync `Departure`, diverged or not by then, the engine empties its
store in place and leaves with the cause `diverged`, and its next start
joins through a snapshot or, for an unbounded state, a core. A diverged
leader hands the lead over by silence first, as a departing leader
does, to an engine voter that is not diverged, and leaves once it
follows. Another diverged engine can win that election and hands over in
turn. Each keeps its own election off for a while meanwhile, so an engine
that commits gets the lead, also one that departs
([the hand-over by silence](departures.md#the-hand-over-by-silence)).
A diverged engine with no such peer rebuilds in place instead,
unless the log holds its `Departure`: it takes its own state as the set's,
withdrawn from tick 0, and a naming may pick it (`replica.rebuilt`).

That state must be one the log leads to. An engine whose
[command timeline](commands.md) a decision contradicted has applied a
command the log moved or dropped, or lacks one it lets stand. While no
such peer commits, it computes the timeline again before it reads the next
tick: from the snapshot its store holds, then its log up to the last entry
applied, where each decision comes before the commands are taken. No
command is lost, and engines that do so at once arrive at the same state,
since they hold the same log. An engine halted on a fault does not: a
command that faulted on it alone and stands would fault there again, so it
waits for a peer's state. A later command that applies ends the halt, and the
engine then computes again like the others. Where the first command faults
there again, the engine diverges again as soon as a peer commits, and
resyncs from it. The fresh engine halts once more if the log it gets still
holds the command, see
[An engine that faults alone](faults.md#an-engine-that-faults-alone).

```
a decision contradicts the timeline   diverged, withholds every tick
  a donor commits                     resync, as above
  none does
    snapshot + log --> timeline       replica.recomputed
    its state is the set's            replica.rebuilt, in shadow until a
                                      naming puts one engine first
```

Where this hits every engine, the output pauses until that naming and then
goes on with the commands the log holds. The replay adds to the pause: it
encodes the state once for each tick with commands since the snapshot, so
it grows with the state and with the log, which can hold more than 4096
entries while a snapshot is put off. A command that an engine had applied
and the log dropped is undone, and one it lacked takes effect: the content
can change at once there. Signal state that ran on the other commands is
kept, and counts as one that may differ ([joins](joins.md#shadow)).

A snapshot taken between a command's apply point and its decision already
holds the wrong state, and no log above it corrects that. So a voter puts
its own snapshot off while a decision contradicted its state or it holds a
command back, until the log used up its share of the store bound. It does
so too while a command that a fault verdict let stand is still pending, and a
snapshot it has to take then counts as diverged. An engine that applied the
command in time does not know that a decision will drop it, and can still
take such a snapshot. It then stays diverged
(`replica.recomputed` with `recomputed` false) until it takes a peer's
state. A set whose engines are all in that case stays dark. So does one where
one engine is halted on a command that stands and all others are in that
case, until a later command applies and ends the halt. None ends that of
an engine whose `reduce` faulted on a command that [already
stood](faults.md#an-engine-that-faults-alone). Each diverged engine logs
`replica.diverged` with a null `unit`, and `MfdkReplicaDiverged` fires.
Then only deleting every pod of the set is left, which starts it on the
default state.

### The first entry of a new group

The first leader of a group formed in place enters a `Restart` entry
first: the set's timing, the cause, and the instant the group formed.
Its apply point is `2g + w` past that instant, and no earlier than the
instance's write-ahead (`timing.aheadMs`) plus the larger of one lead cap
and `2g + w` after the leader writes the entry: the lead cap so the
entry commits before any reducer steps the tick it names, ahead of the
clock by the write-ahead, and `2g + w` so no index the old group wrote
ahead lies at or past the start tick. Its start tick is the first tick
that starts at or after that apply point. An engine whose reducer knows
the entry by its step for the start tick withholds every tick before it
and resets its lane there to the function's default state, since no
member holds another to hand over ([reducer](reducer.md#restart-empty)).
A class-3 engine takes that state as a joiner takes the set's, in
[shadow](joins.md#shadow) until a unit matches a committed one or a
rank order names it first.
One whose reducer knows it later resets nothing and joins like any
joiner. A leader that finds the start tick `2g + w` past, itself unbuilt
and no built peer to join from, writes the entry again with a new apply
point, its lead doubled per restamp up to 64 lead caps. While the entry
is pending, a command the leader stamps applies at its start tick or
later, after the reset there. From the entry's append until the leader
or an engine peer it hears reports itself built at or after the start
tick, the leader stamps no command: one stamped before could apply
before the reset an entry written again brings, which drops it after it
was answered. A command waits so as long as in a leaderless window: past
that bound its receiving replica answers it `not_applied`, and the
client sends it again with the same key. Until a joiner takes the set's
state, every engine of a function whose state is not unbounded reports
itself built from its own start, so for such a function the hold ends at
the start tick.

An engine that knows the entry late is withheld until it joins when its
function is class 3, as it is unbuilt until then. A class-1 engine runs
on the instance's params until it knows the entries, and after a restart
empty those are every engine's params up to the first command's tick. A
command it learns past its apply point is a late commit like any other.
A survivor still on an older group's params produces other units, and
the leader's unit hash compare marks it diverged.

An engine leader that holds its quorum, with a committed configuration
of one half, replaces a slot's incarnation in it with a later one that
slot reports. The leader waits for a majority of each set to echo
a report sent after it first heard the new incarnation, counting
itself where named. It adds the new learner, then changes the voters. A
majority not heard since may have been lost with the slot's store, and
the add would draw a fresh engine into a group with no quorum.
A witness leader replaces none, since it knows no engine's log address
to dial the new one at. A replica counts as leading only while it holds
its quorum, since openraft does not step down a leader that lost it, and
while its newest configuration names a majority of the instance's slots
as voters, which slot 0's of itself alone at a first start does not; its
quorum gate, which runs the turn that adds and promotes learners, is not
changed by that.

## What openraft 0.9.26 does

Tests in `crates/mfdk-replica/tests/library_checks.rs` pin these
behaviours of the pinned version:

- A leader can stop its heartbeats at run time, and another voter then
  takes over. A voter with election turned off never campaigns.
- A voter builds a snapshot only when asked to.
- A leader declines to send a snapshot by failing the send in its
  network. A leader that has no snapshot when one must be sent stops.
- A leader cut off from every other voter does not step down. It commits
  nothing, and its time since a quorum acknowledged it grows.
- A voter that heard its leader within the lease refuses votes.
- A partial partition at three voters, where the link between the
  leader and one follower is cut and the third voter hears both: the
  third voter refuses the cut follower's votes and keeps its term, and
  the leader keeps leading and committing. The cut follower's term
  climbs while the link is down. When it heals, that term unseats the
  leader once, and the set settles on one leader. Leadership does not
  flap during the cut; the one election on healing is the cost of having
  no pre-vote.
- A voter made to campaign while the leader hears it directly raises the
  term, and the leader steps down.
- `initialize` runs only on an empty store: no log entry and no vote.
- A set can be formed anew from one voter's state: a fresh instance
  holding that state initialises alone, compacts to a snapshot, and new
  members join as learners, install the snapshot and become voters.

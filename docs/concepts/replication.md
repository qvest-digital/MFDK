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

A snapshot whose state does not decode, or that belongs to a booking of
another config hash, is refused: at start, with exit code 78; at
install, the store is left as it was and marked refused, openraft
stops, and the replica exits 78. [Joins](joins.md) covers what a
snapshot carries and what an install changes.

## Channels

A voter dials each peer twice, both connections over TLS with client
certificates.

| channel | carries |
|---|---|
| control | votes and appends |
| transfer | snapshot chunks of 1 MiB |

A snapshot on the transfer channel never holds up a heartbeat on the
control channel. An accepted connection whose client presented no
certificate is dropped, whatever the TLS acceptor allows, and so is one
that has not finished its handshake and `Hello` within 5 s.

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
adds it gives it the epoch. Slot 0 starting the set draws the first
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
| `wire` | the wire versions it speaks, `min` to `max`: its own and the one before |
| `digests` | per command, the digest it knows the command under |

The connection uses the highest version both sides speak. With none in
common, both sides drop the connection and report the refusal to their
owner, once per peer until a connection to it succeeds. Nothing reaches
either store over it. What follows depends on the side:

| side | after a refusal |
|---|---|
| a replica joining the set | exits with code 78 before writing anything |
| a voter running in the set | keeps running; the roll stops at the joiner |

The owner says whether its replica is joining when it creates the
endpoint, and marks it joined later.

A later wire version only appends fields to `Hello`. postcard ignores
the bytes after the fields it reads, so every build reads `node`, `wire`
and `digests` from a later build's `Hello`.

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

# MXL I/O

`mfdk-mxl` reads and writes a function's MXL flows by index. It loads
libmxl through `mxl-sys` and never blocks in a libmxl call.

## Reading by index

A tick reads every input at the index its range gives, never the latest
grain:

- a discrete input, video or data, one grain per tick at the tick's index;
- a continuous input, audio, the samples of its rate within the tick's
  time, `range_of(domain rate -> input rate, tick)`;
- both shifted back by the input's content offset, in input indices.

A discrete input therefore runs at the domain's rate, libmxl's field rate
for interlaced video. A reader opened on a flow of another rate or format
is `Absent(Mismatch)`, naming the field.

A read polls the flow's head, a copy of its shared runtime header, and
calls libmxl for the payload only once the head has reached the index. A
libmxl read that answers TOO_EARLY runs a validity probe that allocates
and calls `stat()`; after a positive poll that answer means the head moved
backwards, and the read fails at once, without a retry. libmxl moves the
head on every commit, a partial one too, so a grain whose slices are not
yet complete is read again until the tick is due.

A head says how far an audio flow is written, not that every sample below
it was. A writer that skips samples leaves zeros in the gap, and one that
opens a flow it did not create can leave samples of an earlier turn of the
ring there; libmxl reads both as good, and engines of a set that read
separate copies of the flow would compute from other samples. On an engine
of a set a tick's range therefore reads only from the input's *trusted*
index on, and one that starts below it fails as `Stale`, with the input's
fill, digest and report like any failed read. A singleton has no peer to
differ from and does not apply the rule:

| the lane sees | trusted from |
|---|---|
| the flow opened, again or for an activation | its head at the open; for a head of 0, the first one after it |
| a tick due while the head is below its end | the first head seen once it moves |
| a head behind the one before | that head |

A source whose head is past the end of every tick when the tick is due
fails no read by this, but of the ticks that start before the head the
flow was opened at. A flow opened ahead of an activation is watched from
its open on, so its first tick reads. After a late head the samples may
all have arrived, which no head tells: the late tick fails, and so do the
ticks after it until one starts at or after the first head seen once it
moves. That head is past the end of the tick that sees it by about the
input's margin and content offset, less the source's lateness. At the
default margin of an input whose flow has a lateness tag that is 4 failed
ticks at 50 Hz, the late one included, and 5 at ticks of 1001/60000 s; a
larger margin costs more.

A gap the source closes within the input's margin and content offset is
not seen, as no tick was due above the head, nor is one that falls while
the lane runs no tick or before its first. A replay reads a flow's history
through readers of its own and does not apply the rule
([Joins](joins.md#shadow) says what catches wrong audio there).

```mermaid
stateDiagram-v2
    state failed <<choice>>
    [*] --> Polling
    [*] --> failed: a sample range libmxl cannot place (BadRange)
    Polling --> Polling: head below the index, tick not due
    Polling --> Reading: head at or past the index
    Reading --> Polling: too few valid slices, tick not due
    Reading --> Ready: OK, own index, not INVALID, size fits, enough slices
    Polling --> failed: head below the index at the due time (Late)
    Reading --> failed: too few valid slices at the due time (Partial)
    Reading --> failed: TOO_EARLY, TOO_LATE, FLOW_INVALID, another index, INVALID, size does not fit
    failed --> Filled: the input declares a fill
    failed --> Missing: the input declares fill none
    Ready --> [*]
    Filled --> [*]
    Missing --> [*]
```

`Ready` hands the step the grain or samples in place. `Filled` degrades
the tick and stands for the input's declared fill; `Missing` degrades it
with no fill. The failure reason is telemetry, not the step's.

## Input state and source

A [lane](runtime.md#the-lane) runs one domain's ticks. In a
[replica set](runtime.md#replicas), the leader coordinates changes
through the log. A committed flow is the flow recorded there for an
input. A [joiner](joins.md#a-join) is a replica catching up with the set.

Each input also carries the set's state for the tick, the decision in
force at the tick's index and alike on every replica, which `process`
reads with `input_state`:

```mermaid
flowchart LR
    S{input state} -- Live --> R[read at the index]
    R --> RD[Ready, or Filled / Missing on a failure: degraded]
    S -- "Filled(fill): the set took it down" --> F[not read]
    S -- "Absent: the set refused its flow" --> F
    F --> FV{declared fill<br/>renderable here?}
    FV -- "yes, no repeat" --> FR[Ready: the fill, not degraded]
    FV -- repeat --> FP[Ready: the grain held, degraded]
    FV -- "fill none" --> FM[Missing, not degraded]
    FV -- "black, nothing to render" --> FF[Filled: empty, degraded]
```

A black fill renders the black grain of the flow the set committed for
the input, and never of a flow only this replica opened. Before the
set commits one there is nothing to render: the read fails with an
empty grain, on every replica alike, and the tick is degraded. The
grain has the size of the input's flow, which can differ from the
output's, as after a switch to a flow of another geometry: check its
length before copying it. `source` names the flow id and content
offset the input reads, never which member or node served the bytes.

| fill | failed read | content of a down or refused input |
|---|---|---|
| repeat | the last good grain, empty before the first | the same |
| black | the committed flow's black grain, empty before the set commits one | the same; a failed read with nothing to render |
| constant | the function's bytes | the same |
| empty | an empty grain or envelope | the same |
| silence | zeros on every channel for the samples a tick of the committed flow holds, none before the set commits one | the same |
| none | `Missing` | `Missing` |

A port declares the fills of its kind. Any other pair is refused in the
[descriptor](../reference/descriptor.md):

| kind | input | output |
|---|---|---|
| video | repeat, black, empty, constant, none | repeat, black, constant, none |
| data | repeat, empty, constant, none | the same |
| audio | silence, none | the same |
| event | repeat, empty, none | the same |

A repeat hands over a grain this replica read itself, and replicas can
hold other ones: the last grain before a source stopped may have reached
one engine alone, and one that joins while the input is away holds none.
A tick that repeats is therefore degraded in every input state, and its
digest covers the flow id, the index and the length of the grain held, or
that none is. Degraded ticks
[commit through on evidence](commit-and-withhold.md#evidence), so for as
long as the input stays away:

```mermaid
flowchart TD
    D[a tick repeats: digest of flow and grain held] --> E{digest equal to that of<br/>the first-ranked engine<br/>that can commit?}
    E -- yes --> C[commits through with it]
    E -- no --> W[withholds, and withdraws]
    W --> B{input read again?}
    B -- no --> D
    B -- yes --> R[resumes once a unit it computes<br/>equals the committed one]
```

- The engines that hold the grain of the first-ranked one commit every
  tick, each once it has seen what the others hold. If that engine is
  lost, the next in rank takes over, with the grain it holds.
- Engines that learned the [rank order](commit-and-withhold.md#the-rank-order)
  past its apply deadline rank alike. If all of them did, none is first:
  while they hold different grains every one withholds, until the input is
  read again or a new order applies.
- The digest covers the tick's fill, not the function state computed from
  the fills of earlier ticks. Once the input is read again the digest is 0
  on every engine, also on one whose state then differs.
- An engine that is in contact but decides no ticks gives no evidence, so
  the others withhold a repeated tick it leaves undecided to its hold end.
- An engine that restarts meanwhile holds no grain. It commits beside
  engines that hold none either, as on an open input whose flow never
  carried one, and withholds beside engines that hold one, until the input
  is read again.
- An engine in shadow hashes no degraded tick, so it stays in shadow until
  the input is read again or a naming puts it first, also where its output
  equals the committed one. If the engine that commits stops meanwhile, no
  tick is committed until a naming.
- While ticks repeat, the loss of any engine costs the ticks due within
  `w + M` of its last report that it did not report itself
  ([Evidence](commit-and-withhold.md#evidence)).
- An activation that routes the input to another flow drops the grain held
  of the flow before. One that names no flow closes the input: it holds no
  grain on any engine, and its repeat is an empty grain that degrades
  nothing. Neither does a repeat on an audio input, which
  reads `Missing`.

A constant fill's content is the bytes the function gives at set-up. On
an output it must be one grain of the output's flow; on an input it is
handed over as given, since no input flow is known when the lane is
built. An input constant without content refuses the lane.

### Committed flows

The set commits each input's flow as the digest of the definition most
engines read, with the definition only where the leader reads that flow
too. The digest is XXH3-64 of the definition's media: its format, media
type, rate, geometry and a data flow's ancillary data ids, `DID_SDID`,
with the keys of every object in name order and no whitespace
(`mfdk_mxl::flow::media` and `digest`). Copies of one flow
may differ in the other fields, such as the label and the lateness tags
of the output that wrote each, and have one digest. Where the committed
flow applies, each replica judges the media of a definition of that
digest off RT (`mfdk_rt::accept::judge`), the entry's or its own
flow's, and `accept` sees that media alone, so every replica that judges
judges alike:

```mermaid
flowchart TD
    C[committed digest D] --> H{definition of D held?<br/>the entry's, or its own flow's}
    H -- no --> U[unjudged: no read of the input is the set's]
    H -- "yes: its media" --> F{"media type not declared, frame above the cap,<br/>or not the declared channel count?"}
    F -- yes --> A[Absent]
    F -- no --> G{changes the geometry of<br/>an output that follows it?}
    G -- "yes: shape_change_breaking" --> A
    G -- no --> P{"the function's accept"}
    P -- refuses --> A
    P -- takes --> L[state from liveness]
```

A refusal names its reason, the cap's field, `shape_change_breaking` or
the reason `accept` gives, for status. An output that follows the input
keeps the geometry of the flow it was created from. The MFDK carries
out `accept`'s answer alike on every replica and decides nothing about
the content of a refused input beyond its declared fill.

Once a flow is committed, a live input reads only a flow of digest D,
a black fill renders D's definition and a silence has the length of a
tick at its sample rate. An input without a reader,
before its flow opens or once the opener detached it, reads no other
flow: its read fails as its peers' failed reads do, and a repeat fill
holds no grain of the detached flow. A read that cannot hand over what
the set's other replicas do fails apart from other failed reads in the
tick's digest, and its repeat or black fill is an empty grain and its
silence has no samples, so equal digests mean equal fills and the tick never commits through with a
replica that reads the set's flow:

- a read of a flow of another digest, and with a repeat fill any read of
  one, whatever the input's state;
- any read of an unjudged input, whatever its state;
- a black fill with nothing to render.

A joiner's replay ends its attempt at a tick with a read of the first two
kinds ([Joins](joins.md#the-replay-thread-and-the-hand-off)).

A flow's files and the slot header a read takes `grainSize` from are
written by another process. A reader takes each slot's size from the
flow when it opens: 4096 bytes for data, and for video the line length of
every plane, `sliceSizes`, times the lines of a frame, or of a field when
interlaced. It checks the files libmxl maps, or the input is
`Absent(Mismatch)`:

- a discrete flow has a grain slot. libmxl gives it one per grain of the
  domain's history, 200 ms by default, so a flow below 5 grains a second
  has none, and takes an index's slot modulo their count;
- every slot's file holds the slot's size after libmxl's header;
- an audio flow's file is every channel's ring of 32-bit samples, at most
  `u32::MAX` samples in all. libmxl multiplies the channel count by the
  ring's length in 32 bits and takes the sample size of a flow it opens
  as the file's length over that product.

A grain whose `grainSize` does not fit is `Malformed` and its payload is
not read.

libmxl places `count` samples ending at index `end` in a ring of `L`
samples at offset `(end + L - count) % L`, computed in `u64`, checks no
count of zero, and defines `u64::MAX` as no index (`MXL_UNDEFINED_INDEX`).
A sample range is refused as `BadRange` before libmxl is called when it is
empty or reversed, or when it ends above `u64::MAX - L`, where that sum
wraps. libmxl refuses a reversed range, whose wrapped count exceeds the ring;
an empty range, or one ending above that bound, it answers with a fragment
of a wrapped length, past the ring.

```
0                               u64::MAX - L              u64::MAX
|------------ end allowed ------------|-------- BadRange --------|
```

| read | video | data | audio |
|---|---|---|---|
| ready when | every slice valid | at least one slice valid | the range is under the head |
| malformed when | `grainSize` is not the slot's size | `grainSize` exceeds the slot | |
| view | the slot's size | `grainSize`, capped by the valid slices of a partial grain | two fragments per channel |

A view borrows the reader, but its bytes are its index's only until a
writer opens the slot for a later index, `grainCount` grains on, or
writes the same ring positions, a ring on, so a view is read within its
tick.

A grain good when it was read can be bad before `process` is done with it.
Once `process` returned and every input was read, the tick thread looks
at each grain the tick used again:

```mermaid
flowchart LR
    U[grain N, used] --> T{now before the end of<br/>grain N + grainCount - 1<br/>plus the earliest commit?}
    T -- no --> B[tick Suspect]
    T -- yes --> H{header read again:<br/>still grain N, valid?}
    H -- no --> B
    H -- yes --> G[tick stands]
```

The time limit is for a copy of a flow, whose slot can keep the header of
grain N and take bytes the producer wrote for a later one: a producer
that commits no earlier than its flow's
earliest commit tag says, 0 without one, reuses the slot from then on.
One that commits earlier is not covered. A tick made `Suspect` is
withheld by a replica and written as each output's fill by a singleton,
its input is reported as a failed read, and no later tick repeats the
grain. A replica whose tick was also withheld for another reason, such as
being late, still learns of it
([Commit and withhold](commit-and-withhold.md#bad-ticks-and-carried-state)). A replay ends
its attempt as `replay_too_slow` instead
([Joins](joins.md#the-replay-thread-and-the-hand-off)).

These still read as good:

- a grain of a copy whose ring is longer than its producer's, or whose
  earliest commit tag is older than the producer's, as a copy keeps the
  tags it was created with: the limit is then too late;
- a grain whose header shows every slice before its payload is there, or
  whose payload was cut short under a good header;
- audio written over while `process` uses it, as audio is not looked at
  again, or in the producer's ring before a copy took it.

## Writing a member flow

A replica writes only its own member flow of each output. Its id is

```
uuidv5(8ff3673d-e110-4192-97ee-847aa91e0b3c, <output flow id> NUL "replica-" <slot>)
```

with the output flow id hashed as the instance spells it, as the library
chart hashes it for the output's redundancy set. `check_listed`
recomputes a list of member flow ids and refuses one shorter than the
engines or an id that is not its slot's; extras serve a larger mode and
are unused. The runtime reads no listed ids in this version: it computes
its own slot's id from `MFDK_POD_NAME`.

| step | depth 1 | depth > 1 |
|---|---|---|
| step writes | the open grain, in place | one staging buffer |
| commit | the open grain | the buffer copied into the grain, at the fence's answer |

A data grain is zeroed before the step writes it, since libmxl resets
only the header of a reused slot, and commits its
[declared length](../reference/descriptor.md#length-of-a-data-grain) as its
`grainSize`. A video grain is not: it holds what an earlier tick left
there, which differs between replicas, so the step writes every byte of
it. It is the flow's grain size, whatever `grainSize` the slot's last
writer left in its header. An index at or below the last one committed
is refused as an overlap, a sample range libmxl cannot place as
`BadRange`. A writer checks the flow's files at open as a reader does,
and a flow that fails is a `Layout` error, exit 78. A tick the replica
cannot prove is written at its index, never left absent:

- a video or data grain flagged INVALID with no valid slice;
- an audio block of zeros, the bytes libmxl's own gap fill writes.

The flow does not mark such a block. The merge of an audio output finds it
by its content: where a member holds zeros on every channel and another
member that has written the same samples does not, it takes the other. A
run of zeros of 1 ms or more also waits, for a bounded time, for a member
that has yet to write those samples; a shorter one does not. Where every
member holds zeros, they are served.

libmxl treats an INVALID commit with no valid slice as partial and does
not move its own guard, so the writer's last index is the guard against
rewriting it.

## Flows of the process

| when | what |
|---|---|
| start | stale flows are collected: every flow no process writes that the pod's uid may open |
| create | the flow is created; one that exists after collection has a live writer in another process, and is taken over, or with another definition is an error naming the differing fields, exit 78; a lane that follows its inputs builds again instead, and audio against video or data exits 1 ([exit codes](runtime.md#exit-codes)) |
| a second writer for one flow id in the process, through any `Domain` on the directory | refused, exit 70 |
| another process commits to an output's flow after the process's first commit on it | the lane stops, exit 73 `foreign_writer` ([Scheduler](scheduler.md)) |
| exit | releasing the last writer of a flow deletes it |

On takeover the process opens the flow as a second writer. Rewriting
a committed index in place would escape a reader's index guard. The
lane advances its start if needed and logs `output.taken_over` when it
does. The first grain index must exceed the last committed grain index.
The first sample block can start at the sample head, the exclusive end
of the last write, or later.

What lies between that head and the first tick written still holds the
ring's turn before: old samples, and grains flagged valid under an old
index. libmxl clears a gap only between two commits of one writer. So the
first write fills it, as far back as a reader reaches: samples with zeros,
grains flagged INVALID.

```
   other writer        filled       this process
|-- its samples --|0 0 0 0 0 0 0|-- first tick --
                  head          start
```

Only commits by another writer after this process's first commit trigger
`foreign_writer`. The flow stays open when the other writer releases it.
Two singletons of one function given one flow id in one MXL domain therefore
stop each other in turn: the later one takes the flow over, one of the two
exits 73 and, restarted, takes it over again. The alert
[`MfdkForeignWriter`](../reference/observability.md) reports that.

libmxl opens each flow's data file with `O_NOATIME` to test whether a
process holds it. That open fails on another uid's file without
`CAP_FOWNER`, and libmxl counts such a flow as held, so collection never
touches other uids' flows and needs no capability. A process holding
`CAP_FOWNER`, such as root, collects every uid's stale flows. The
integration test of this starts its children under two unprivileged uids,
so it runs as root, as the CI container does.

A flow definition is the NMOS IS-04 flow document libmxl creates the flow
from: id, label, group hint, format, media type, rate, and the resolved
geometry. Video carries width, height, interlace mode, colorspace,
transfer characteristic and its components; audio is 32-bit float with a
channel count. The output's timing record is in its tags:

| tag | value |
|---|---|
| `urn:x-mfdk:write-lateness-ns` | `["<W>"]`: the starting W plus the raise allowance ([scheduler](scheduler.md)), in ns |
| `urn:x-mfdk:earliest-commit-ns` | `["<E>"]`: the starting E, in ns |
| `urn:x-mfdk:its-shift` | one `"<input port>=<d>"` per input, in byte-wise port order, d the input's content offset in its own index units; absent with no input |
| `urn:x-mfdk:ordered-merge` | `["true"]` where the members of a replicated output are merged in member order, `["false"]` where the first to arrive is taken, or for a singleton, which nothing merges |

W and E are decimal integer strings, `-` marking a negative one. A
writer that finds its flow existing leaves all four out of the
comparison, and the [flow's texts](#flow-texts), so a flow that differs
only in them is taken over. A flow taken over keeps the definition it was created from, the other
writer's W and E included, for as long as it exists.

An output's geometry comes from its descriptor entry: each dimension a
literal or a parameter the instance sets, or, for a followed geometry,
the width, height, interlace mode and colorimetry of the input's
committed flow definition. A definition without a transfer
characteristic is SDR, as IS-04 defaults it. The rate is never
followed. A parameter the instance does not set is a configuration
error.

An interlaced output writes one field a tick, so its domain runs at the
field rate, 50/1 or 60000/1001, the two libmxl takes, and its height is
even. A declared interlaced geometry at another rate is refused when the
engine starts. An output that follows an interlaced input of another rate
is not built: the [start hold](runtime.md#waiting-for-inputs-and-first-writes)
names the input `refused` with both rates. The flow definition and the NMOS
Flow name the frame rate, 25/1 or 30000/1001, as `grain_rate`. libmxl does
not say which field a grain is, so a function sees fields, not frames.

An input opens only a flow its caps take, the ones its NMOS receiver
announces: one of the media types, exactly the channel count, and a width
and height within a static frame cap. Any other flow is refused as
`media_type`, `channel_count`, `frame_width` or `frame_height`, and a followed geometry does not
resolve from such a flow, so a following output's ring, sized at the
cap, always holds the followed frame. A frame cap on an input that is
not video is refused when the lane is built.

A black grain is libmxl's v210 layout filled with black, Y 64 and Cb
and Cr 512: `(width + 47) / 48 * 128` bytes a line, one line per frame
line, or per field line for interlaced video. For `video/v210a` the key
plane follows, `(width + 2) / 3 * 4` bytes a line, every key value at
1023.

### Flow texts

An output's entry in [`mfdk.io`](../reference/chart.md#generating-a-chart) may
set the texts of its flow, each on its own:

```yaml
mfdk:
  io:
    - direction: Output
      port: count
      type: MxlFlow
      id: 3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b
      label: Studio 1 count
      groupHint: studio-1:Data
```

Without them the label is `<function> <port>` and the group hint comes from
the [declaration](nmos.md#port-groups-and-receiver-capabilities). The
description is always the label. The NMOS Flow carries all three and the
Sender the group hint; the labels of the Sender and the Source stay the
port's name.

A changed text shows once the flow is created anew. A flow taken over from a
writer that still holds it keeps the old one. Replicas may differ in them
during an update, and as they restart one by one, the merged flow never ends:
it can keep the old text while the NMOS Flow already shows the new one, until
whatever merges the members creates it anew.

The tag `urn:x-mfdk:function` holds `<function> <port>`. By it an output
refuses a flow of its id and media that another function or port writes, exit
78. Of a flow without the tag it compares the label with that text, which is
the label older releases gave it.

Releases up to 0.1.0-rc.2 do not know the tag. One that starts while a newer
release still writes the flow exits 78 with `exists with another definition:
tags`; once that writer has stopped, it starts.

## Event envelope

A replicated event output writes one data grain per tick, empty when the
tick has no events, so the merge compares and selects it like any data
grain. Little-endian:

```
0      4       5        6       8
+------+-------+--------+-------+--------+---------+--------+-----
| MFEV | ver 1 | 0      | count | len 0  | event 0 | len 1  | ...  zeros
+------+-------+--------+-------+--------+---------+--------+-----
  magic          reserved  u16     u16      len 0 bytes
```

The header is 8 bytes and each event adds 2, so an output of `capacity`
events of at most `maxEventBytes` needs `8 + capacity x (2 +
maxEventBytes)` bytes; the descriptor refuses one where that exceeds its
`maxBytes`. The SDK reader checks the magic, the version and every length
before it yields an event, and allocates nothing.

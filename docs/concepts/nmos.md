# NMOS IS-04 and IS-12

A function with IS-04 on (`d.nmos(Nmos::on())`) appears in NMOS as one
instance: every engine serves its resources on the IS-04 v1.3 Node API,
and one process registers them with a registry. The witness has no NMOS
role.

## Resources

| resource | one per | id parts |
|---|---|---|
| Node | instance | `node` |
| Device | instance | `device` |
| Source | output port marked `nmos_sender` | `source`, port |
| Flow | output port marked `nmos_sender` | `flow`, port, format |
| Sender | output port marked `nmos_sender` | `sender`, `mxl`, port |
| Receiver | input port marked `nmos_receiver` | `receiver`, `mxl`, port |

An id is the version 5 UUID, in the namespace
`6ba7b814-9dad-11d1-80b4-00c04fd430c8`, of the seed, namespace, instance
name and id parts joined by NUL bytes. An external system that knows
them computes the same ids. The chart passes the cluster seed from
`nmos.clusterSeed`, the release's namespace, and the release name as the
instance name. For the seed `example-cluster`, the namespace
`production-demo` and the instance `mixer`:

```
node                         308b51d0-2615-5300-9bb5-e1b360915e9e
sender/mxl/program-video     db3dd688-81d2-5503-9247-ac8c75580665
receiver/mxl/cam-a           45971d3a-bd84-5754-8e3f-18b445360dce
```

The format part tells two formats of one port apart:
`video:<w>x<h>{p|i}@<n>/<d>`, `audio:<rate>Hz/<channels>ch` or
`data:@<n>/<d>`. A Flow uses its own id and the output's MXL definition.
Its write lateness excludes the member flow's raise allowance. At a
committed timing change, the margin change moves both write lateness
and earliest commit. Changes in D and w move only write lateness.
A proposal changes neither. Write-ahead and input offsets stay fixed
for the instance. The Flow keeps the signed times and each input's
shift. A singleton publishes its raised margin on the next refresh.
Senders and receivers take the transport
`urn:x-nmos:transport:mxl`. The Node's and the Device's label is
`MFDK_NMOS_NODE_LABEL`, `<instance> <namespace>` by default.

With `MFDK_NMOS_CONTROL` set, the Device carries a control of type
`urn:x-mfdk:control/v1` whose `href` is that URL, the command API's base.
With IS-12 on, [its control](#is-12-device-model) comes first.
The chart sets it to `http://<release>.<namespace>:8080/api/v1`, the
release's Service. Its `authorization` is true unless `MFDK_AUTH_MODE` is
`off`.

The Node's `href` and API endpoint name the registrar's pod address.
Every resource's version is the TAI time of the log entry that named the
registrar, as `<seconds>:<nanoseconds>`, raised past the previous
registrar's, or the apply point of the timing in force when later; a
singleton's is its start time, or the time it served its latest raise. A
set's engines serve nothing until a registrar is named, then the same
bytes. A singleton names itself.

## Node API

The listener binds `MFDK_NMOS_LISTEN`, `0.0.0.0:8081` when unset, and
answers GET on `/x-nmos/node/v1.3/` with `self`, `devices`, `sources`,
`flows`, `senders` and `receivers`, each collection and each resource by
id. OPTIONS answers 200, as a browser's preflight needs, and every answer
allows any origin. A PUT of an existing Receiver's deprecated `target`
answers 501; any other method 405. An error carries the NMOS body
`{"code", "error", "debug"}`.

## Registration

The singleton registers; in a set, the engine that leads within its
quorum lease does, once an entry of its own term is committed and
applied, so everything an earlier leader got committed is in its state.
It commits a `Registrar` entry with its ordinal and pod address before
it registers, and a `Registered` entry with each resource's type, id and
version once the registry holds them, again at each step until the log
holds it. A `Registered` entry counts only while the registrar that
wrote it is the one named. Both travel in the snapshot. A set's first
registrar commits an empty `Registered` entry before any request and
starts fresh; every later one, the same engine started again included,
heartbeats first, as its predecessor may have registered without
recording it, never DELETEs the Node it finds, and posts every resource
again, as a request in flight at the change may have left one stale
under a live Node. Each request is sent only while the registrar leads
in the term it read the log in, and an empty set of documents sends
nothing. A singleton
keeps what it registered in memory, not in its journal: started again,
it finds its Node at the registry, DELETEs it and registers in full.

```mermaid
stateDiagram-v2
    [*] --> fresh: no registration in the log, recorded as begun
    [*] --> held: a Registered entry in the log
    fresh --> registered: POST Node 201, then the rest
    fresh --> registered: POST Node 200, DELETE it, POST all
    fresh --> registered: no answer, the next registry, heartbeat first, POST all
    held --> registered: heartbeat 200, DELETE what is gone, POST all
    held --> registered: heartbeat 404, POST all
    registered --> registered: heartbeat every 5 s, POST what changed
    registered --> registered: heartbeat 404, POST all
    registered --> registered: a resource refused, held back until it changes
    registered --> registered: stopped part way, heartbeat, then what is left
    registered --> registered: no answer, heartbeat at next registry, POST all
```

### Finding a registry

A nonempty `MFDK_NMOS_REGISTRY` supplies the complete list of HTTP
URLs in priority order. Even if every URL fails, the registrar stays
with that list.

With no URLs, the registrar looks up `_nmos-register._tcp` in the
search domains from `/etc/resolv.conf`, in order. It uses the first
usable answer and retries truncated unicast replies over TCP. Long
searches continue on the next turn. Registration pauses until discovery
has checked every instance in the answer. Each record lasts its TTL
from the turn that asked for it. If a record an endpoint needs has
expired when the search ends, discovery asks once more for the PTR
record and the expired records, keeps the rest, and uses that second
answer even if part of it has expired again. A unicast record with
TTL 0 counts for its own search only; multicast drops TTL 0 records.

Only a local process tries IPv4 multicast DNS in `.local`. This requires
a loopback `MFDK_POD_IP` and neither `MFDK_POD_NAME` nor
`KUBERNETES_SERVICE_HOST`. A unicast service advertisement suppresses
multicast even when the advertised API is incompatible.

```text
PTR -> service instance -> SRV -> host and port -> A or AAAA
                        -> TXT -> compatibility and priority
```

The TXT record must advertise `api_proto=http`, `api_auth=false`,
`v1.3` in `api_ver` and a `pri` from 0 to 99. Lower numbers come
first. Development registries (100 and above) need explicit URLs.
Ties use a randomized order stable across refreshes. The shortest
record lifetime sets the next refresh. With no compatible registry,
the Node API stays up and discovery retries after 1, 2, 4, 8 and
then 10 seconds.

### Changing registries

A timeout or server error moves registration to the next endpoint
after a delay that doubles from 1 to 10 seconds, and starts again at 1
when the failed step registered or removed something. DNS refresh
preserves the delay and the pending endpoint while it remains listed.

The registrar remembers child IDs for up to 64 withdrawn addresses
for 10 minutes, dropping the oldest first. After eviction, the registrar
cannot remove stale children known only from that address.

After each switch the registrar heartbeats first. A 200 confirms the
Node exists.
The registrar removes obsolete children known from either registry and
reposts all current resources without deleting the Node. A 404 starts
a full registration.

A step that stops part way, at a timeout, a server error, a 401, 403,
408 or 429, keeps what the registry accepted, and the next step at that
registry sends only what is left. So a registry that takes fewer
resources in a row than the instance has still gets all of them, as do
two registries that fail in turn: each is asked again before it drops
the Node, about 12 s after a heartbeat.

One document that is always answered with a server error, a timeout, 408
or 429 holds back those after it. With several registries a server error
or timeout also changes registry each time, so the Node itself then
comes and goes at each of them.

The registrar keeps what a registry accepted for each address until a
registration completes at another one, or one answers a heartbeat with
404 or the Node with 201: they may share their records, so everything is
then posted again after a switch. Every step but the first of a new
registration starts with a heartbeat, and a registry that answers no
request beyond that one gets no further.

### Refused requests

| answer | what the registrar does |
|---|---|
| 401, 403, 408, 429 | asks again after the backoff, a heartbeat first. It does not read `Retry-After` |
| 409 to a heartbeat or the Node, which is registered under another API version | only heartbeats, one after each backoff, until the answer is no longer 409 |
| any other 4xx to a heartbeat | heartbeats again after the backoff |
| any other 4xx to a POST or DELETE of a resource, and a 409 to any but the Node | holds that resource back and goes on with the others and the heartbeats |

A resource held back is sent again when it changes, when the registry
answers a heartbeat with 404, or at another registry. A registry takes
a Device only while it holds the Node, and any other resource only while
it holds the Device. So while the registry has no version of a refused
parent, the resources under it wait too; with an earlier version there,
they go on. A 201 to a changed Node or Device says that the registry had
lost it, so the resources under it are all sent again. A refused Node of
which the registry has no version ends the requests until the Node
changes. The registrar stays, as a successor would send the same
documents.

An engine that stops leading stops heartbeating without a DELETE.
When the set stops (`stop` or `all departing`), it attempts a DELETE
at every current registry after the last step completes. A roll keeps
the Node registered. A stopped singleton leaves its Node to expire.

Snapshot format 10 requires a [fresh set](../guides/upgrade.md#a-running-set).

## IS-12 device model

With IS-12 on as well (`Nmos::on()` sets IS-04, IS-05 and IS-12), the
Node API's listener takes WebSocket upgrades on `/x-nmos/ncp/v1.0`,
and the Device lists that endpoint as its first control,
`urn:x-nmos:control:ncp/v1.0` at `ws://<MFDK_POD_IP>:<port>/x-nmos/ncp/v1.0`
without authorization. A session speaks the IS-12 control protocol:
commands, subscriptions and PropertyChanged notifications.

Every engine serves the same model:

```text
oid 1  root                    NcBlock
    2    DeviceManager         NcDeviceManager
    3    ClassManager          NcClassManager
    4    receiver-monitors     NcBlock
           <input name>        NcReceiverMonitor, one per input with an NMOS role
         sender-monitors       NcBlock
           <output name>       NcSenderMonitor, one per output with an NMOS role
         <worker role>         NcWorker, one per declared worker
```

oids follow this order, so a release that declares another port or
worker moves the oids after it. Only 1 to 4 are served with
`constantOid` true. An object's role path, such as
`root/receiver-monitors/<input name>`, stays the same as long as its
port or worker is declared under that name.

Each monitor touches its IS-04 Receiver or Sender. The class manager
answers from the MS-05-02 and monitoring feature set models embedded
at build time. The device manager names the function as manufacturer
and product, its compute version as revision. Monitors report inactive,
all links up, zero counters and no messages. A counter reset is
recorded in the log and changes nothing a controller reads.

Workers are declared with `d.nmos_worker("<role>")`, or
`mfdk_d_nmos_worker` in C, which needs IS-04 and IS-12, and appear in
the descriptor as `nmos.workers`. A role is lower case letters, digits
and `-`, unique, and not a block's. A worker's `enabled` property is
stored, served and notified; it does not reach the function and has no
effect on what the function does.

### IS-12 writes

A Set of a writable property and a counter reset travel through the
command log as a command of the framework, applied at its commit:

```text
session --Set--> engine --command--> leader --entry--> every engine applies
session <--200-- engine, once applied   subscribers on every engine notified
```

The session answers once the write applied, or 500 with the refusal's
reason. A write needs the command API served (`MFDK_API_LISTEN`), and
the leader enables it once every engine announces it, so a set with an
older engine refuses it. The command API lists none of these writes.

The log and its snapshots hold each value under the object's role path,
so a value stays with its object across a rolling release. A value of an
object the release no longer declares is kept, not served, and counts
towards the bound below until the set starts fresh.

| the change | status |
|---|---|
| of a read-only property, or of an item of a sequence | 405 |
| of the wrong type, or a string over its `maxCharacters` | 417 |
| without an `id` or a `value` | 400 |
| past the bound on all values, or refused by the log | 500 |
| past the writes an engine takes a second | 503 |

Every applied write leaves one
[audit record](../reference/http-api.md#audit), and so does one answered
`not_applied`, which can still apply. A refused change leaves an
`nmos.write_refused` event instead, under the event rate limit, whose
`count` is the refusals since the one before it. The protocol names no
client, so no client can fill the log with refusals.

### IS-12 limits

IS-12 and MS-05-02 set no sizes. Each object names the length of its
strings in `runtimePropertyConstraints`, as MS-05-02 defines it.

| limit | value | past it |
|---|---|---|
| a string value | 128 characters | 417 |
| all values and resets held, with their role paths | 32 KiB | 500, `too_large`; what is held stays |
| a message or frame from a controller | 64 KiB | the session ends |
| commands in a message | 64 | an error message with status 413, and none runs |
| an answer | 256 KiB and one value | each further value is answered 413; writes still run |
| writes an engine takes, over all sessions | 256 at once, then 20 a second | 503, and the write never reaches the log |
| sessions of an engine | 16 | HTTP 503 |
| no frame from a controller, which is pinged every 7.5 s | 30 s | the session ends |

Every engine applies the bound on the values held at the same log entry.
These writes take no room from the
[pending commands](commands.md#admission) of the function.

## Configuration

| variable | needed |
|---|---|
| `MFDK_NMOS_INSTANCE` | without it IS-04 stays off and `nmos.unregistered` says so |
| `MFDK_NMOS_SEED`, `MFDK_NAMESPACE`, `MFDK_POD_IP` | with `MFDK_NMOS_INSTANCE`; missing, the start is refused with exit 78. The seed is needed without a registry too, so no id changes when one is added |
| `MFDK_NMOS_REGISTRY` | comma-separated HTTP URLs, port 80 unless given, empty for [DNS-SD](#finding-a-registry). Any other scheme refuses the start |
| `MFDK_NMOS_LISTEN`, `MFDK_NMOS_NODE_LABEL`, `MFDK_NMOS_CONTROL` | optional, as above |

## Port groups and receiver capabilities

A Sender, its Flow and its MXL member share the BCP-002 group hint
`urn:x-nmos:tag:grouphint/v1.0`. Receivers use the same convention.
The value is `<group>:<role>`. The group defaults to the individual
port name, including for a family member. The role defaults to
`Video`, `Audio` or `Data` (also for events). Set the same group on
related ports. After expanding families, startup rejects duplicate roles
within a group among Senders or among Receivers. A Sender and a Receiver
can share a role. Leave the group unset for a family with multiple
members so each gets its own group. Neither part can be blank
or contain a colon.

For example, with IS-04 enabled, pair a video input with an audio input
by calling `.group("feed")` on both. To distinguish two audio inputs,
add `.role("Main")` and `.role("Alternate")`.

```rust
d.input(video)
    .formats(["video/v210"])
    .caps(Caps::video(["video/v210"]).frame(1920, 1080))
    .group("feed")
    .nmos_receiver();
```

Audio Receivers require `audio/` media types and video Receivers
require `video/` media types. Ancillary `video/smpte291` is data.
The flow format must also match the Receiver kind.

The Receiver advertises every declared format unless static or
[planned caps](../reference/declarations.md) select a subset.
BCP-004 `caps.media_types` lists that selection. One entry in
`caps.constraint_sets` combines the media types with maximum video
width and height or an exact audio channel count. In the example a
1280 by 720 frame fits. A 1920 by 1200 frame exceeds the height limit.

The Receiver tag `urn:x-mfdk:read-lateness-ns` is the current margin
minus write-ahead in signed nanoseconds. A margin change updates it
with the resource version. `urn:x-mfdk:read-offset` is the input's
content offset in index units.

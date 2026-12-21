# NMOS IS-04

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

With `MFDK_NMOS_CONTROL` set, the Device carries one control of type
`urn:x-mfdk:control/v1` whose `href` is that URL, the command API's base.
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
    registered --> registered: no answer, heartbeat at next registry, POST all
```

`MFDK_NMOS_REGISTRY` lists registries as comma-separated `http://`
URLs in priority order. A registry that does not answer or answers
with a server error is left for the next one, after a backoff from 1 s
doubling to 10 s. After each switch, including a return to a previous
registry, the registrar heartbeats first. A 200 confirms the Node exists.
The registrar removes obsolete children known from either registry and
reposts all current resources without deleting the Node. A 404 starts
a full registration. A 401 or 403 is asked again after the
backoff, a heartbeat first. A 409, a Node registered under another API
version, holds the registration: each step after the backoff only
heartbeats, until the answer is no longer 409. Any other 4xx refuses
the documents, which are not sent again until they change; the
registrar stays, as a successor would send the same documents. An engine that stops leading
stops heartbeating without a DELETE. A set deletes its Node at every
registry when a departure is classified as a stop of the set (`stop` or
`all departing`), never in a roll; the DELETE waits for a step in
flight, and no step runs after it. A singleton sends no DELETE on stop:
on a stop its heartbeats end and the registry's expiry removes the
Node.

Snapshot format 9 requires a [fresh set](../guides/upgrade.md#a-running-set).

## Configuration

| variable | needed |
|---|---|
| `MFDK_NMOS_INSTANCE` | without it IS-04 stays off and `nmos.unregistered` says so |
| `MFDK_NMOS_SEED`, `MFDK_NAMESPACE`, `MFDK_POD_IP` | with `MFDK_NMOS_INSTANCE`; missing, the start is refused with exit 78. The seed is needed without a registry too, so no id changes when one is added |
| `MFDK_NMOS_REGISTRY` | empty: the Node API is served, nothing registers (`nmos.unregistered`); a URL of another scheme than `http` refuses the start |
| `MFDK_NMOS_LISTEN`, `MFDK_NMOS_NODE_LABEL`, `MFDK_NMOS_CONTROL` | optional, as above |

Registry discovery by DNS-SD is not implemented: only the configured
URLs are used.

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

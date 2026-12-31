# NMOS IS-04, IS-05 and IS-12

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
That id is not the MXL flow id: a controller takes `mxl_flow_id` from
`transport_params` in the sender's `/active`. A PATCH with an id no flow
has is accepted, and the input reads its fill.
The Flow's write lateness excludes the member flow's raise allowance. At a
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
allows any origin. The port takes 16 connections at once, beside the
IS-12 sessions, and closes another without an answer and without reading
its request, which so has no effect. A bulk request changes many ports
over one connection. A PUT of an existing Receiver's deprecated `target`
answers 501, any other PUT 404, and any other method 405. An error
carries the NMOS body `{"code", "error", "debug"}`.

At a first start with an input whose flow is absent, neither this
listener nor the command API is up until the wait for inputs ends, up to
120 s; `/status` shows `startHold` meanwhile. Where an output's geometry
follows the input, this listener stays down until its flow is there, so
that input cannot get its first flow over IS-05.

## Connection API

With IS-05 declared (`nmos.is05`, on by default) and the command API
listening (`MFDK_API_LISTEN`), the Node API's listener, port 8081 in the
chart, serves the IS-05 v1.2 Connection API at
`/x-nmos/connection/v1.2/` for every sender and receiver, with the MXL
transport parameters `mxl_flow_id` and `mxl_domain_id`. The Device lists
it as an `urn:x-nmos:control:sr-ctrl/v1.2` control at the registrar's
address.

| endpoint | answer |
| --- | --- |
| `constraints` | a sender: its output flow and the domain; a receiver: the domain, any flow |
| `staged`, `active` | from the replicated state, the same on every replica that has applied the same log |
| `transporttype` | `urn:x-nmos:transport:mxl` |
| `transportfile` | 404: MXL has none |
| `bulk/senders`, `bulk/receivers` | POST, one code per port; 400 for a body that names a port twice |

**It takes no credentials.** Whoever reaches the NMOS port can switch
outputs off and route inputs elsewhere, a page of any web origin included,
also where the command API asks for a sign-in. To close it, limit who
reaches the port with the chart's `networkPolicy.enabled` and
`networkPolicy.nmosFrom`, or declare `nmos.is05` false before the first
install. A set that ran with IS-05 refuses an update that turns it off:
the update removes the commands `mfdk.is05.*` its log has enabled, so the
new engine exits 78. Turning it off then takes a
[new installation](limits.md#which-updates-keep-the-output), which
interrupts the output and loses the connections made over IS-05, the
commands and the state.

Every PATCH that changed something, or still can, leaves one
[audit record](../reference/http-api.md#audit) per port. A refused one
leaves an `nmos.write_refused` event instead, under the event rate limit,
whose `count` is the refusals since the one before it. An engine takes 256
such PATCHes at once, then 20 a second, and answers 503 past that; a cancel
is not counted. So no client can fill the log. IS-12 writes are counted
apart at the same rate, so an engine takes 40 writes a second over both,
and each engine of a set counts its own.

After a 503 or a 500 read `/staged` before sending again: a leader lost
after it took the command may have committed it. On a singleton only the
500 [leaves that open](reducer.md#what-a-singletons-answer-promises).

A PATCH is merged with what is staged when it is received, and the log
takes the whole result. Of two PATCHes of one port at the same time, the
one committed later can therefore put back a field the other changed. If
it activates, it can undo the activation of the other, though that was
answered 200; if it only stages, the next activation can. A controller that
shares a port with another reads `/staged` and `/active` afterwards.

A cancel is a command and applies about one
[stamp lead](commands.md#stamping) after it is sent. An activation due
before that stays pending in `/staged` until its instant, but the cancel
answers 500, stages nothing, and the activation applies. After the 200 to
a cancel the port stays locked for some tens of ms, until the log releases
it: a PATCH in that time answers 423, so send it again.

A port starts with the flow configured for it, enabled when it has one.
A release that configures another flow for an output, or another domain,
changes those ids in `staged` and `active` as well. Another flow for an
input is not read once the input was connected over IS-05: the connection
in the log stands.
The domain id is the `id` of the domain's `domain_def.json`, read again
every 10 s while it cannot be. Until it is read the process is not ready
and logs `nmos.domain_unread` once. The agent that manages a node's
domain writes that file; the chart writes one into a domain that is the
pod's own `emptyDir`.

```text
PATCH staged
  -> no object, or no valid activation        400
  -> an activation pending on the port        423, but mode null cancels it,
                                              200 whatever is staged, or 500
                                              once it is too late
  -> schema and constraints                   400
  -> receiver left enabled: a flow in the     400 (an absent flow passes)
     domain that its caps refuse, at a rate
     it cannot read, or past margin_ceiling
  -> activation: "auto" resolved, or          500
  -> the port's IS-05 command to the log      503 with no leader,
                                              before every engine takes it,
                                              or past the write rate;
                                              500 while its commit is unknown
       no activation                          200, staged at commit
       immediate                              200 once its instant passed,
                                              500 while its fate is unknown
       scheduled, absolute or relative        202
       over 24 h ahead                        400
```

`margin_ceiling`: the write lateness a flow publishes in its MXL
definition sets the margin its reader needs. An instance raises its
margin to that only within its raise allowance, so a flow that needs more
is refused with the margin needed and the write lateness the outputs
publish. In a set the contact window takes the same allowance first, so
with the default of 1 ms even a small raise can be refused. To take such a
flow, install anew with it configured for the input, or with a larger
`timing.raiseMs`. Where the configured flow sets the starting margin and both
flows are merged alike, that is at least the difference between their write
latenesses, the tag `urn:x-mfdk:write-lateness-ns` in their definitions. A set
needs as much more as its contact window has to grow past 6 ms
([Engines far apart](limits.md#operation)), and a few ms of reserve, as the
round trip and the lateness of a report change with the load. A larger
`floorMs` helps only where the input has no flow at the first start. A flow that
publishes none is admitted. So is one whose definition is not in the domain
on the replica that took the PATCH: the lateness its IS-04 Flow carries is
not looked up at a registry.

The replica looks the flow up by name before it answers, also for a PATCH
that only stages. A domain whose lookup of a missing flow waits holds the
answer for up to 1 s, and an immediate activation applies that much later.
A flow such a domain brings only after that passes as an absent one does.
While 16 of these lookups are under way, a flow the domain does not list
passes so at once.

An input without a flow at the first start leaves room for a later
connection: with the defaults to a singleton without inputs and to a set
without inputs whose output is audio or merged by first arrival
([Margin floor](verification.md#margin-floor)). A source that waits for
inputs of its own publishes a later lateness and can need more. For it
install with a larger `floorMs` on the input; an instance keeps the
margin it started with. The reserve delays the outputs and every command,
by up to 53.2 ms with audio and 80 ms with 25p video, for the instance's
life, also if no flow ever comes or one that needs less. For an input that
stays off set `floorMs: 0` before the first install; a flow that names a
lateness and needs more than the raise allowance is then refused later.

Each PATCH is a command `mfdk.is05.<sender|receiver>.<port>` in the log.
It is taken only here: the command API neither lists nor accepts it. A
relative time counts from the receipt, one instant for all ports of a
bulk, and is absolute from there on. The immediate activations of a bulk
are sent together but are commands of their own, so they can apply at
different ticks. An activation, immediate or scheduled, locks its port on
every replica until it applies. A scheduled activation is restamped or voided
`activation_late` like any scheduled command.

Every replica stages a PATCH's parameters at its commit and makes an
activation's parameters active at its apply point, which
`activation_time` names. From the first tick that starts there:

| active | input | output |
| --- | --- | --- |
| `master_enable` true and a flow | reads that flow | is written |
| `master_enable` false, or no flow id | reads nothing and renders its fill | computes its ticks and writes none of them |

```mermaid
sequenceDiagram
    participant L as log
    participant R as reducer
    participant O as opener thread
    participant T as tick thread
    L->>R: activation committed, apply point A
    R->>O: the new flow, ahead of A
    O->>T: its reader, beside the one in use
    R->>T: change at the first tick from A on
    T->>T: swap the reader and the flow id
    T->>O: hand the old reader back
```

A flow absent at A is a failed read and rendered as the input's fill
until it is there. A flow of the format in use switches without a missed
tick when its reader opened in time. One of another format fails its
reads until the set commits its definition, and is refused where the
input or an output that follows it cannot take it. An input switched off
renders its fill, the black or silence of the flow the set committed
last, and its state in `/status` and `mfdk_input_state` is `disabled`.
Routed again, the input counts as
live at A whatever was seen of the flow before. A process that starts
later starts on the flows then active.

Until the tick the opener looks at the new flow every 100 ms, and asks
for an absent one [by name](scheduler.md#the-tick-loop), so one
created again meanwhile is opened anew and read as it is then. A flow
created again while an input reads it is read again after the stall time,
2 s or 50 ticks if that is longer, and once every input that read it let
go of the old one. One whose source comes back without creating it again is
read again shortly after its head moves on. A flow of another kind or rate than the input reads, which the PATCH could not see
yet, opens no reader: its reads fail and the reason is logged.

`/delivering` says `disabled` of an output that is switched off, which
does not make the process unready. No replica has content of it to
compare, so one that joins a set whose hashed outputs are all off takes
its place, as with outputs at identity L2, once it computed a whole unit.

In IS-04 the port's `subscription.active` is its active `master_enable`,
up to about 1 s later, as the Node API's resources are rebuilt once a second.
A receiver names its `sender_id` only while active; a sender's
`receiver_id` is always null, as IS-04 keeps it for a sender that pushes
to one receiver. The versions of the Device, senders and receivers rise
to the activation's apply point.

An activation applied at a tick that `process` or `derive` faults on is
voided with the tick's other commands: every replica goes back to the
connection before it.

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
URLs in priority order. To try one, run the public registry image the
kind suite uses, named in
[`nmos-registry`](../../crates/mfdk-kind/nmos-registry); it serves on port
8010. Even if every URL fails, the registrar stays with that list. A host
name is resolved for each request, and its addresses are tried until one
accepts the connection: first the one that accepted the last request of
the same step, then in the order the resolver gives. They share the
request's 2 s to connect, so an address that never answers takes its part
of them once a step.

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
at every current registry after the last step completes, and goes on
stopping after 2 s where one does not answer. A roll keeps
the Node registered, also when an engine already replaced is evicted
while another rolls. A stopped singleton leaves its Node to expire.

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
and product, its compute version as revision. The monitors report what
the engines [observe of their ports](#status-monitors).

Workers are declared with `d.nmos_worker("<role>")`, or
`mfdk_d_nmos_worker` in C, which needs IS-04 and IS-12, and appear in
the descriptor as `nmos.workers`. A role is lower case letters, digits
and `-`, unique, and not a block's. A worker's `enabled` property is
stored, served and notified; it does not reach the function and has no
effect on what the function does.

### Status monitors

Each monitor reports the statuses of BCP-008-01, for a receiver, or
BCP-008-02, for a sender. The engine records what each tick read and
wrote in [libmxl-monitoring](../reference/domain-runtime.md#libmxl-monitoring),
which judges the record of each port once a second. An engine that serves
IS-12 and cannot load the library refuses the start, exit 78.

| status | reports |
|---|---|
| `linkStatus` | whether the MXL domain's directory is there, also of an inactive port; in a set, whether each engine is and reaches it |
| `connectionStatus` of a receiver | whether its flow delivers, and units that were missing, lost or late |
| `transmissionStatus` of a sender | whether its ticks are committed. A withheld tick and a failed write are errors: a withheld one reads `1 failed commit: 1 write_error`, or `flow flow_error` where it was the last before the judgement |
| `externalSynchronizationStatus` | in a set, whether the engine's clock is verified; not used by a singleton. `synchronizationSourceId` is null in a set, whose source the engine does not know, and `internal` on a singleton |
| `streamStatus` of a receiver, `essenceStatus` of a sender | what is wrong with the content: invalid, incomplete, of the wrong size or format. A tick a singleton filled, as after a pause, reads `1 grain without input in time`, also of a function without inputs |
| `overallStatus` | the worst of them |

A worse status is reported with the next judgement and counted as a
transition; a better one is reported once it held for
`statusReportingDelay`, 3 s until a controller sets it. The message says
why a status is not healthy, and after the recovery what it was, after
`Previously: `. The counter methods answer a receiver's lost and late
units and a sender's transmission errors.

```text
            no flow configured,                 activation with a flow
            or switched off over IS-05
 +----------------------------------+        +---------------------------+
 | Inactive: overall, connection or |------->| Healthy, and for          |
 | transmission, stream or essence  |        | statusReportingDelay no   |
 |                                  |<-------| worse; counters and       |
 +----------------------------------+        | messages start over       |
                                             +---------------------------+
```

An [activation](#connection-api) applies to the monitor from
the tick it applies to the port. One that connects the port starts its
counters, transitions and messages over, unless a controller set
`autoResetCountersAndMessages` to false; one that switches it off leaves
them. A restarted engine takes the activation in force from the log.

Each engine exports the statuses it reports as
[`mfdk_nmos_monitor_status`](../reference/observability.md#metrics).

#### In a set

The Node names one engine, the registrar, and a controller's session moves
with it. Every engine reports the statuses of the set, not its own:

```text
each engine: judges its own port once a second
      |  level, cause and counts, in the contact reports
      v
every engine: merges the engines' records half a second later
      |
      +-> statuses, messages: alike on each
      +-> transitions, counters: one engine counts, the others adopt
```

The engines cover for each other as redundant interfaces do. Each status
is healthy while every engine's is, partially healthy while at least one
engine's is, and otherwise that of the best engine. The message names the
engines at fault.

| state of the set | `connectionStatus`, `transmissionStatus` | `linkStatus` | message |
|---|---|---|---|
| one engine without input | partially healthy | all up | `engine 1: ` and what its library says |
| every engine without input | unhealthy | all up | each engine's |
| one engine down, or restarting for longer than 2 s | what the others report | some down | `engine 1: does not report` |
| a roll | what the engines that run report | some down for each engine away, then all up after `statusReportingDelay` | as above |
| another engine leads | no change | no change | no change |

Expected are the engines that vote; the witness has no ports and counts
in nothing. An engine within its reporting delay after its start or an
activation does not count towards a status yet. An engine cut off from
the others reports what it can tell: itself, and the others' links down.

- Counters are the sum over the engines: a unit that three engines miss
  counts three times, one that another engine had still counts once.
- One engine counts, the one of the lowest replica id past its reporting
  delay. The others take over its totals ten times a second, so a
  controller that moves to another engine, or to one just restarted,
  reads on from the same values. What was counted in the last moments
  before an engine is lost can be missing. Where the counting engine
  changes while another is cut off from it, what that one counted before
  can be added again once it is back.
- The totals are in memory: they start over when every engine stops at
  once.
- A counter reset and an activation start the totals over on every engine.
- The merge knows no single unit. Engines that all miss some unit in the
  same second read unhealthy, also where each missed another one and the
  set has them all.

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
related ports. An instance can set the hint of an output's flow
([Flow texts](mxl-io.md#flow-texts)). After expanding families, startup rejects duplicate roles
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

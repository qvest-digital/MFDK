# NMOS IS-04

A function with IS-04 on (`d.nmos(Nmos::on())`) appears in NMOS as one
instance: every engine serves its resources on the IS-04 Node API, and
one process registers them with a registry. The witness has no NMOS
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
`6ba7b814-9dad-11d1-80b4-00c04fd430c8`, of the cluster seed, namespace,
claim and id parts joined by NUL bytes. An external system that knows
them computes the same ids. The chart passes the release name as the
claim, so the ids are the claim's only where the release is named after
it.

The format part tells two formats of one port apart:
`video:<w>x<h>{p|i}@<n>/<d>`, `audio:<rate>Hz/<channels>ch` or
`data:@<n>/<d>`. A Flow is the output's MXL flow definition with these
ids; its id is never the MXL flow id. Senders and receivers take the
transport `urn:x-nmos:transport:mxl`.

The Node's `href` and API endpoint name the registrar's pod address.
Every resource's version is the TAI time of the log entry that named
the registrar, as `<seconds>:<nanoseconds>`, raised past the previous
registrar's. Once the registrar is named, every engine serves the same
bytes. A singleton names itself and takes its start time.

## Node API

The listener binds `MFDK_NMOS_LISTEN`, `0.0.0.0:8081` when unset, and
answers GET on `/x-nmos/node/v1.3/` with `self`, `devices`, `sources`,
`flows`, `senders` and `receivers`, each collection and each resource by
id. Every answer carries `Access-Control-Allow-Origin: *`.

## Registration

The singleton registers; in a set, the engine that leads within its
quorum lease does. It commits a `Registrar` entry with its ordinal and
pod address before it registers, and a `Registered` entry with each
resource's type, id and version once the registry holds them, so a
successor continues the registration. A singleton keeps no log: started
again, it finds its Node at the registry, DELETEs it and registers in
full.

```mermaid
stateDiagram-v2
    [*] --> fresh: no registration in the log
    [*] --> held: a Registered entry in the log
    fresh --> registered: POST Node 201, then the rest
    fresh --> registered: POST Node 200, DELETE it, POST all
    held --> registered: heartbeat 200, DELETE what is gone, POST what changed
    held --> registered: heartbeat 404, POST all
    registered --> registered: heartbeat every 5 s
    registered --> fresh: heartbeat 404
```

`MFDK_NMOS_REGISTRY` lists registries as comma-separated `http://`
URLs in priority order. A registry that does not answer or answers
with a server error is left for the next one, after a backoff from 1 s
doubling to 10 s. With one registry the next step heartbeats first and
continues; at the next registry it registers in full. A refusal (400)
registers in full again. An engine that stops leading stops heartbeating
without a DELETE. A set deletes its Node when a departure is classified
as a stop of the set (`stop` or `all departing`), never in a roll; the
DELETE waits for a step in flight, and no step runs after it. A
singleton never deletes its Node: on a stop its heartbeats end and the
registry's expiry removes the Node.

With an empty `MFDK_NMOS_REGISTRY`, the Node API is served and nothing
registers (`nmos.unregistered`). A missing `MFDK_NMOS_SEED`,
`MFDK_NMOS_CLAIM`, `MFDK_NAMESPACE` or `MFDK_POD_IP`, or a registry URL
of another scheme, refuses the start with exit 78.

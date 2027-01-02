# Kind runner

`mfdk-kind` brings up a kind cluster for a checkout, runs the kind cases
against a function's chart and images, writes a report, and deletes the
cluster.

```mermaid
flowchart LR
    up["kind create cluster<br/>name from the checkout path"] --> knd["MFDK-KND-001<br/>nodes Ready, evidence"]
    up --> setup["kind load images<br/>apply CRDs<br/>render the chart"]
    setup --> red["selected installation cases"]
    knd --> down["kind delete cluster"]
    red --> down
    down --> report["report.json, exit code"]
```

The runner deletes an existing cluster with the [same name](#cluster).
Preview the name from the checkout root before either run:

```sh
hash=$(printf '%s' "$(pwd -P)" | sha256sum | cut -c1-8)
echo "mfdk-$hash"
kind get clusters
```

Stop if that name is in use. The runner has no name override. If a
specific prefix is required, use [Deploy](../guides/deploy.md) for a
manual smoke test and substitute an unused name throughout.

```sh
mfdk-kind --descriptor FILE --node-image REF --case MFDK-KND-001
mfdk-kind --descriptor FILE --library DIR --node-image REF \
    --image REF [--load REF]... [--crd FILE]... [--case ID]... \
    [--function] [--checkout DIR] [--out DIR]
```

| flag | what it gives |
|---|---|
| `--descriptor` | the function's `mfdk.descriptor.json` |
| `--library` | the `mfdk-chart` library chart, packaged into the function chart |
| `--node-image` | the kind node image, by digest |
| `--image` | the function's image, which the chart's pods run |
| `--load` | an image copied onto every node, repeated |
| `--crd` | a CustomResourceDefinition applied before the installs, repeated |
| `--case` | a case to run, repeated. The default runs all cases |
| `--function` | select cases for a function instead of listing cases with `--case` |
| `--checkout` | the checkout the cluster is named after, `.` by default |
| `--out` | where the report and evidence go, `target/mfdk/kind` under the checkout by default |

## Running it

A run needs Docker, kind, kubectl, helm, cargo, curl and yq; the `kind`
job installs kind at the `KIND_VERSION` it names and helm at the workflow's
`HELM_VERSION`. An older kind can fail in `kubeadm init` on the job's node
image.
`MFDK-KND-001` needs only the descriptor and the node image. From the
checkout's root, with the node image the job pins:

```sh
node=$(yq -r '.jobs.kind.env.NODE_IMAGE' .github/workflows/ci.yml)
cargo run --locked -p mfdk-kind -- --case MFDK-KND-001 \
  --descriptor examples/timecode/mfdk.descriptor.json --node-image "$node"
```

It prints `MFDK-KND-001 Pass` and `report: ./target/mfdk/kind/report.json`
and exits 0. For timecode, a control plane and three workers, the
report's `observed` reads `4 nodes Ready, the evidence of an empty
namespace written, no cluster after teardown`.

`MFDK-RED-009` also needs the function's image, the witness image and
the `MxlFlowRedundancySet` CRD. The timecode example's image is the one
[Build](../guides/build.md#1-build-it) builds. The chart runs the
witness as `ghcr.io/qvest-digital/mfdk-witness:<chartContract>`, where
the runner sets `mfdk.chartContract` in the generated values to the
workspace version in `Cargo.toml`. The job takes the CRD from
mxl-k8s at the commit it pins as `MXL_K8S_REF`. Over the domain runtime
of [Install](../guides/install.md#3-build-the-domain-runtime) step 3:

```sh
node=$(yq -r '.jobs.kind.env.NODE_IMAGE' .github/workflows/ci.yml)
ref=$(yq -r '.jobs.kind.env.MXL_K8S_REF' .github/workflows/ci.yml)
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
witness=ghcr.io/qvest-digital/mfdk-witness:$version
docker image inspect "$witness" --format '{{.Id}}'
```

If Docker prints an image ID, the tag holds the published image or an
earlier build, perhaps of another commit: the version stays the same
between releases. The build
below moves the tag to this checkout, so stop if somebody else on this
machine uses it. `docker tag "$witness" mfdk-witness:before` keeps the
earlier image. Go on in the same shell.

```sh
images/build.sh witness target/domain-runtime/opt/mxl --load -t "$witness"
curl -fsSL -o target/mxlflowredundancysets.yaml \
  "https://raw.githubusercontent.com/qvest-digital/mxl-k8s/$ref/config/crd/mxl.qvest-digital.com_mxlflowredundancysets.yaml"
cargo run --locked -p mfdk-kind -- \
  --descriptor examples/timecode/mfdk.descriptor.json --library chart/mfdk-chart \
  --node-image "$node" --image mfdk-example-timecode:local \
  --load mfdk-example-timecode:local --load "$witness" \
  --crd target/mxlflowredundancysets.yaml
```

Without `--case`, a successful timecode run prints one `Pass` line for
each [case](#cases), then the report path, and exits 0.

## Cluster

The cluster is called `mfdk-` and the first 8 hex digits of the sha256
of the checkout's canonical path, so two checkouts do not share one.
Every run from one checkout shares the name, so a run first takes the
lock `<name>.lock` in the temporary directory and holds it until it
ends. A second run while the lock is held, whatever its `--out`, exits
2 and touches no cluster. The lock goes with the process that holds it,
so a killed run leaves it free.

Holding the lock, a run deletes a leftover cluster of its name and
creates its own. Once that create has succeeded, the run deletes the
cluster on the way out, also when it panics. A create that fails leaves
nothing to delete: kind removes the nodes of a create that fails.
Deleting the cluster takes up to three attempts 20 s apart.

The cluster has a control plane and one worker per voter of the
largest set the descriptor's first component offers: its default
replica count at N, three at 2 + W, one for a singleton. The chart
places the voters of a set on distinct nodes. kubectl and helm run
against the cluster's own kubeconfig, which holds a client key: it is
written to the temporary directory, not under `--out`, and removed when
the cluster is.

## Releases and readiness

The runner renders the descriptor with `--image` and `--library` as
[`mfdk-render`](chart.md#rendering-a-chart) does. It sets only the mode
keys the profile offers. A lockstep-only profile gets its default
engine count. Each flow id is a stable UUID derived from the
namespace and port.

Each declared input gets an entry on a flow nobody writes. An input family
gets its least count of members, named `<family>-00` and on; one whose name
pattern refuses these names fails. The first start of each release waits
120 s for the absent flows, so a case that starts engines takes that much
longer per mode.
An output that follows an input's geometry is
[not built](../concepts/runtime.md#geometry-from-an-input) without that
flow, so a function with one passes MFDK-RED-009 and MFDK-CFG-004 and fails
MFDK-RED-001, MFDK-RED-007, MFDK-CFG-003, MFDK-NMS-001 and MFDK-NMS-002
where they apply.

The kit uses an in-memory `emptyDir` per pod. With `--function`, the
runner installs the pinned mxl-k8s chart with CSI off. The kernel
domain filesystem is disabled by default.
The runner waits for the agent and checks that each engine pod mounts the
node's `/run/mxl/domain` at `/run/mxl`. The cold install result records
the path. Hard-RT functions run with `rt.mode=none` and no derived RT
CPU request. The result reports the downgrade to soft RT. Strict
requirements can still prevent readiness and fail the case.

The release is ready once each of its StatefulSets has the
[`ready-min`](chart.md#readiness) ready pods its annotation names.

With `--function`, the runner always checks nodes, cold installs and a
descriptor mismatch. It tests engine replacement for replicated modes,
witness replacement for 2 + W, a breaking upgrade for a replicated
mode with a changeable breaking rate or flag, and write-ahead for a
singleton with at least 20 ms available. It checks NMOS registration
when IS-04 is on and the profile offers a replicated mode, and there a
scheduled connection when IS-05 is on and an output is a sender. It leaves
out MFDK-RED-002, which checks the chart, the roll gate and the engines'
Role rather than the function.

The cases that install the function run in the order MFDK-RED-009,
MFDK-CFG-004, MFDK-RED-001, MFDK-RED-007, MFDK-CFG-003, MFDK-CFG-005,
MFDK-NMS-001, MFDK-NMS-002, MFDK-RED-002, each release in a namespace
`<case>-<mode>` of its own. After its case, also when its install failed or
was refused, the release, its pods and the namespace are removed, whichever
of them exists, the pods without their grace period, so the next install
finds the nodes' CPU free. A wait for every engine asks one that
restarts, and refuses connections meanwhile, again until its 300 s are
over, so an engine that exits now and then can still pass. The reason of a
wait that failed, and `observed` of a pass, name the last exit code and
termination message of each pod still there that exited. An engine commits
when, within 60 s, every output of its `/status` has ticks past an earlier
read and its member is `committing`. MFDK-CFG-004 installs the chart
rendered from the descriptor with its first description changed, which
configures the same values under another digest. MFDK-CFG-005 also sets
`timing.aheadMs` to 20 in the chart's values.

## Cases

| id | checks |
|---|---|
| MFDK-KND-001 | every node is Ready within 300 s, the evidence of an empty namespace is written, and kind lists no cluster of the name after teardown |
| MFDK-RED-009 | a cold install in each mode the profile offers reaches readiness within 300 s; in a set, one engine StatefulSet runs the mode's N engines (the default replica count at N, two at 2 + W), and each declared output has one MxlFlowRedundancySet listing, slot by slot, the N member flow ids the runtime derives from the configured output id (`mfdk_mxl::member_flow_id`); at 2 + W, one witness StatefulSet runs, and each of its pods' `/status` holds a committed timing with w, g and D |
| MFDK-RED-001 | in each replicated mode the profile offers, once every engine is available and commits, within 300 s, the Rust client finds two distinct engines through the Service with auth off and no affinity. Deleting its serving pod yields a resume or snapshot on a surviving engine. The other engines keep committing, the StatefulSet's replacement turns Ready within 300 s and commits. Then the node of one engine is drained: the other engines keep committing, the disruption budget refuses the eviction of a second engine, and with the node back in service the engine turns Ready within 300 s and every engine commits. The release is ready |
| MFDK-RED-007 | at 2 + W, once every engine is available and commits, within 300 s, the witness pod is deleted: both engines keep committing, the replacement turns Ready within 300 s with a committed timing, and the release is ready |
| MFDK-CFG-003 | in a running set, at N if offered or else at 2 + W, once every engine commits and is available, an upgrade changes a `breaking` parameter, a rational one to another allowed rate before a flag: the first engine the roll replaces exits 78 within 300 s while every other engine stays on the old revision; 30 s later every other engine still runs the old revision and commits, and the release is ready |
| MFDK-CFG-004 | the function's image under a chart rendered from another build's descriptor: the engine exits 78 within 300 s, and the release is not ready |
| MFDK-CFG-005 | where the profile offers a singleton and a domain declares a write-ahead `ahead.maxMs` of at least 20, a singleton configured with `timing.aheadMs` 20 turns ready within 300 s and its engine's `/metrics` holds `mfdk_output_write_ahead_seconds 0.02`; for any other function it is skipped |
| MFDK-NMS-001 | with IS-04 on, in the first replicated mode the profile offers, a ready release names an NMOS registry that then starts in its namespace; within 60 s of the registry turning available it holds exactly one Node naming an engine pod (ignoring the registry's own Node), where `GET /x-nmos/node/v1.3/self` answers with that Node; within 60 s of that pod's deletion, with no answer from the registry that it lacks the Node, the Node names the address of another engine pod that ran before the deletion and still runs, and the Node API answers there. Each look counts at the time it completed; a look the registry left unanswered during the move, or until a deadline, makes the case an error rather than a pass or fail. A function with IS-04 off or no replicated mode skips it |
| MFDK-NMS-002 | with IS-05 on and a sender, in the first replicated mode the profile offers, a PATCH through one engine switches the sender off 180 s ahead and that engine's pod is deleted; its replacement turns Ready first, and every engine names the same pending activation. After it every engine shows the sender off from the same `activation_time`, with the same sender and flow ids, and `disabled` in `/delivering`, and a replacement of the pod turns Ready with the sender off; switched on again through another engine, every engine shows it on and the release is ready. Whether they stop at the same tick is not read here: the process tests read the member flows. A function without an IS-05 sender or a replicated mode skips it |
| MFDK-RED-002 | at 2 + W, the engines' ServiceAccount may delete the three voters' pods, and neither a pod of another name nor pods at large (`kubectl auth can-i`). Then an upgrade changes only `startup.maxSeconds` of the engines and the witness, which keeps the compatibility key: every voter's pod is replaced by one that turns Ready, each within 300 s of the one before, never both engines at once; each engine commits while the other is away; and afterwards both commit, the release is ready and the reported keys are the same. Then an upgrade adds one to the first integer `key` parameter: the engines roll under the same conditions, the witness stays, the first tick the old key withholds is, on each output, the first one the first replacement commits (`replica.withhold_branch` in both logs), and afterwards both engines report one new key. The case reads the engines' decisions, not the grains in a flow. Last, the witness is scaled to 0 and a further such upgrade fails: a pod of the roll gate's Job exits 1 with the gate's message, every engine pod and every StatefulSet revision stays, and both engines commit |

## Report

`report.json` under `--out` lists one result per case, each with a
status, a one-line reason, what was expected and observed, and its
evidence files. The exit code is 2 on any `error`, else 1 on any
`fail`, else 0.

| status | when |
|---|---|
| `fail` | the function or its chart misbehaves: the chart does not render, the API server refuses an object of it as invalid or by an admission webhook, a check above does not hold, or a pod the API server reaches does not serve its ops page as JSON |
| `error` | the cluster or a tool fails: bring-up, teardown, an image load, a CRD apply, any other kubectl or helm failure, a file under `--out` |

Before teardown, a failing case writes the evidence of its namespace
under `--out/<case>/`: `pods.json`, `events.json`, and per pod its log,
`/status` and `/replicas`, read through the API server's pod proxy.
What cannot be read is listed in `missing.txt`.

## In CI

The `kind` job of `.github/workflows/ci.yml` runs on amd64 and arm64
after the `images` job, which saves the timecode example's image and the
witness image of the same run. The job loads both, tags the witness
image with the chart contract version the chart names, and runs every
case on `examples/timecode`'s descriptor. Before that, `cargo test -p
mfdk-kind --test readiness -- --ignored`, which needs helm, renders the
timecode chart in each mode and checks each rendered StatefulSet's engine count and that its
`ready-min` is at most that.

The `kind-function` job runs the generated counter of the `scaffold` job
with `--function` and checks the cases, domain path and RT setting. It is
skipped where the `scaffold` job is.

The jobs upload `target/mfdk/kind/` as `kind-<arch>` and
`kind-function-<arch>`. A step before each upload fails the job, and
skips the upload, if any file there is named like a
kubeconfig or holds `client-key-data`, `PRIVATE KEY`, or `token:`
with a value of 16 or more characters, quoted or not. The chart's own
`token: false` is not one.

### Singleton journals

[Journal recovery](../../chart/tests/journal.sh) runs two timecode cases
on a fresh node. Each posts `set_user_bits` and checks the applied value
before and after a restart. The new container must log a nonempty replay.

| Store | Restart | What stays |
| --- | --- | --- |
| Disk `emptyDir` | Kill the container | The pod UID |
| `profile.persistent: true` | Delete the pod | The volume bound to the persistent volume claim |

The second case changes the storage setting in a temporary copy of the
chart fixture. It then upgrades to another frame rate, which the engine
refuses with exit 78, and checks that `helm rollback` alone brings the pod
back with the value. Both cases run the same image.

### Media by index

[The media smoke test](../../chart/tests/media.sh) runs separately from
the kind cases on both architectures. It builds gain and v210 and adds
each binary and its lock file to an image with the domain runtime. A
[source and reader](../../crates/mfdk-mxl/examples/media.rs) share the
engine's in-memory MXL domain in each pod.

- Three v210 engines run on separate nodes at 30000/1001 frames per
  second. Each source repeats the grain index throughout a 48 by 4
  picture. The last reader starts seven seconds late, long enough for
  the rings to wrap. Once all readers have opened their flows, each
  checks the index and every byte of the next 12 pictures after its
  current head. At least six consecutive indices must match across
  all three verified ranges. Only insufficient overlap starts another
  capture within the 60 second limit. A wrong picture fails the test.
- One gain engine reads a mono flow at 48000 samples per second. After
  the command API applies +20 dB, the reader checks six blocks of 960
  samples from the first block boundary at or after both the command's
  apply point and the flow's exclusive head. Each sample must equal
  ten times the input for its index.

The source schedules each write from the absolute index and rate,
so fractional periods do not accumulate rounding errors.

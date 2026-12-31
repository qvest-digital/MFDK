# Chart

A function's Helm chart is generated from its descriptor. The chart holds
no templates of its own: it includes `mfdk.function` from the library
chart `mfdk-chart` in `chart/mfdk-chart`, which renders every object.

## Rendering a chart

After [building demo](../guides/first-function.md#5-build-its-image),
run this from the MFDK checkout with Helm installed. The chart includes
the [six files below](#generating-a-chart), with the rules and dashboard
in `files/`. Helm packages the library into `target/demo-chart/charts/`.

Without a checkout, `mfdk-render` runs from the [builder
image](images.md#builder), which holds it and, for `--library`, the library
chart at `/opt/mfdk/share/mfdk-chart`.

Demo has one hard-rt domain. With the default `rt.smt=true`, its pod
requests four CPUs. A node with four CPUs cannot fit that request
alongside system pods that request CPU. The values below set
`rt.smt=false`, as the release install test does. The node needs three
CPUs free after system requests.

```sh
cargo run --locked -p mfdk-chart --bin mfdk-render -- \
  --descriptor ../functions/demo/mfdk.descriptor.json --image demo:local \
  --version 0.1.0 --out target/demo-chart --library chart/mfdk-chart
cat > target/demo-values.yaml <<'EOF'
rt:
  smt: false
mxl:
  volume:
    emptyDir:
      medium: Memory
mfdk:
  io:
    - {direction: Output, port: count, type: MxlFlow, id: 3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b}
EOF
helm template demo target/demo-chart -f target/demo-values.yaml
```

A function with an input whose flow is absent takes 120 s to turn ready at
its first start.

Look for StatefulSet `demo-demo` with image `demo:local`. To run it,
use kind and kubectl with an unused cluster name, here `mfdk-demo`.

```sh
kind create cluster --name mfdk-demo --wait 120s
kind load docker-image demo:local --name mfdk-demo
helm install demo target/demo-chart -f target/demo-values.yaml --kube-context kind-mfdk-demo
kubectl --context kind-mfdk-demo wait --for=create --for=condition=Ready --timeout=180s pod/demo-demo-0
```
Expect `condition met`. An image built later needs
[a tag of its own](../guides/upgrade.md#a-running-set) to replace the pod.
After inspection, remove the cluster.

```sh
kind delete cluster --name mfdk-demo
```

Without `--library` the chart depends on `mfdk-chart` in its OCI
repository, which holds the version of each
[release](images.md#release); with it, `helm package` puts the library
chart from that directory into `charts/` at the version of `mfdk-render`,
and the chart installs without the repository.
`mfdk-render` exits 0 when the chart is written, 1 when the descriptor
cannot be read or has no chart, a file cannot be written or `helm
package` fails, and 2 on a usage error.

## Generating a chart

`mfdk_chart::render(descriptor, options)` takes the descriptor's bytes and
returns six files:

| file | content |
|---|---|
| `Chart.yaml` | the function's name, `options.version`, and a dependency on `mfdk-chart` at the MFDK version from `oci://ghcr.io/qvest-digital/charts` |
| `values.yaml` | the values below, with their defaults, each key the chart reads under a comment holding its description |
| `values.schema.json` | a draft 7 JSON Schema with a `description` for each key the chart reads except those pinned to the descriptor |
| `templates/function.yaml` | `{{- include "mfdk.function" . }}` |
| `files/mfdk.rules.yaml`, `files/mfdk-function.json` | MFDK's Prometheus rules and dashboard, which `monitoring.prometheusRule` and `monitoring.dashboard` render |

The schema rejects unknown keys in closed nested objects. Values under `mfdk`
come from the descriptor and the schema pins each to its generated value,
but for `mfdk.component.replicas`, `mfdk.io`, `mfdk.rollGate` and
`mfdk.secrets`. `config` takes the schema of the
descriptor's parameters.

| key | default | meaning |
|---|---|---|
| `mfdk.chartContract` | the MFDK version | the library version the chart was generated for |
| `mfdk.descriptorDigest` | the descriptor's sha256 | passed to the engine |
| `mfdk.component.replicas` | the descriptor's default replica count | N of lockstep, one of the odd counts in the declared range; only where lockstep is offered. A running set [grows in two upgrades](../guides/customize.md#change-the-number-of-engines) |
| `mfdk.io` | `[]` | the instance's ports and flows, an entry per port: `direction` `Input` or `Output`, `port` its name, `type` `MxlFlow`, `id` the flow's; an optional `domain` is checked on a set's [merged outputs](#merged-outputs), an optional `mediaType` is not read; an `Output` takes an optional `label` and `groupHint` (`<group>:<role>`) for [its flow's definition](../concepts/mxl-io.md#flow-texts); a changed output `id` ends the merged output under the old id at once, before an engine is replaced, also where the update is then refused |
| `redundancy` | the profile's default mode | the mode keys, only where the profile offers more than one mode |
| `timing` | the descriptor's defaults | the [timing keys](descriptor.md#timing-keys), only where the component has inputs, outputs or a domain written ahead |
| `metrics` | `{inputLatenessHistogram: false}` | the metrics keys, only where the component has inputs: `inputLatenessHistogram` turns on each input's commit lateness histogram ([observability](observability.md)) |
| `config` | the parameters' defaults | the function's parameters; what a new value costs a running instance depends on its [change class](../concepts/change-classes.md) |
| `replicaCount` | `1` | 0 parks the instance, 1 runs it with every engine of its mode; in lockstep a count from a majority of N up to N runs that many, for [growing a running set](../guides/customize.md#change-the-number-of-engines) |
| `image` | `options.image` | the engine image |
| `imagePullSecrets`, `nodeSelector`, `tolerations` | empty | the engines' pull secrets and [placement](#place-the-engines-and-the-witness) |
| `affinity` | empty | the affinity of the engines and, at 2 + W, of the witness |
| `runtimeClassName` | `""` | the engines' RuntimeClass; never the witness's |
| `witness.nodeSelector`, `witness.tolerations` | empty | witness placement, only where 2 + W is offered |
| `witness.identity.uid`, `witness.identity.gid` | `65532` | the witness's user and group |
| `witness.startup.maxSeconds`, `witness.liveness.maxSeconds` | `60`, `30` | how long the witness's startup probe waits, and how long it may not answer its liveness probe |
| `rt.mode` | the descriptor's | `capabilities` or `none`; `capabilities` only with a hard-rt domain |
| `rt.smt` | `true` | whether hard-rt cores have an SMT sibling |
| `resources.cpu` | `""` | the CPU request without hard-rt capabilities, `1` when empty |
| `resources.memoryBaseMiB` | `256` | the engine's memory beside its rings, heap, signal state and a replica's store; the files of a UI directory are part of it |
| `startup.maxSeconds` | `60` | how long the startup probe waits |
| `identity.uid`, `identity.gid` | `65532` | the pods' user and group |
| `mxl.domainName`, `mxl.csi.enabled`, `mxl.volume` | `""`, `false`, `{}` | the MXL domain: the CSI driver, or a volume source; with NMOS an `emptyDir` gets a `domain_def.json` with an id from the release's name and namespace, and any other source holds its own, `{"id": "<UUID>"}`: without it a function with NMOS is [not ready](../concepts/nmos.md#connection-api). `identity.uid` or `identity.gid` must be able to write to a `hostPath` |
| `mxl.memoryFsTypes` | `[]` | further file system types, as decimal `statfs` numbers, taken as memory for the MXL domain ([runtime](../concepts/runtime.md)) |
| `ingress.httproute.enabled`, `ingress.httproute.parentRefs` | `false`, `[]` | an HTTPRoute to the api port |
| `ingress.hostname`, `ingress.hostnameSuffix`, `ingress.clusterDomain` | `""` | the route host |
| `networkPolicy.enabled`, `apiFrom`, `opsFrom`, `nmosFrom` | `false`, `[]` | a NetworkPolicy and the namespaces each port admits, one of digits alone quoted in a values file; `nmosFrom` only with NMOS, whose Connection API takes no credentials: without it whoever reaches the port can switch outputs and inputs |
| `monitoring.serviceMonitor.enabled`, `labels` | `false`, `{}` | ServiceMonitors on the ops port |
| `monitoring.prometheusRule.enabled`, `labels` | `false`, `{}` | the PrometheusRule `<release>-mfdk` with the rules of `alerts/mfdk.rules.yaml` |
| `monitoring.dashboard.enabled`, `labels` | `false`, `{}` | the ConfigMap `<release>-mfdk-dashboard` with `dashboards/mfdk-function.json` under the key `mfdk-function.json` |
| `nmos.registry`, `nmos.clusterSeed` | `""` | IS-04 requires the seed. `nmos.registry` is a string of comma-separated URLs, each comma written `\,` with `--set`; empty enables [DNS-SD](../concepts/nmos.md#finding-a-registry) |
| `mfdk.rollGate.skipOnce` | `""` | the chart version whose upgrade renders no [roll gate](#roll-gate) Job, so none of its checks protects the output and the commands; clear it after that upgrade, as a later one at the same chart version skips the gate too |
| `auth.mode` | `""` | who may use the command API: `oidc`, `token`, `off`; empty, nobody |
| `auth.token` | `false` | with `oidc`, the instance token is the operator beside the issuer's tokens |
| `oidc.issuer`, `clientId`, `clientSecret` | `""` | the issuer and this function's client; the secret for browser sign-in |
| `oidc.roleClaim`, `roleMap`, `defaultRole` | `roles`, `{}`, `none` | the claim the roles come from, each value's role, the role without one |
| `oidc.allowedClients`, `aggregatorAudience`, `audience` | `[]`, `""`, `""` | further clients, the aggregators' audience, an audience every other token holds |
| `oidc.scopes`, `trustBundle` | `openid`, `""` | the scopes asked for at sign-in; PEM CA certificates trusted beside the public roots |
| `mfdk.secrets.<secret>` | `""` | per declared secret, the Secret it is read from; an empty one refuses the render |

`redundancy`, `witness` and `nmos` are refused where the profile does not
offer them, `timing` where the component takes no timing key, and
`metrics` where it has no input. Other unknown top-level keys are
ignored, so a typo can silently leave a default in place.

The description of `redundancy` lists each mode the profile offers, the
values that select it and the default mode; those of `replicaCount` and
`mfdk.component.replicas` list the engine counts lockstep takes.

## Modes

The mode is `1` (singleton), `n` (lockstep N) or `2w` (two engines and a
witness). The keys under `redundancy` are rendered only where they tell
offered modes apart: `enabled` where the singleton and another mode are
offered, `witness` where lockstep and 2 + W are. A key that is not
rendered takes the one value the offered modes leave it.

```mermaid
flowchart LR
  enabled{"redundancy.enabled"} -- false --> one["1"]
  enabled -- true --> witness{"redundancy.witness"}
  witness -- true --> twow["2w"]
  witness -- false --> n["n"]
```

The objects of each mode, for release `r` and component `c`:

```mermaid
flowchart TB
  subgraph all["every mode"]
    cm["ConfigMap r-config"]
    sts["StatefulSet r-c: 1, N or 2 engines"]
    svc["Service r: api, ops"]
    rbac["ServiceAccount, Role, RoleBinding r-c"]
  end
  subgraph one["1, persistent"]
    pvc["PersistentVolumeClaim r-c-store"]
  end
  subgraph rep["n and 2w"]
    peers["Service r-c-peers, headless, voters"]
    pdb["PodDisruptionBudget r-c, voters"]
    ca["Secret r-c-peer-ca"]
    gate["Job r-c-mfdk-gate, pre-upgrade hook"]
    set["MxlFlowRedundancySet ns.r.output, one per output flow"]
  end
  subgraph tw["2w"]
    w["StatefulSet r-c-w: witness"]
    wsvc["Service r-c-w, headless"]
    wrbac["ServiceAccount, Role, RoleBinding r-c-w"]
  end
  subgraph opt["by value"]
    route["HTTPRoute r"]
    np["NetworkPolicy r-c"]
    sm["ServiceMonitor r, and r-c-w at 2w"]
    mon["PrometheusRule r-mfdk, ConfigMap r-mfdk-dashboard"]
    auth["Secrets r-c-auth, r-c-session-key, r-c-api"]
  end
```

| | 1 | n | 2w |
|---|---|---|---|
| engine `spec.replicas` | 1 | `mfdk.component.replicas` | 2 |
| `podManagementPolicy` | Parallel | Parallel | Parallel |
| `maxUnavailable`, `minReadySeconds` | -, 0 | 1, 10 | 1, 10 |
| engine `ready-min` | 1 | floor(N/2) + 1 | 1 |
| witness `spec.replicas`, `ready-min` | - | - | 1, 0 |
| PDB `minAvailable` | - | floor(N/2) + 1 | 2 |
| `terminationGracePeriodSeconds` | 30 | 196 | 736 |
| engine store | disk emptyDir, or the claim when persistent | Memory emptyDir | Memory emptyDir |

In lockstep a `replicaCount` above 1 takes the place of N in `spec.replicas`,
`ready-min` and `minAvailable`, while the pod template and the merged output
name N engines. An engine dials only the voters its pod template names, and the
StatefulSet replaces no old engine while a new one is unready, so an upgrade
that raises both on a running set would never finish. The chart
[refuses](#refusals) it where it is rendered with access to the cluster.

`replicaCount: 0` renders 0 replicas in every set and keeps each set's
`ready-min`. It stops the output, and the stores go with the pods: only a
`persistent` singleton keeps its commands. The engine selector carries the mode label
`mfdk.qvest-digital.com/mode`, so a render that would change the mode of
a running instance fails. Voters, engines and the witness alike, carry
`mfdk.qvest-digital.com/voter: "true"`; the peer Service and the PDB
select them, and the PDB sets `unhealthyPodEvictionPolicy:
IfHealthyBudget`.

## Readiness

`chart/readiness.json` holds the readiness expression over a
StatefulSet:

```
(has(status.readyReplicas) ? status.readyReplicas : 0) >= int(string(metadata.annotations['mfdk.qvest-digital.com/ready-min']))
```

The vectors in `chart/tests/readiness/vectors.json` cover each mode, a
parked set, a missing and a non-numeric annotation; the last two fail
the evaluation. They run on cel-go v0.20.1 with the object bound as
dynamic values, where `int()` of the annotation alone has no overload at
run time and `int(string(...))` evaluates.

## Pods

| port | number | |
|---|---|---|
| `api` | 8080 | engines |
| `ops` | 9090 | probes and metrics, engines and witness |
| `peer` | 9443 | n and 2w, engines and witness: the log |
| `contact` | 9444 | n and 2w, engines and witness: the contact exchange |
| `nmos` | 8081 | engines, with IS-04 on |

| probe | path | period | timeout | failures |
|---|---|---|---|---|
| startup | `/startupz` | 2 s | 1 s | ceil(`startup.maxSeconds` / 2); the witness's ceil(`witness.startup.maxSeconds` / 2) |
| readiness | `/readyz` | 1 s | 1 s | 2 |
| liveness | `/livez` | 10 s | 2 s | 3; the witness's ceil(`witness.liveness.maxSeconds` / 10) |

Engines run as non-root with `identity.uid` and `identity.gid`, the
witness with `witness.identity`, and the gate Job as the pods of the
set it runs from, with a
RuntimeDefault seccomp profile, `supplementalGroupsPolicy: Strict`, a
read-only root filesystem and every capability dropped. With
`rt.mode: capabilities` and a hard-rt domain the engine adds `SYS_NICE`
and `IPC_LOCK` and may escalate privileges.

Engine memory is a request equal to the limit:

```
memoryBaseMiB + ringsMiB + heapMiB (+ storeMiB at n and 2w) + signal
ringsMiB = ceil(1.1 x the sum of the output rings in MiB)
heapMiB  = ceil(8 MiB + state.maxBytes + 1 MiB)
signal   = 3 x signalMiB at n and 2w, 1 x signalMiB as a singleton
signalMiB = ceil(state.signalMaxBytes), set for an unbounded component only
storeMiB = ceil(2 x (2 x (state.maxBytes + 1 MiB) + 8 MiB))
```

At n and 2w an engine holds the live signal state, a core in transfer
and the replay's copy of one; a singleton transfers no core.

A singleton's store is an emptyDir on the node's disk, or the claim
when persistent. Like the claim and the Memory emptyDir, the emptyDir
holds storeMiB: its `sizeLimit` is storeMiB, and the engine requests
that much `ephemeral-storage`, so the scheduler counts the store against
the node's disk.

The formula counts 200 ms of history. In an MXL domain with more, raise
`resources.memoryBaseMiB`, or the engine is killed for memory as the rings
fill:

```
extra MiB = 1.1 x the sum over the outputs of
            (history - 0.2 s) x rate x grain bytes / 1048576
```

One 1080p50 v210 output at 2 s: 1.8 x 50 x 5529600 bytes are 475 MiB, 523
with the 1.1. For audio, count 8 bytes per sample and channel, as libmxl
holds twice the history. Neither the chart nor `mfdk check` warns;
`mfdk_process_ring_shortfall_bytes` above 0 shows rings larger than the limit.

An output ring holds 200 ms of history plus one grain at the fastest
rate an instance can run the domain at: its literal rate, or the fastest
of the rate parameter's allowed rates. A rate parameter without allowed
rates takes any rate, so the generator refuses the descriptor, as
`describe` does. A v210 grain is ceil(width / 48) x 128 x height bytes,
a data grain 4096 bytes, an audio sample 4 bytes per channel. A v210a
grain adds a key plane of ceil(width / 3) x 4 x height bytes to its v210
grain. A count given by a parameter takes the top of the parameter's
range. A geometry that follows an input takes the input's
largest frame; without one the generator refuses the descriptor. An
output family has one ring per output port of `mfdk.io` its pattern
matches. With `rt.mode: capabilities` and D hard-rt
domains, CPU is a request equal to the limit of 2D + 2 cores, D + 2
without SMT, and `resources.cpu` is refused. Otherwise the engine
requests `resources.cpu` and has no CPU limit.

Each declared device renders as one `resources.limits` entry of its
resource name and count, and nothing else: no node selector, no
architecture term. Equal hardware across the engines is selected by the
`nodeSelector` value. The peer CA is an ECDSA P-256 key valid for
five years, kept across upgrades.

The witness runs `ghcr.io/qvest-digital/mfdk-witness:<chartContract>`
with 50m CPU, 64Mi memory and a 32Mi Memory emptyDir. Its pod template
reads neither `image` nor `config`, so a change to either leaves it
unchanged.

Every StatefulSet carries `mfdk.qvest-digital.com/template`, the sha256 of
its pod template. The engine pod template carries the settings themselves, in
the annotations `mfdk.qvest-digital.com/parameters.json` (`config` with the
mode keys) and `mfdk.qvest-digital.com/io.json` (`mfdk.io`), which a
`downwardAPI` volume shows as files in `/etc/mfdk/config`. A change to them
rolls the engines, and a pod keeps the settings it was made with, also when
its container restarts beside a refused upgrade. Read those of a running
engine with `kubectl get pod POD -o yaml`. `r-config` holds no data. Whoever may
read pods sees `config` and `mfdk.io`, so a secret belongs in
[`mfdk.secrets`](#generating-a-chart), never in them.

The engine's environment:

| variable | value |
|---|---|
| `MFDK_POD_NAME`, `MFDK_NAMESPACE`, `MFDK_POD_IP` | the pod's identity |
| `MFDK_REVISION` | the pod's `controller-revision-hash` |
| `MFDK_CHART_CONTRACT` | `mfdk.chartContract` |
| `MFDK_STATEFULSET`, `MFDK_WITNESS_STATEFULSET` | its set, and the witness set at 2w |
| `MFDK_MARKER` | the bootstrap marker ConfigMap, `<release>-<component>-bootstrap` |
| `MFDK_CONFIG_MAP` | the release's empty ConfigMap, whose UID the marker records and whose object owns it |
| `MFDK_MODE`, `MFDK_ENGINES` | the mode and its engine count |
| `MFDK_API_LISTEN` | `0.0.0.0:8080`, the `api` port |
| `MFDK_AUTH_MODE`, `MFDK_OIDC_*`, `MFDK_API_TOKEN`, `MFDK_API_TOKEN_PREVIOUS` | from `auth` and `oidc`, the token with `token`, and with `oidc` and `auth.token` ([Command HTTP API](http-api.md#identity-and-roles)) |
| `MFDK_PUBLIC_ORIGIN`, `MFDK_SESSION_KEYS` | with `oidc` and the route: `https://` and the route host, and the mounted session keys |
| `MFDK_DESCRIPTOR_DIGEST` | `mfdk.descriptorDigest` |
| `MFDK_CPU_REQUEST`, `MFDK_CPU_LIMIT` | the container's CPU in millicores |
| `MFDK_NMOS_REGISTRY`, `MFDK_NMOS_SEED`, `MFDK_NMOS_NODE_LABEL`, `MFDK_NMOS_INSTANCE`, `MFDK_NMOS_CONTROL` | with IS-04 on; the label is `<release> <namespace>`, the instance `<release>`, the control `http://<release>.<namespace>:8080/api/v1` ([NMOS IS-04](../concepts/nmos.md#configuration)) |
| `MFDK_MEMORY_FS` | `mxl.memoryFsTypes`, comma separated, where it is set |
| `MFDK_STORE` | `/var/lib/mfdk/store` at 1, the singleton's journal directory |
| `MFDK_SECRETS` | `/etc/mfdk/secrets`, with a declared secret; each secret's Secret is mounted at `/etc/mfdk/secrets/<secret>` |

At n and 2w the engines and the witness also get:

| variable | value |
|---|---|
| `MFDK_PEER_LISTEN`, `MFDK_CONTACT_LISTEN` | `0.0.0.0:9443`, `0.0.0.0:9444` |
| `MFDK_STORE` | `/var/lib/mfdk/store`, the replicated store |
| `MFDK_CLUSTER_ID` | `<namespace>/<release>-<component>` |
| `MFDK_PEERS` | `<slot>=<log address>/<contact address>` of every voter, itself included, comma separated, the same list for engines and the witness; slots `0` to N-1, and `w` at 2w, each at `<pod>.<release>-<component>-peers.<namespace>.svc`; each reader skips its own slot |
| `MFDK_PEER_CA` | `/etc/mfdk/peer-ca`, where `r-c-peer-ca` is mounted |
| `MFDK_PEER_HOST` | `$(MFDK_POD_NAME).<release>-<component>-peers.<namespace>.svc` |

An install generates the peer CA in `r-c-peer-ca`, and an upgrade keeps
the one the release holds; each voter issues its own leaf from it
([peer certificates](../concepts/replication.md#peer-certificates)).

The engines' Role grants `get` on their StatefulSet, and the witness's
at 2w; `get` and `delete` on the bootstrap marker, `get` on the
release's empty ConfigMap and `create` on ConfigMaps; at 2w
`get` and `delete` on the three voters' pods. The
witness's Role grants `get` on its own StatefulSet only.

### Place the engines and the witness

`nodeSelector` places the engines alone, `witness.nodeSelector` the
witness. With two nodes labelled `media: engine` and a third `media: witness`:

```yaml
nodeSelector: {media: engine}
witness:
  nodeSelector: {media: witness}
```

Keep busy pods off the witness's node, for example with a taint that
`witness.tolerations` admits. The witness requests 50m CPU and has no
real-time priority, so where other pods take every CPU its reports come
[late](#a-late-witness). While one engine is away the other then withholds
ticks. The chart keeps only this release's engines off that node, not
those of another.

`affinity` binds the witness too, and it never shares a node with an
engine: an `affinity` that admits just the two engines' nodes leaves it
Pending, and the set without its third vote.

At n and 2w the engines require one node each by hostname anti-affinity
and one architecture by `kubernetes.io/arch` affinity, and spread over
zones where they can. The witness avoids every engine's node; the network
between them has to stay within
[its limits](../concepts/witness.md#how-far-away-it-may-be). A function
built for one platform pins `kubernetes.io/arch` on the engines.

### Kubernetes versions

The chart sets no lowest version. CI runs it on Kubernetes 1.37, the
[deployment guide](../guides/deploy.md) on 1.36.

- A set whose engines are all available does not depend on the feature gate
  `MaxUnavailableStatefulSet`, off by default before 1.35 and from 1.35.4 to
  1.36. With it off the API server drops `maxUnavailable: 1`, and the
  controller still replaces one pod at a time and waits until each is
  available. With an engine halted it decides
  [which one goes first](../concepts/faults.md#what-ends-a-halt).
- `supplementalGroupsPolicy: Strict` takes a container runtime that supports it,
  such as containerd 2.0 or CRI-O 1.31. From 1.33 the kubelet rejects the pod on
  a node without one.

## Roll gate

At n and 2w an upgrade runs the Job `<release>-<component>-mfdk-gate` as
a `pre-upgrade` hook before Helm applies anything. It runs
`--mfdk-gate` from the live set's image, the witness's at 2w and the
engines' at n, with the image pull secrets, `kubernetes.io/arch` node
selector, tolerations and runtime class of the ControllerRevision the
set's `status.currentRevision` names. A broken new image therefore never
runs it.

```text
lookup the live sets ----> no running set, values that park it,
      |                    no template change, or skipOnce at this
      |                    chart version: no Job
      v
Job --mfdk-gate --rolling=<sets> --engines=<ops addresses>
    [--witness=<ops address>] --voters=<live voter count>
    --min-ready=<engines' minReadySeconds>
    --wire=<min>-<max> --snapshot=<format>, those of the new version
      |
      +-- exit 0: Helm applies the upgrade
      +-- exit 1 after 120 s, or 78: the upgrade fails, the Job stays
```

A gate that refuses with exit 1 ends at 120 s, whatever it still waits for,
with the last cause as its message. `helm upgrade` returns shortly after.

A set rolls when its live `mfdk.qvest-digital.com/template` differs from
the rendered one. The live voter count is 3 at 2w and the live engine
set's `spec.replicas` at n. The Job has `backoffLimit` 0,
`activeDeadlineSeconds` 300 and the label
`mfdk.qvest-digital.com/gate: <release>`;
`helm.sh/hook-delete-policy: before-hook-creation` keeps a failed Job
until the next attempt. The live StatefulSet owns the Job, so Kubernetes
deletes it after `helm uninstall`. It reads `/replicas` on each voter's ops port
through the peer Service and refuses while

- two answering voters other than a rolling one do not hear each other
  directly, or do not [verify each other's
  clocks](../concepts/verification.md#two-voters-apart). One such pair
  refuses the roll in a set of five or seven too, although that set would
  survive it and `MfdkClockSpareLost` is quiet;
- an engine is up, and the new version has no
  [wire version](../concepts/replication.md#hello) in common with the running
  one, so its pods could not join, or reads another
  [snapshot format](../concepts/joins.md#what-a-snapshot-carries), so they can
  no longer read the set's state once it wrote a snapshot. Such a version takes
  a new installation;
- a voter's configuration names fewer voters than the live count;
- taking a rolling voter that is up leaves no majority of the voters up;
- the rolling engines that are up but not yet available leave no
  majority of the voters up, taken all at once and with the witness
  when it rolls too;
- the engines roll, none of them is up, and one has given no answer for
  less than 60 s.

No gate runs with `mfdk.rollGate.skipOnce`, on `helm rollback`, or where the
chart is rendered without access to the cluster. A version the gate refuses for
its wire version or snapshot format then replaces pods, and with a witness the
output can end
[after 11 minutes](../concepts/departures.md#the-gate).

The voters are as many as their addresses, or as an answering voter's
configuration names where that is more. An engine is up when it answers
as a voter of its own configuration, the witness when it also is ready
and not measuring. A witness that restarted measures for 10 000 of its
reports, 10 s, and an upgrade that rolls engines waits for it. A voter
that is not up, such as one that gives no answer or a learner still
joining, counts as down, and taking it costs nothing while a majority
stays up. With no engine up, one that gives no answer may be starting
again in its pod, on a store that holds the set's state, which the roll
would delete. The Job therefore passes only once it got no answer from
it at every poll for 60 s. An engine that still starts, or holds its
start for its inputs, has no `/replicas` page yet and counts as one that
gives no answer. A set whose engines keep crashing and starting again
sooner than that upgrades with `mfdk.rollGate.skipOnce`, which can lose
the state. An engine is available once it has answered ready at every
poll for `--min-ready`, the engines' `minReadySeconds` of 10, and one
poll more: a Parallel roll on Kubernetes 1.37 deletes every engine that
is not available at once, and the witness, one replica with no
`minReadySeconds`, rolls at once too. The Job sees an engine ready only
from its own first poll, so every upgrade that rolls engines waits at
least `minReadySeconds` and one poll, 12 s, a settled set included; one
begun right after an install or a whole-set restart waits until the
engines are available. Its arguments are `--name=value` tokens only, and
a binary skips a name it does not know.

### After a refused or stuck upgrade

A failed gate Job is kept, with the cause in its termination message; so is
that of a new pod that exits. `kubectl describe` of the pod shows either. A
gate that starts more than 180 s after its Job, or never, as when its image
cannot be pulled, can reach the Job's 300 s and has none.

A refused upgrade leaves the old version on air. So does a stuck one, except
with a witness: where the new witness does not start, the output ends after
about [11 minutes](../concepts/departures.md#the-gate), so roll back
before that. Where the new engine refused, roll back at once: an old engine
that stops meanwhile
[can be replaced too](../concepts/limits.md#a-refused-update).

To call off an upgrade that is still rolling, run
`helm rollback NAME REVISION` too.

Roll a set back with Helm 4: 4.2.2 was run. Helm 3.19.0 installs and upgrades,
but its rollback fails with `no Secret with the name` and the peer CA's
Secret, and the StatefulSet stays on the new version.

Name the revision to go back to. `helm rollback NAME` without one takes the
revision before the last, and an upgrade the gate refused is a revision too,
`failed` in `helm history NAME`. Take the newest one before the stuck upgrade
that is neither `failed` nor described as `Rollback ... failed`: the next
successful upgrade turns a failed rollback into `superseded`. If an earlier
upgrade was stuck as well, its revision does not say so: `helm history` calls
it `Upgrade complete`. Go back past it too. Where that revision is older than
a [revoked key](#revoke-a-key), do not roll back: run the upgrade to the old
version given there, within the same 11 minutes.

Do not roll back to a revision with a larger N either, as where the stuck
upgrade also made N smaller: the set then
[hangs](../concepts/limits.md#which-updates-keep-the-output) with its new
engines unready. Run the upgrade to the old version of
[Revoke a key](#revoke-a-key) instead, and give it the smaller N, here 3, with
`--set mfdk.component.replicas=3 --set replicaCount=3`. Where the rollback was
already run, that upgrade takes the new engines away again.

1. Where the new witness does not start, for example because its image cannot
   be pulled, run `helm rollback NAME REVISION` within those 11 minutes, then
   repair the cause. Where the gate refused because the set was not healthy, a voter down
   or the witness not ready, repair it and upgrade again. Where every
   engine halted on a fault, [end the halt](../concepts/faults.md#what-ends-a-halt)
   first.
2. Where the version cannot join, the same upgrade fails each time. The gate
   names the wire version or the snapshot format, or the new engine exits 78
   for the config hash, a command or the stored state, or it finds no memory to
   copy, where the function keeps state and the compatibility key is new. If
   pods were replaced, go back with `helm rollback NAME REVISION`, which can warn
   `resource exists on cluster but not in original release` for the peer CA's
   Secret, as expected, and keeps
   the commands, with a new witness that does not start within the 11 minutes. Install the
   version anew when the output may stop; the commands are then lost:
   `helm uninstall NAME`, then
   `kubectl wait --for=delete --timeout=300s pod -l app.kubernetes.io/instance=NAME`,
   then `helm install`.
3. A rolled back singleton comes back by itself, a `persistent` one with its
   commands. After a rollback of N engines, delete the pod of the failed
   version if it [stays](../concepts/departures.md#the-pod-a-revert-left-behind),
   with a plain `kubectl delete pod`, never with `--force`, and only while
   [every other voter is ready](../concepts/runtime.md#an-unready-pod). Kubernetes 1.37
   replaces it by itself; while it stays, the set runs one engine short. With
   a witness the leader deletes it.

### A late witness

The gate lets an upgrade roll while the witness is
[late](../concepts/witness.md#readiness), that is while it needs a longer
contact window than the one in force. `MfdkWitnessLate` fires then. Two
engines up are a majority without the witness. While a roll has one engine away, the other
needs the witness's report for every tick and withholds one whose report
comes too late. Until the replacement commits, the output can miss single
ticks, and seconds of them where the witness's node is badly loaded.

The alert fires with both engines up, so look at it before an upgrade.
While it fires during a production, do not upgrade:

1. Read on the witness `mfdk_contact_send_jitter_seconds`, the p99.99 of
   how late it starts its reports, `+Inf` past 12.8 ms, and
   `mfdk_peer_rtt_seconds`, the same of its round trips to the engines.
   The first is high where the witness waits for a CPU, the second also
   where the network is slow.
2. Remove the cause: the load on the witness's node, or the delay on its
   network.
3. Wait for the alert to clear, up to 300 s after the last slow report and
   1 min more.

A witness [too far away](../concepts/witness.md#how-far-away-it-may-be) is
not ready, and the gate refuses every upgrade that rolls an engine. The Job's
termination message is `the witness is not ready`, or, where the witness and
an engine that stays do not hear each other or do not verify each other's
clocks, `ENGINE and WITNESS do not hear each other directly` or `ENGINE and
WITNESS do not verify each other's clocks` with their addresses. If
`MfdkClockUnverified` fires with it, compare `mfdk_clock_offset_seconds`
and `mfdk_peer_rtt_seconds` on the witness with the guard,
`mfdk_clock_guard_seconds`: a wrong clock
gives a high offset alone, a delay in one direction an offset of half the
round trip. Mend the clock or the network, or move the witness to a node
closer to the engines. `mfdk.rollGate.skipOnce` does not help: the engine
left alone withholds.

## Share a flow between two functions

[Deploy](../guides/deploy.md) checks one process in a private domain.
To use these values, supply an existing shared domain, a
live video source and the MXL CSI driver. They are the values of the
examples v210 and probe, for which MFDK builds no image: put the ports of
two functions of your own in their place, each with its image and
[chart](#rendering-a-chart).

The MXL domain uses shared memory on one node. Both singletons need
the source's node and domain. In both releases replace `media` with
the source's domain and `worker-1` with its node's
`kubernetes.io/hostname` label value.

For [v210](../../examples/v210/), use an existing `video/v210` source at
50 grains/s up to 1920x1080. Replace the `src` ID with its flow ID.

```yaml
redundancy:
  enabled: false
nodeSelector: {kubernetes.io/hostname: worker-1}
mxl: {domainName: media, csi: {enabled: true}}
mfdk:
  io:
    - {direction: Input, port: src, type: MxlFlow, id: 8f7e9be3-e818-4a43-92ff-e945410ed730}
    - {direction: Output, port: clean, type: MxlFlow, id: 6fe114bb-07db-471b-a3bf-f39c06c11ed8}
```

For [probe](../../examples/probe/), give `watched-00` the ID of `clean`.

```yaml
metrics: {inputLatenessHistogram: true}
nodeSelector: {kubernetes.io/hostname: worker-1}
mxl: {domainName: media, csi: {enabled: true}}
mfdk:
  io:
    - {direction: Input, port: watched-00, type: MxlFlow, id: 6fe114bb-07db-471b-a3bf-f39c06c11ed8}
```

Check `watched-00` in `inputs` on the probe's [`/status`](observability.md).
Its `state` starts as `live` even before the first arrival. To confirm
grains are arriving, read `/metrics` on port 9090 of the same probe pod
twice, a few seconds apart. The second value of
`mfdk_input_commit_lateness_seconds_count{input="watched-00"}`
must be higher than the first.

For replicated outputs see [Merged outputs](#merged-outputs).

## Merged outputs

At n and 2w each `mfdk.io` entry with direction `Output` and type
`MxlFlow` gets a cluster-scoped `MxlFlowRedundancySet` named
`<namespace>.<release>.<port>`. The port matches an output by name, else
a family by its name pattern. Its members are the flows engine slot k
writes:

```
uuidv5(8ff3673d-e110-4192-97ee-847aa91e0b3c, <output flow id> NUL "replica-" <k>)
```

The set installs with the CRD alone. The merged output needs mxl-k8s
installed in the namespace `mxl-system`, the only one where its agent may
write its Leases, with its chart values `mxlfs.enabled: true` and
`agent.csi.enabled: true`, both off by default, on nodes that have the
mxlfs kernel module, and the function's `mxl.csi.enabled: true`. Without
them the engines turn ready and no merged flow appears. On a node without
the module mxl-k8s records the event `MxlfsUnavailable`. The merge was run
with mxl-k8s 1.1.0-rc.76 and mxlfs 0.1.0-rc.2, for video and audio outputs.

Set the function's `mxl.memoryFsTypes: [1836608614]` too, the type of
mxlfs. Without it the RT set-up step
[`domain`](../concepts/rt-setup.md#steps) is degraded, which `rt.strict`
refuses with exit 78.

A node has the merged flow only once a process there opens it by its id.
Listing the domain's directory does not ask for it, and while no node
does, the set's `OutputReady` condition is `True` with the message
`no node wants the output`.

An L3 output other than audio takes `FirstArrival`, every other output
`Ordered` with a `skewBudget` of 40 ms. The merge waits up to half of
it, 20 ms, for the member it prefers, then takes another one for good. A
function reading an `Ordered` output counts these 20 ms in its
[margin floor](../concepts/verification.md#margin-floor). Whether readers keep
the merged output open as an engine is replaced depends on
[their node](../concepts/limits.md#which-updates-keep-the-output).

The output and its members carry `mxl.domainName` as their domain. Leave
it empty for the platform's primary domain, also where that domain has a
name: the set names the primary domain by leaving the domain out. A set's
output that names a domain other than `mxl.domainName` is refused; with
`mxl.domainName` empty the output's own `domain` is not checked.

## Refusals

A render fails, naming the cause, when

- the library version differs from `mfdk.chartContract`;
- the engine set's name, or at 2w the witness set's, is longer than 52
  characters, since the controller-revision-hash label adds 11;
- `replicaCount` is above 1 outside lockstep, or no majority of
  `mfdk.component.replicas`, or above it;
- a StatefulSet of the release runs another mode;
- the upgrade starts further engines of a running set, and not every live one
  runs on a pod template that names `mfdk.component.replicas` engines:
  `MFDK_ENGINES` of the live StatefulSet is another count, its
  `observedGeneration` is not its `generation`, or its current revision is not
  its update revision;
- the upgrade leaves running no majority of a set's live engines, as from 7 to
  3, and more engines are ready than it leaves;
- `resources.cpu` is set beside hard-rt capabilities;
- the settings, `config` and `mfdk.io`, take more than 240 KiB as pod
  annotations, of which Kubernetes allows 256 KiB on a pod;
- neither `mxl.csi.enabled` nor `mxl.volume` names the MXL domain;
- in a set, an output port matches no output, or names a domain other
  than a non-empty `mxl.domainName`;
- the route host label is longer than 63 characters, or the route has
  neither `ingress.hostname` nor `ingress.clusterDomain`;
- with `networkPolicy.enabled`, `networkPolicy.nmosFrom` is empty while
  NMOS is on, `networkPolicy.apiFrom` while the route is on, or
  `networkPolicy.opsFrom` while the ServiceMonitor is on. The chart
  does not see other NetworkPolicies, so the namespaces of peers that
  one of the user's own admits are listed here too;
- without `networkPolicy.enabled`, `networkPolicy.apiFrom`, `opsFrom` or
  `nmosFrom` names a namespace: no policy would close a port;
- `auth.mode` is `oidc` without `oidc.issuer` or `oidc.clientId`, or
  with the route and without `oidc.clientSecret`;
- `auth.mode` is `off` with the route.

`<set>` below is `<release>-<component>`, the `r-c` of the diagram, such as
`timecode-tcgen`. With `auth.mode` `oidc` and the route, the chart keeps a Secret
`<set>-session-key` whose key `k1` it generates once; a key added
beside it is read by every engine within 10 s of the kubelet
[refreshing the mounted Secret](https://kubernetes.io/docs/concepts/configuration/secret/#mounted-secrets-are-updated-automatically),
and the greatest name seals, its digit runs compared as numbers so `k10`
follows `k9`. With
`token`, or `oidc` and `auth.token`, it keeps `<set>-api`,
whose `token` it generates once and whose optional `previous` is taken
beside it; the engines read both only when they start, so a changed
token needs a restart of the pods. Neither is removed on uninstall.

### Revoke a key

To end the trust in a key at once, change it as below, then delete the
engines' pods one at a time, each once the one before is ready again
([the commands](../concepts/replication.md#rotate-the-peer-ca)). A
set keeps its commands in memory, so a majority deleted together
[restarts empty](../concepts/replication.md#restart-empty); a singleton
that is not persistent loses its commands with its pod. The set keeps its
output while its pods go one at a time; a singleton's stops until its new
pod runs. Until the last pod is replaced, the engines disagree: a client
of the Service gets 401 from some of them, with the old key or the new.

| key | change | an engine not restarted takes the old one |
|---|---|---|
| session key | in `<set>-session-key`, replace the value of `k1` by at least 32 bytes and remove every other key. A key only added revokes nothing, and with no key left the engines keep those they hold until they restart, which then exits 78. Everybody signs in again | until 10 s after the kubelet refreshed the mounted Secret |
| API token | in `<set>-api`, replace `token` and remove `previous` | until its restart |
| the issuer's signing key | remove it at the issuer | for [10 min, or 1 h](http-api.md#bearer-tokens) while the issuer gives no usable key |

This gives the API token a new value and removes `previous`. For the session
key, name its Secret and write `k1` for `token`.

```sh
new=$(openssl rand -hex 32 | tr -d '\n' | openssl base64 -A)
kubectl patch secret timecode-tcgen-api --type=json \
  -p '[{"op":"replace","path":"/data","value":{"token":"'"$new"'"}}]'
```

Removing the issuer's key ends bearer tokens, not browser sessions: replace
the session key too to end those.

After a change of the session key or the API token, run `helm upgrade` with
the version and values in use, so that a revision holds the new key. A
revision from before holds the old one. `helm rollback` to it fails with a
conflict on the Secret, and may have changed the other objects by then; with
`--force-conflicts` it brings the revoked key back. To go
back past the change, upgrade to the old version instead, which keeps the
Secret as it is in the cluster:

```sh
helm get values NAME --revision REVISION -o yaml > old.yaml
helm upgrade NAME OLD_CHART -f old.yaml --set mfdk.rollGate.skipOnce=OLD_CHART_VERSION
```

`OLD_CHART` is the chart of that revision. `skipOnce` leaves out the
[roll gate](#roll-gate), which a rollback does not have either. An old
version that lacks a command the set has enabled
[exits 78](../concepts/limits.md#which-updates-keep-the-output).

Install with Helm against the cluster. A render without one, as
`helm template` makes, cannot read back the Secrets the chart generated:
each has a new peer CA, API token and session key, and applying it
replaces the ones the running engines use. So a tool that renders the chart by
itself and applies the result must not run on a live instance. Such a render also
has no [roll gate](#roll-gate) and does not refuse a changed mode.

## Versions and tests

`chart/mfdk-chart/Chart.yaml` carries version 0.0.0. The fixture charts in
`chart/fixtures` are generated against that version from the declarations
in `crates/mfdk-chart/tests/fixtures.rs` and from the timecode example;
`MFDK_BLESS=1 cargo test -p mfdk-chart` rewrites them. They serve the
chart's tests only: a binary of another MFDK version refuses their
`mfdk.chartContract`.

`chart/tests/check.sh` packages the library beside each fixture, runs its
helm-unittest suites from `chart/tests/unit`, renders it in each mode in
`chart/tests/modes` and validates the objects with kubeconform, custom
resources included, and checks the contract refusal and the peer CA's
key type and validity. It needs helm with the unittest plugin,
kubeconform, go, curl and openssl, and `KUBERNETES_VERSION`,
`KUBERNETES_SCHEMA_REF`, `CRDS_CATALOG_REF` and `MXL_K8S_REF`, which pin
the schemas. The `chart` job's env in `.github/workflows/ci.yml` holds
the four, and `HELM_UNITTEST_VERSION` and `KUBECONFORM_VERSION` there
pin the test tools. On Linux amd64, install both for the current shell
from the checkout's root with yq and tar:

```sh
u=$(yq -r '.jobs.chart.env.HELM_UNITTEST_VERSION' .github/workflows/ci.yml)
k=$(yq -r '.jobs.chart.env.KUBECONFORM_VERSION' .github/workflows/ci.yml)
tools=$(mktemp -d)
export HELM_PLUGINS="$tools/plugins" PATH="$tools:$PATH"
mkdir -p "$HELM_PLUGINS/unittest"
curl -fsSL "https://github.com/helm-unittest/helm-unittest/releases/download/v$u/helm-unittest-linux-amd64-$u.tgz" -o "$tools/plugin.tgz"
curl -fsSL "https://github.com/yannh/kubeconform/releases/download/$k/kubeconform-linux-amd64.tar.gz" -o "$tools/schema.tgz"
tar -xzf "$tools/plugin.tgz" -C "$HELM_PLUGINS/unittest"
tar -xzf "$tools/schema.tgz" -C "$tools" kubeconform
helm plugin list
kubeconform -v
```

Check that `unittest` and kubeconform report the pinned versions.
Run the suites in the same shell:

```sh
eval "$(yq -r '.jobs.chart.env | to_entries | .[] | select(.key | test("^(KUBERNETES_|CRDS_|MXL_K8S_)")) | "export " + .key + "=" + .value' .github/workflows/ci.yml)"
chart/tests/check.sh
```

Each helm-unittest suite prints `Charts: 1 passed, 1 total` and each
kubeconform run a `Summary:` line with `Invalid: 0, Errors: 0`. A
passing run exits 0 and ends with:

```text
contract mismatch refused
Certificate will not expire
Certificate will expire
peer CA is P-256 for five years
```

The readiness vectors
run with `go test -count=1 ./...` in `chart/tests`; the count keeps go
from reusing a cached result when only `chart/readiness.json` changed.
It prints an `ok` line for `github.com/qvest-digital/MFDK/chart/tests/readiness`
and `[no test files]` for `crd2schema`.

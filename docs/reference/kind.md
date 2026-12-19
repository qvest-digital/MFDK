# Kind runner

`mfdk-kind` brings up a kind cluster for a checkout, runs the kind cases
against a function's chart and images, writes a report, and deletes the
cluster.

```mermaid
flowchart LR
    up["kind create cluster<br/>name from the checkout path"] --> knd["MFDK-KND-001<br/>nodes Ready, evidence"]
    up --> setup["kind load images<br/>apply CRDs<br/>render the chart"]
    setup --> red["MFDK-RED-009<br/>cold install per mode"]
    knd --> down["kind delete cluster"]
    red --> down
    down --> report["report.json, exit code"]
```

```sh
mfdk-kind --descriptor FILE --library DIR --node-image REF \
    [--image REF] [--load REF]... [--crd FILE]... [--case ID]... \
    [--checkout DIR] [--out DIR]
```

| flag | what it gives |
|---|---|
| `--descriptor` | the function's `mfdk.descriptor.json` |
| `--library` | the `mfdk-chart` library chart, packaged into the function chart |
| `--node-image` | the kind node image, by digest |
| `--image` | the function's image, which the chart's pods run |
| `--load` | an image copied onto every node, repeated |
| `--crd` | a CustomResourceDefinition applied before the installs, repeated |
| `--case` | a case to run, repeated; without it every case runs |
| `--checkout` | the checkout the cluster is named after, `.` by default |
| `--out` | where the report and evidence go, `target/mfdk/kind` under the checkout by default |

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

## Releases and the handle

The function chart is rendered from the descriptor with `--image` and
the library chart at `--library`, not taken from a published bundle. A
booking's values set only the keys the class schema renders: the mode's
`redundancy` keys, one booked output id per declared output, and an
in-memory `emptyDir` per pod as the MXL domain. An output id is a
version 4 shaped UUID from a hash of the namespace and the port, so a
rerun books the same ids.

The handle is the class readiness expression of [chart.md](chart.md#readiness)
evaluated over every StatefulSet of the release, with the object bound
as a dynamic value as there. The runner evaluates it itself. The evaluator takes
integer and string literals without escapes, field selection, map and
list indexing, `has()`, `int()`, `string()`, `!`, `&&`, `||`,
comparisons and `?:`. Any other construct is an error, which reads as
not ready.

## Cases

| id | checks |
|---|---|
| MFDK-KND-001 | every node is Ready within 300 s, the evidence of an empty namespace is written, and kind lists no cluster of the name after teardown |
| MFDK-RED-009 | a cold install in each mode the profile offers turns its handle ready within 300 s; in a set, one engine StatefulSet runs the mode's N engines (the default replica count at N, two at 2 + W), and each declared output has one MxlFlowRedundancySet listing, slot by slot, the N member flow ids the runtime derives from the booked output id (`mfdk_mxl::member_flow_id`); at 2 + W, one witness StatefulSet runs, and each of its pods' `/status` holds a committed timing with w, g and D |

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
timecode chart in each mode and checks that the handle holds over each
rendered StatefulSet exactly when it has its `ready-min` ready pods. The
job uploads `target/mfdk/kind/` as `kind-<arch>`, after a step that
fails the job, and skips the upload, if any file there is named like a
kubeconfig or holds `client-key-data`, `PRIVATE KEY`, or `token:`
with a value of 16 or more characters, quoted or not. The chart's own
`token: false` is not one.

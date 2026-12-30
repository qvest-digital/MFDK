# Deploy

This guide runs the timecode example on a local Kubernetes cluster made
with [kind](https://kind.sigs.k8s.io), installed with Helm. It needs the
image from the [build guide](build.md), kind, kubectl, Helm 4 and curl. It was
run with kind 0.32 and its default node image, Kubernetes 1.36.1, and with
Helm 4.2.

```mermaid
flowchart LR
  image["image mfdk-example-timecode:local"] -- "kind load" --> node["kind node"]
  chart["chart/fixtures/timecode + mfdk-chart"] -- "helm install" --> sts["StatefulSet timecode-tcgen"]
  values["values: image, MXL domain, configured flow"] --> sts
  sts --> pod["pod timecode-tcgen-0"]
  node --> pod
```

A function's Helm chart is generated from its descriptor and holds no
templates of its own: it includes the library chart `mfdk-chart`, which
renders every object. `chart/fixtures/timecode` is the timecode example's
generated chart. [Chart](../reference/chart.md) lists its values and
objects.

## 1. Create a cluster

Use an unused cluster name and local port. This guide uses `mfdk`
and 19090. [Customize](customize.md) also uses `mfdk-lockstep` and
18080. Run `kind get clusters` first. Stop if a name is taken.

```sh
kind create cluster --name mfdk --wait 120s
```

It prints `Set kubectl context to "kind-mfdk"`: kubectl now talks to
this cluster.

## 2. Load the image

The cluster cannot pull an image that exists only in the local Docker, so
copy it onto the node:

```sh
kind load docker-image mfdk-example-timecode:local --name mfdk
```

## 3. Add the library chart

```sh
helm package chart/mfdk-chart -d chart/fixtures/timecode/charts
```

It prints `Successfully packaged chart and saved it to:
chart/fixtures/timecode/charts/mfdk-chart-0.0.0.tgz`. No MFDK chart is
published yet, so the dependency is packaged from the source.

## 4. Configure it

An instance's values say which image runs, where the MXL domain is, and
which flow each port writes. The MXL domain is shared memory between the
processes on one node. Here an in-memory `emptyDir` is private to the
pod. Choose any UUID for the flow:

```sh
mkdir -p target
cat > target/timecode-values.yaml <<'EOF'
image: mfdk-example-timecode:local
mxl:
  volume:
    emptyDir:
      medium: Memory
mfdk:
  io:
    - {direction: Output, port: timecode, type: MxlFlow, id: 3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b}
nmos:
  clusterSeed: mfdk-tutorial
EOF
```

Without the `mfdk.io` entry the process refuses to start: it exits 78
with `io.json configures output timecode 0 times, not once`. The
timecode example has NMOS IS-04 on, so it also needs `nmos.clusterSeed`,
a name for the cluster that its NMOS ids are derived from
([NMOS IS-04](../concepts/nmos.md)); without it the process exits 78
with `NMOS is on and MFDK_NMOS_SEED is empty`.

## 5. Install it

```sh
helm install timecode chart/fixtures/timecode -f target/timecode-values.yaml
kubectl wait --for=create --for=condition=Ready pod/timecode-tcgen-0 --timeout=180s
```

Helm prints `STATUS: deployed`, and kubectl `pod/timecode-tcgen-0
condition met` twice, once per `--for`, the second as the pod is ready. Its log is JSON lines;
the line with `"event":"readiness"` says `"ready":true`:

```sh
kubectl logs timecode-tcgen-0 | grep '"event":"readiness"'
```

The log also holds `rt.degraded` warnings: a kind pod lacks what the
real-time set-up asks for, such as CAP_SYS_NICE, and none of its steps
stops the start. [RT set-up](../concepts/rt-setup.md#steps) lists each
step and when it is degraded.

## 6. Look at it

The pod serves its probes and metrics on the `ops` port, 9090;
[Observability](../reference/observability.md) lists every endpoint,
metric and log event. Forward the port to local port 19090 and read two
of them:

```sh
(
  kubectl port-forward --address 127.0.0.1 service/timecode 19090:9090 > target/port-forward.log 2>&1 &
  forward=$!
  trap 'kill "$forward" 2>/dev/null || true' EXIT
  sleep 3
  if ! kill -0 "$forward" 2>/dev/null || ! grep -q 'Forwarding from 127.0.0.1:19090' target/port-forward.log; then
    cat target/port-forward.log >&2
    exit 1
  fi
  curl -fsS --max-time 10 -w '%{http_code}\n' 127.0.0.1:19090/readyz || exit 1
  for sample in 1 2; do
    date +%s
    curl -fsS --max-time 10 127.0.0.1:19090/metrics | grep '^mfdk_tick_total' || exit 1
    if [ "$sample" = 1 ]; then sleep 5; fi
  done
)
```

`/readyz` prints `ok` and `200` while the function is ready.
`mfdk_tick_total{output="timecode"}` counts ticks. Divide the increase
by the elapsed seconds between timestamps. At the default 50 ticks
per second, expect about 250 more ticks after five seconds.

This checks the process and tick rate. To read a flow from another
pod, [share a domain](../reference/chart.md#share-a-flow-between-two-functions).

The singleton and each replica serve the command API on port 8080.
With `auth.mode` unset as here, otherwise valid REST requests get 401;
[Optional authenticated jam](customize.md#optional-authenticated-jam) sends one with a token.
See [Identity and roles](../reference/http-api.md#identity-and-roles)
for exceptions.

## 7. Remove it

Continuing to [Customize](customize.md)? Keep the cluster and values
file and skip deletion. Otherwise remove the cluster.

```sh
kind delete cluster --name mfdk
```

To remove only the instance, run `helm uninstall timecode`. This one has no
Secret. Of a set the [peer CA](customize.md#run-2--w) stays, and of any
instance its [API token and session key](../reference/chart.md#refusals).

## Limits

- `chart/fixtures` holds the timecode example's chart; the others there
  are test charts without a function.
  [`mfdk-render`](../reference/chart.md#rendering-a-chart) renders the
  chart of any other function, another example included.
- [Customize](customize.md) changes the instance: parameters, mode and
  replicas, and the image base.

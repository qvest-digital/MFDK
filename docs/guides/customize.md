# Customize

This guide changes what the [deploy guide](deploy.md) installed: a
parameter, the mode and replicas, and the image base. Each change is a
value of the function's chart or image build. Keep the cluster and
values file from Deploy, or run its steps 1 to 5.

Before changing or uninstalling a
release or applying a CRD, run `kubectl config current-context`.
Stop unless it prints `kind-mfdk` here or `kind-mfdk-lockstep` after
creating the lockstep cluster.

## Parameters

A function's parameters are the `config` values of its chart, with the
defaults its descriptor declares. The timecode example has `drop_frame`,
`grain_rate`, `tai_utc_s` and `utc_offset_s`:

```sh
helm upgrade timecode chart/fixtures/timecode -f target/timecode-values.yaml --set config.utc_offset_s=3600
kubectl rollout status statefulset/timecode-tcgen --timeout=180s
```

Helm prints `STATUS: deployed`, and kubectl `statefulset rolling update
complete` once the pod restarted with the new value. Each update of a
singleton interrupts its output, and one that is not `persistent`, as
here, [loses its
commands](../concepts/limits.md#which-updates-keep-the-output). The
chart's schema checks each value before anything changes:

```sh
helm upgrade timecode chart/fixtures/timecode -f target/timecode-values.yaml --set config.drop_frame=maybe
```

Helm refuses it, `at '/config/drop_frame': got string, want boolean`, and
the running pod is left as it was. What a parameter change does to a
running replica set depends on its class:
[Change classes](../concepts/change-classes.md).

## Mode and replicas

The mode is chosen per instance where the function's profile offers more
than one. `redundancy.enabled: true` runs lockstep N; adding
`redundancy.witness: true` runs 2 + W;
[Chart](../reference/chart.md#modes) has the keys. The witness pod of
2 + W runs `ghcr.io/qvest-digital/mfdk-witness` at the chart contract version,
which a [release](../reference/images.md#release) publishes and
[Run 2 + W](#run-2--w) builds. The mode of a running instance does
not change:

```sh
helm upgrade timecode chart/fixtures/timecode -f target/timecode-values.yaml --set redundancy.enabled=true
```

Helm refuses it:

```text
Error: UPGRADE FAILED: execution error at (tcgen/templates/function.yaml:1:4): mfdk: the instance runs in mode 1 and the values ask for n; a mode change needs a fresh install
```

`1`, `n` and `2w` are the [modes](../reference/chart.md#modes): the
singleton, lockstep N and 2 + W. A lockstep or 2 + W instance with a
configured output renders an `MxlFlowRedundancySet` per
output flow, a custom resource of
[mxl-k8s](https://github.com/qvest-digital/mxl-k8s). The cluster needs
the resource definition (CRD) to accept it. The lockstep exercise
installs the CRD and checks engine readiness. Observing merged output
also needs mxl-k8s itself, with [mxlfs
on](../reference/chart.md#merged-outputs), which its chart leaves off. The
fresh install a mode change needs removes the release and installs it again
with the mode's keys. The output stops meanwhile, and the
[commands are lost](../concepts/limits.md#which-updates-keep-the-output):

```sh
helm uninstall timecode --kube-context kind-mfdk
helm install timecode chart/fixtures/timecode -f target/timecode-values.yaml \
  --set redundancy.enabled=true
```

`helm uninstall` prints `release "timecode" uninstalled`. On the kind
cluster here the install then ends with:

```text
Error: INSTALLATION FAILED: unable to build kubernetes objects from release manifest: resource mapping not found for name: "default.timecode.timecode" namespace: "" from "": no matches for kind "MxlFlowRedundancySet" in version "mxl.qvest-digital.com/v1alpha1"
ensure CRDs are installed first
```

It leaves no release, so the [Deploy](deploy.md) guide's `helm install`
installs the singleton again. [Run lockstep and send a
command](#run-lockstep-and-send-a-command) installs the CRD on a
cluster that holds a set.

`mfdk.component.replicas` sets N, an odd count within the range the
descriptor declares, 3 to 7 for timecode. The schema refuses an even one:

```sh
helm template timecode chart/fixtures/timecode -f target/timecode-values.yaml \
  --set redundancy.enabled=true --set mfdk.component.replicas=5 | grep '^  replicas:'
```

It prints `  replicas: 5`; with `4` Helm refuses the values. Do not apply what
`helm template` prints to a running instance: it has
[new secrets](../reference/chart.md#refusals).

### Change the number of engines

`replicaCount` says how many of the N engines run; left at its default, all of
them do. Each engine needs a node of its own, so 5 engines take five nodes. A
running set takes a larger N in two upgrades, from 3 to 5:

```sh
helm upgrade NAME CHART -f VALUES --set mfdk.component.replicas=5 --set replicaCount=3
# once every engine is replaced and available
helm upgrade NAME CHART -f VALUES --set mfdk.component.replicas=5 --set replicaCount=5
```

```text
3 engines --(first: replaced one at a time, now naming 5)--> 3 engines
3 engines --(second: engines 3 and 4 start and join)-------> 5 engines
```

The first is done once `status.currentRevision` of the StatefulSet equals
`status.updateRevision`. Before that, and where one upgrade takes both steps,
the chart refuses the second. The state and the commands are kept, and the
engines miss no tick, but the merged output can have a
[short gap](../concepts/limits.md#which-updates-keep-the-output) at each step.

From 3 to 7 the set goes through 5: `replicaCount` is a majority of N. A
smaller N takes one upgrade, with `replicaCount` at its default or at the new N.
From 7 to 3 it goes through 5 too: the engines that stay must be a
majority of those that ran. The chart refuses either way at once.
Run each change while every engine is ready. An install leaves `replicaCount` at
its default, since a new set starts only once all N engines hear each other.
`helm rollback` checks nothing: do not grow a set with it, nor take one from 7
to 3.

## Run lockstep and send a command

Readiness needs no API token. The optional jam exercise needs permission
to read Secret `timecode-tcgen-api` and forward a pod port, plus local
port 18080 free. Skip it to keep the token unread.

Remove the deploy guide's cluster with `kind delete cluster --name mfdk`.
Keep the image and values file.

A lockstep set places each engine on a node of its own, so this cluster
has a control plane and three workers. The chart's
`MxlFlowRedundancySet` needs only its CRD, from mxl-k8s at the commit
the `kind` job pins. `auth.mode=token` gives the command API a token,
which the chart keeps in the Secret `timecode-tcgen-api`. From the
checkout, with the image of [Build](build.md#1-build-it) and the
library chart and `target/timecode-values.yaml` of [Deploy](deploy.md)
steps 3 and 4:

```sh
printf '%s\n' 'kind: Cluster' 'apiVersion: kind.x-k8s.io/v1alpha4' 'nodes:' \
  '- role: control-plane' '- role: worker' '- role: worker' '- role: worker' > target/kind-lockstep.yaml
kind create cluster --name mfdk-lockstep --config target/kind-lockstep.yaml --wait 120s
kind load docker-image mfdk-example-timecode:local --name mfdk-lockstep
ref=$(yq -r '.jobs.kind.env.MXL_K8S_REF' .github/workflows/ci.yml)
kubectl --context kind-mfdk-lockstep apply -f "https://raw.githubusercontent.com/qvest-digital/mxl-k8s/$ref/config/crd/mxl.qvest-digital.com_mxlflowredundancysets.yaml"
helm install timecode chart/fixtures/timecode -f target/timecode-values.yaml \
  --set redundancy.enabled=true --set auth.mode=token
kubectl wait statefulset/timecode-tcgen --timeout=300s \
  --for=jsonpath='{.status.availableReplicas}'=3
```

kubectl prints `statefulset.apps/timecode-tcgen condition met` once all
three engines have been Ready for 10 s. `kubectl rollout status` can
return before that.

### Optional authenticated jam

This step uses `kubectl`, `curl`, `yq`, `base64 -d`, `seq`, `grep`, `cat`,
`sleep` and a shell with `kill` and `wait`.

The command API is on the `api` port, 8080, which kubectl forwards to
local port 18080. `jam` needs the `operator`
role, which the token carries. Until the set has a leader that stamps
commands, the API can return 503 `not_applied`. If the connection is
refused, curl prints `000` and the forward may close. The loop opens a
new forward for each attempt and limits each request to 10 seconds.

A 202 response confirms scheduling only. The loop prints it and
resends the same payload with the same `Idempotency-Key` to read the
original command's updated record. The parentheses keep a failed
attempt sequence from closing the shell.

```sh
(
  token=$(kubectl get secret timecode-tcgen-api -o jsonpath='{.data.token}' | base64 -d)
  [ -n "$token" ] || exit 1
  for i in $(seq 60); do
    kubectl port-forward --address 127.0.0.1 service/timecode 18080:8080 > target/port-forward.log 2>&1 &
    forward=$!
    sleep 3
    if ! kill -0 "$forward" 2>/dev/null || ! grep -q 'Forwarding from 127.0.0.1:18080' target/port-forward.log; then
      cat target/port-forward.log >&2
      code=000
    else
      code=$(curl -sS --max-time 10 -o target/jam.json -w '%{http_code}' \
      -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
      -H 'Idempotency-Key: jam-90000' -d '{"args": {"tc_frames": 90000}}' \
      127.0.0.1:18080/api/v1/commands/jam) || code=000
    fi
    kill "$forward" 2>/dev/null || true
    wait "$forward" 2>/dev/null || true
    echo "$code"
    case "$code" in
      000|503) ;;
      202) cat target/jam.json; echo ;;
      200)
        cat target/jam.json; echo
        yq -e '.name == "jam" and .status == "applied"' target/jam.json >/dev/null && exit 0
        echo "Jam was not applied" >&2
        exit 1 ;;
      *) echo "Jam failed with HTTP $code" >&2; exit 1 ;;
    esac
    sleep 5
  done
  echo "Jam still unconfirmed after 60 attempts (last code $code)" >&2
  exit 1
)
```

Only a 200 response with `"name":"jam"` and `"status":"applied"` passes
the check. Any other final response or 60 attempts without confirmation
exits 1. See [Command HTTP API](../reference/http-api.md).

If the set stays unready, check the restart counts, and the log of each
pod, or the previous one of a restarted pod (here slot 0):

```sh
kubectl get pods -l app.kubernetes.io/instance=timecode
kubectl logs timecode-tcgen-0
kubectl logs --previous timecode-tcgen-0
```

A lockstep engine that falls [beyond its catch-up budget](../concepts/scheduler.md#a-ticks-instants),
here one tick of 20 ms, logs `beyond the catch-up budget` and exits 75.
At ticks of 1 ms that budget is 10 ms.
The engine starts again [in its container](../concepts/rt-setup.md#preflight),
which the restart count does not show, and joins again. A loaded
or virtual machine that pauses for longer causes that now and
then; if it goes on, it means that the node cannot schedule the engine
in time.

If jam fails, inspect the logs above. To stop here after any result,
[remove the cluster](#remove-the-cluster). Otherwise continue below.

### Run 2 + W

2 + W runs two engines and a witness pod. The chart names the witness
image `ghcr.io/qvest-digital/mfdk-witness` with `mfdk.chartContract` as
its tag. This builds it from the domain runtime of
[Install](install.md#3-build-the-domain-runtime) step 3 under a local
name, loads it, and gives it the chart's name inside the kind nodes only,
so an image of that name in the local Docker stays as it is.
A mode change is a fresh install on the same cluster, so the jam above is
gone. The new
instance has its own [bootstrap marker](../concepts/runtime.md#replicas).
Slot 0 treats a marker from the previous install as absent.

```sh
version=$(yq -r '.mfdk.chartContract' chart/fixtures/timecode/values.yaml)
images/build.sh witness target/domain-runtime/opt/mxl --load -t mfdk-witness:local
kind load docker-image mfdk-witness:local --name mfdk-lockstep
for node in $(kind get nodes --name mfdk-lockstep); do
  docker exec "$node" ctr -n k8s.io images tag docker.io/library/mfdk-witness:local \
    "ghcr.io/qvest-digital/mfdk-witness:$version"
done
helm uninstall timecode --kube-context kind-mfdk-lockstep
kubectl wait --for=delete --timeout=300s pod -l app.kubernetes.io/instance=timecode
```

Helm keeps the Secrets `timecode-tcgen-peer-ca` and `timecode-tcgen-api`;
after an upgrade it lists only the second, and both stay. Stop if the
wait fails. Once the old pods are gone, install the new set.

```sh
helm install timecode chart/fixtures/timecode -f target/timecode-values.yaml \
  --set redundancy.enabled=true --set redundancy.witness=true
```

Individual waits can finish at different times. Check all three pods
in one listing. Allow 60 attempts with a five-second pause.

```sh
(
  for i in $(seq 60); do
    pods=$(kubectl get pods --request-timeout=5s --no-headers -l app.kubernetes.io/instance=timecode) || exit 1
    printf '%s\n' "$pods"
    if printf '%s\n' "$pods" | awk '
      $2 == "1/1" && $3 == "Running" { ready[$1] = 1 }
      END { exit !(ready["timecode-tcgen-0"] && ready["timecode-tcgen-1"] && ready["timecode-tcgen-w-0"]) }
    '; then
      exit 0
    fi
    sleep 5
  done
  echo "Engines and witness did not become ready together" >&2
  exit 1
)
```

Expect both engines and the witness to show `1/1 Running` together.
On failure inspect the [unready pods](../concepts/runtime.md#an-unready-pod).

### Remove the cluster

After inspection, even if a check failed, run this separately.

```sh
kind delete cluster --name mfdk-lockstep
```

Check the exit status and run `kind get clusters`. If deletion failed
and `mfdk-lockstep` is still listed, inspect the error and retry the
same deletion. Confirm the name is gone before creating another cluster.

## Extensions and devices

Extensions and devices are declared in the function's code, not in the
chart. The [stubdev](../../examples/stubdev/) example declares both;
[Extensions and devices](../concepts/extensions.md) explains them.

## Image base

A function image is built on the runtime image by default. The `flavour`
target puts the same libraries on a base of the caller's choice, such as
one that carries an accelerator's user-space runtime. `FLAVOUR_BASE` names
it by digest:

```sh
images/build.sh smoke-timecode target/domain-runtime/opt/mxl --load -t mfdk-example-timecode:flavour \
  --build-arg SMOKE_BASE=flavour \
  --build-arg FLAVOUR_BASE=ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18
docker run --rm mfdk-example-timecode:flavour --mfdk-selfcheck
```

The self-check exits 0, as on the runtime image. The build fails on a base
named without a digest, or one too old for libmxl:
[Accelerator flavour](../reference/images.md#accelerator-flavour).

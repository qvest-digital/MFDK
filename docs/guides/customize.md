# Customize

This guide changes what the [deploy guide](deploy.md) installed: a
parameter, the mode and replicas, and the image base. Each change is a
value of the function's chart, or of its image build. It needs the
cluster and the values file from the deploy guide; run steps 1 to 5
there first.

## Parameters

A function's parameters are the `config` values of its chart, with the
defaults its descriptor declares. The timecode example has `drop_frame`,
`grain_rate`, `tai_utc_s` and `utc_offset_s`:

```sh
helm upgrade timecode chart/fixtures/timecode -f target/timecode-values.yaml --set config.utc_offset_s=3600
kubectl rollout status statefulset/timecode-tcgen --timeout=180s
```

Helm prints `STATUS: deployed`, and kubectl `statefulset rolling update
complete` once the pod restarted with the new value. The chart's schema
checks each value before anything changes:

```sh
helm upgrade timecode chart/fixtures/timecode -f target/timecode-values.yaml --set config.drop_frame=maybe
```

Helm refuses it, `at '/config/drop_frame': got string, want boolean`, and
the running pod is left as it was. What a parameter change does to a
running replica set depends on its class:
[Change classes](../concepts/change-classes.md).

## Mode and replicas

The mode is chosen per booking where the function's profile offers more
than one. `redundancy.enabled: true` runs lockstep N; adding
`redundancy.witness: true` runs 2 + W;
[Chart](../reference/chart.md#modes) has the keys. The witness pod of a
2 + W booking runs `ghcr.io/qvest-digital/mfdk-witness`, which is not
published yet. The mode of a running booking does not change:

```sh
helm upgrade timecode chart/fixtures/timecode -f target/timecode-values.yaml --set redundancy.enabled=true
```

Helm refuses it, `a mode change needs a fresh booking`. A lockstep or
2 + W booking with a booked output renders an `MxlFlowRedundancySet` per
output flow, a custom resource of
[mxl-k8s](https://github.com/qvest-digital/mxl-k8s), so it installs only
on a cluster that runs mxl-k8s; on the kind cluster here Helm refuses it
with `no matches for kind "MxlFlowRedundancySet"`. The fresh booking
a mode change needs removes the release and installs it again with the
mode's keys:

```sh
helm uninstall timecode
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
books the singleton again.
Running lockstep N needs a cluster with mxl-k8s, and 2 + W also the
witness image; the guides set up neither.

`mfdk.component.replicas` sets N, an odd count within the range the
descriptor declares, 3 to 7 for timecode. The schema refuses an even one:

```sh
helm template timecode chart/fixtures/timecode -f target/timecode-values.yaml \
  --set redundancy.enabled=true --set mfdk.component.replicas=5 | grep '^  replicas:'
```

It prints `  replicas: 5`; with `4` Helm refuses the values.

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

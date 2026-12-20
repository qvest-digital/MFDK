# Function release

`.github/workflows/function-release.yml` is a reusable workflow a
function repository calls to release itself: one image per platform its
descriptor declares, one index over them, and the chart
[`mfdk-render`](chart.md#rendering-a-chart) writes for that index,
pushed as an OCI chart. A scaffold's `.github/workflows/release.yml`
calls it on each `v*` tag ([`mfdk new`](new.md)).

```mermaid
flowchart LR
  setup["setup<br/>platforms, image, version"] --> build["build, one job per platform<br/>Dockerfile, --mfdk-selfcheck, archive"]
  build --> publish["publish<br/>push by digest, index, chart"]
```

## Inputs

| input | default | meaning |
|---|---|---|
| `version` | the tag the run is on, without its leading `v` | the release version: the index tag and the chart version |
| `image` | `ghcr.io/<owner>/<repository>`, lower case | the image repository, on ghcr.io: the workflow signs in there with the run's token and refuses another registry |
| `builder` | the `BUILDER` default of the function's `Dockerfile` | the [builder](images.md#builder) image the build uses and `mfdk-render` runs in |
| `runtime` | the `RUNTIME` default of the function's `Dockerfile` | the runtime image the function's image starts from |
| `directory` | `.` | the function's directory in the checkout |
| `source-artifact`, `images-artifact`, `local-registry` | `""`, `""`, `false` | for the MFDK's own test: the function directory and the images from artifacts, and a registry on `localhost:5000` |

The caller grants `packages: write`, which the pushes need. The outputs
are `index`, the index as `<image>@<digest>`, `chart`,
`oci://<image>/charts/<function>`, and `version`.

## Jobs

- `setup` reads the platforms from `mfdk.descriptor.json`: `linux/amd64`
  builds on `ubuntu-24.04`, `linux/arm64` on `ubuntu-24.04-arm`, and any
  other platform fails the job.
- `build` runs once per platform on that platform's runner: it builds
  the function's `Dockerfile` natively with `BUILDER` and `RUNTIME` set
  from the inputs that are not empty, starts the image with
  `--mfdk-selfcheck`, which must exit 0, and uploads it as the artifact
  `function-image-<arch>`.
- `publish` runs only when every `build` job passed. It pushes each image
  by its digest, with no tag, through crane, pinned by version and
  checksum, builds the index over those digests and checks it, and only
  then tags it `<image>:<version>`. It fails, before any tag, when an
  image is missing, an image's platform is not the one it was built for,
  or the index does not list exactly the declared platforms. It then
  runs `mfdk-render` in the builder with the index as the image and the
  builder's library chart, packages the chart with `helm package` and
  pushes it with `helm push` to `oci://<image>/charts`.

```sh
helm install <release> oci://<image>/charts/<function> --version <version>
```

The chart names the image by the index's digest and carries the library
chart in `charts/`, so it installs without the library's repository,
also once the library is published.
Its `values.yaml` and `values.schema.json` describe every option of an
instance ([Chart](chart.md)).

## Before the MFDK's first release

No builder or runtime image and no library chart is published yet, so a
function's release sets the repository variables `MFDK_BUILDER` and
`MFDK_RUNTIME`, which its `release.yml` passes as `builder` and
`runtime`, to images built from the pinned commit with
`images/build.sh`. The witness image `mfdk-witness` the chart names at
2w is not published either, so an instance cannot run at 2w until then.

## The MFDK's test

CI's `release-test` job calls the workflow on the scaffold the `builder`
job writes and builds, with that job's builder and runtime images as
artifacts and `local-registry`: `publish` pushes the images, the index
and the chart to a registry on `localhost:5000` and uploads its storage.
`release-kind` serves that storage on kind's network, points each node's
containerd at it for `localhost:5000`, and runs `helm install` of the
pushed chart with its default mode, an MXL volume and a flow per output.
It passes when the release's StatefulSets have rolled out and its pods
are ready.

`release-refusals` runs `images/release_test.sh`, which runs the
workflow's own `setup` and `publish` scripts against a registry on
`localhost:5000`: a platform without a runner, an image outside
ghcr.io, a missing image and an image of another platform, none of
which tags anything, and the index of both platforms, tagged with the
version only.

All three run where the `builder` job runs, and on every release-please
PR.

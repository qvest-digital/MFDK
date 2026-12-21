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
  build --> publish["publish<br/>compare, push by digest, index, chart,<br/>attestations"]
```

## Inputs

| input | default | meaning |
|---|---|---|
| `version` | the tag the run is on, without its leading `v` | the release version: the index tag and the chart version |
| `image` | `ghcr.io/<owner>/<repository>`, lower case | the image repository, on ghcr.io: the workflow signs in there with the run's token and refuses another registry |
| `builder` | the `BUILDER` default of the function's `Dockerfile` | the [builder](images.md#builder) image the build uses and `mfdk-render` runs in |
| `runtime` | the `RUNTIME` default of the function's `Dockerfile` | the runtime image the function's image starts from |
| `directory` | `.` | the function's directory in the checkout |
| `attest` | `true` | attest the index and the chart where the repository allows it ([Attestations](#attestations)) |
| `source-artifact`, `images-artifact`, `local-registry` | `""`, `""`, `false` | for the MFDK's own test: the function directory and the images from artifacts, and a registry on `localhost:5000` |

The caller grants `packages: write`, which the pushes need, and
`id-token: write` and `attestations: write`, which the attestations
need. The outputs are `index`, the index as `<image>@<digest>`, `chart`,
`oci://<image>/charts/<function>`, `chart-digest`, the digest of the
chart's manifest, `version`, `change`, the change class from the
previous release, and `attested`.

## Jobs

- `setup` reads the platforms from `mfdk.descriptor.json`: `linux/amd64`
  builds on `ubuntu-24.04`, `linux/arm64` on `ubuntu-24.04-arm`, and any
  other platform fails the job.
- `build` runs once per platform on that platform's runner: it builds
  the function's `Dockerfile` natively with `BUILDER` and `RUNTIME` set
  from the inputs that are not empty, starts the image with
  `--mfdk-selfcheck`, which must exit 0, and uploads it as the artifact
  `function-image-<arch>`.
- `publish` runs only when every `build` job passed. Before it pushes
  anything, it compares the descriptor with the previous release's
  ([Change from the previous release](#change-from-the-previous-release)).
  It pushes each image
  by its digest, with no tag, through crane, pinned by version and
  checksum, builds the index over those digests and checks it, and only
  then tags it `<image>:<version>`. It fails, before any tag, when an
  image is missing, an image's platform is not the one it was built for,
  or the index does not list exactly the declared platforms. It then
  runs `mfdk-render` in the builder with the index as the image and the
  builder's library chart, packages the chart with `helm package` and
  pushes it with `helm push` to `oci://<image>/charts`. In a public
  repository it attests the index and the chart ([Attestations](#attestations)).

## Change from the previous release

The previous release is the highest `v*` tag reachable from the commit
released that does not point at it. `publish` reads that tag's
`mfdk.descriptor.json` in the function's directory and runs
`mfdk-compare` in the builder:

```
mfdk-compare --descriptor FILE --version VERSION --previous FILE --previous-version VERSION
```

It prints `change: <class>` and a line for each command of the previous
release the descriptor changed or dropped. The class is the highest the
step reaches at the default values
([Change classes](../concepts/change-classes.md)): `breaking` when the
config hash of the defaults in the default mode differs, `key` when the
key components or the `key` values of the defaults differ, else `roll`.
An instance's own values and the extension pins of the lock are not
compared.

A changed or dropped command needs a major version: a higher major
version, or below 1.0.0 a higher minor version. Without one
`mfdk-compare` exits 1 and the release stops before anything is pushed.
A new command needs none. [`mfdk check`](check.md) holds a branch to
the same rule against its package version, or with `--breaking`, which a
scaffold's CI passes for a `!` in the pull request's title or in a
commit subject since the last `v*` tag, accepts the change. Without a previous release,
or without a descriptor at its tag, nothing is compared and `change` is
empty.

The class goes into the job summary and the output `change`. A
scaffold's `release.yml` appends it to the GitHub release's notes in a
job of its own, the one granted `contents: write`.

## Attestations

`publish` attests the index and the chart with `actions/attest`: a SLSA
build provenance attestation per subject, signed through Sigstore and
stored with the repository's attestations. A private repository, a
pull request from a fork and a run with `attest` false skip them: a
private repository has attestations only on some GitHub plans, which
the run cannot tell, and a fork's pull request gets no OIDC token. The
output `attested` says whether they were made.

Set `workflow_sha` to the commit pinned in the caller's `uses` line.
From trusted release records, set `function_repo` to `owner/repo`,
`tag` to the full tag including `v` and `function_sha` to the tagged
commit. Use the release outputs `index`
(image path with digest), `chart` (OCI URL) and `chart-digest` (set
`chart_digest` to this value).

Run in Bash with `gh` and `jq`. Each check prints `true` only when
one verified subject contains both the expected name and digest.
The script stops on verification failure or a missing match.

```bash
set -euo pipefail
for ref in "oci://$index" "$chart@$chart_digest"; do
  path=${ref#oci://}
  gh attestation verify "$ref" --repo "$function_repo" \
    --signer-workflow qvest-digital/MFDK/.github/workflows/function-release.yml \
    --signer-digest "${workflow_sha:?}" --source-ref "refs/tags/${tag:?}" \
    --source-digest "${function_sha:?}" --format json |
    jq -e --arg name "${path%@*}" --arg sha "${path##*@sha256:}" \
      'any(.[].verificationResult.statement.subject[]; .name == $name and .digest.sha256 == $sha)'
done
```

## Install a published chart

Without a published chart, [render one locally](chart.md#rendering-a-chart).
For a published chart, set `mxl.volume` or enable `mxl.csi.enabled`
in `instance.yaml`. Configure the function's ports under `mfdk.io`.
See [Configure it](../guides/deploy.md#4-configure-it) for an example.
Leave out the local image override to use the published image.

```sh
helm install <release> oci://<image>/charts/<function> --version <version> -f instance.yaml
```

The chart names the image by the index's digest and carries the library
chart in `charts/`, so it installs without the library's repository.
Its `values.yaml` and `values.schema.json` describe every option of an
instance ([Chart](chart.md)).

## Image versions

The scaffold pins the workflow by commit and the images by version.
For a commit other than the [release](images.md#release) commit, set
`MFDK_BUILDER` and `MFDK_RUNTIME` to images built from the pinned
commit, even if the version matches a release. The chart at 2w also
needs the witness image at the chart contract version.

## The MFDK's test

CI's `release-test` job calls the workflow on the scaffold the `builder`
job writes and builds, with that job's builder and runtime images as
artifacts and `local-registry`: `publish` pushes the images, the index
and the chart to a registry on `localhost:5000` and uploads its storage.
`release-kind` serves that storage on kind's network, points each node's
containerd at it for `localhost:5000`, and runs `helm install` of the
pushed chart with its default mode, an MXL volume and a flow per output.
With `rt.smt=false`, the engine requests three CPUs and leaves one for
system pods.
Only a release-please PR issues attestations, since each public record
is permanent. Before installation, CI checks both subjects against
the local reusable workflow at `GITHUB_WORKFLOW_SHA` and the pull
request merge ref and commit. It also checks that the index evidence
cannot stand in for the chart and that a wrong signer commit fails.
Other runs report the skip.
It passes when the release's StatefulSets have rolled out and its pods
are ready.

`release-refusals` runs `images/release_test.sh`, which runs the
workflow's own `setup` and `publish` scripts against a registry on
`localhost:5000`: a platform without a runner, an image outside
ghcr.io, a missing image and an image of another platform, none of
which tags anything, and the index of both platforms, tagged with the
version only. The builder's `mfdk-compare` skips comparison on a first
release and refuses a dropped command without a major version.

All three run where the `builder` job runs, and on every release-please
PR.

# Build an image

This guide packs the timecode example into a container image, the form a
function runs in on a cluster. It needs a machine set up by the
[install guide](install.md), with the domain runtime in
`target/domain-runtime`.

## What a function image is

A function image is the runtime image with one function binary added. The
runtime image is built `FROM scratch`: no shell and no package manager,
only the loader, the shared libraries the binary needs and libmxl under
`/opt/mxl`. Its entrypoint runs the binary through `mfdk-preflight`, which
checks the CPU first and starts an engine again that left to rejoin its set.
[Images](../reference/images.md) lists the content.

```mermaid
flowchart LR
  dr["target/domain-runtime/opt/mxl"] --> build["images/build.sh"]
  src["the function's crate"] --> build
  build --> image["function image: runtime + binary"]
```

## 1. Build it

Check [Docker configuration and build limits](install.md#what-the-machine-needs).
Choose an unused tag and use it throughout Deploy and Customize.

```sh
images/build.sh smoke-timecode target/domain-runtime/opt/mxl --load -t mfdk-example-timecode:local
```

`images/build.sh` builds a target of `images/Dockerfile` for this
machine's arch, compiling the function in a Rust container.
`smoke-timecode` is the target holding the timecode example; `--load` and
`-t` go to `docker buildx build` and put the image into Docker under that
name. Build output varies by driver. Check the tag after the build:

```sh
docker image ls mfdk-example-timecode:local
```

The list includes `mfdk-example-timecode` with tag `local`.

## 2. Check it

The binary answers two arguments without a cluster:

```sh
docker run --rm mfdk-example-timecode:local --mfdk-selfcheck
```

`--mfdk-selfcheck` checks the CPU, libmxl against the image's BOM, the
MFDK version, the lock, the binary's capabilities, name resolution and the
ops listener, prints nothing and exits 0. A failed step exits 78 and
prints `<step>: <why>`; [Self-check](../reference/images.md#self-check)
lists the steps.

```sh
docker run --rm mfdk-example-timecode:local --mfdk-describe
```

`--mfdk-describe` prints the function's descriptor, the JSON of what it
declares.

[Run a function on this machine](local.md) starts an image without a cluster.

## Other functions

`images/Dockerfile` has targets for the examples only:
`smoke-timecode`, `smoke-count` and `smoke-c`. A function that
[`mfdk new`](../reference/new.md) scaffolds carries a
[`Dockerfile`](../../crates/mfdk-cli/templates/rust/Dockerfile) of its
own. It builds the function in the MFDK builder image of the MFDK
version that scaffolded it, for the platform the image is built for,
and adds it to the runtime image of that version; the build arguments
`BUILDER` and `RUNTIME` name other images.

A [release](../reference/images.md#release) publishes both images.
[Start a function](install.md#5-start-a-function) takes both from a
release, or builds them at another commit, and
[Your first function](first-function.md#5-build-its-image) a scaffold's
image on them. The
`builder` job of [CI](../../.github/workflows/ci.yml) builds the builder
of both arches and starts a scaffold's image with `images/smoke.sh`.

## Next

[Deploy](deploy.md) runs this image on a local Kubernetes cluster.

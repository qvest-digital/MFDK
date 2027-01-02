# `mfdk new`

`mfdk new <name>` writes a function's repository from templates built
into the `mfdk` binary, blesses it and commits it once as the caller.
Blessing loads libmxl, so it runs where the domain runtime is at
`/opt/mxl`: [Start a function](../guides/install.md#5-start-a-function).

```
mfdk new <name> [--template count|source] [--arch host|all] [--mfdk-path <checkout>]
```

```
name, git identity, empty ./<name>   checked first; nothing is written on a refusal
templates -> ./<name>/               the same bytes for the same name and pin
Cargo.lock                           the MFDK's own, settled by cargo
MFDK_BLESS=1 cargo test              the descriptor and the lock
mfdk skills sync                     the project skills, their link and manifest
git init, commit                     the base the golden rows bless against
mfdk bless --base HEAD               the rows, amended into that one commit
```

| exit | when |
|---|---|
| 0 | the repository is written and committed |
| 2 | an error: a name that is no DNS label or that the runtime takes, no MFDK to pin, a failed build or bless |
| 3 | refused: `git config user.name` or `user.email` unset, or `./<name>` exists and is not an empty directory |

A name is at most 40 characters of `a-z`, `0-9` and `-`, starts with a
letter and does not end in `-`; the crate takes it with `_` for `-`.
A name the runtime's own series or log events take, such as `mxl-gain`,
`input` or `clock`, is refused too:
[the names the descriptor refuses](descriptor.md#names-and-limits-across-the-document-including-metrics-and-logevents).
`--arch` is `bless`'s: `all`, the default, writes rows for both
triples, the other one's under emulation ([goldens](../concepts/goldens.md)).
A builder [Install](../guides/install.md#5-start-a-function) builds holds
one arch and needs `--arch host`; without it `mfdk new` fails after the
build.

`--template` is `count`, the default, or `source`: [The templates](#the-templates).

For [release](release.md#golden-replay), start with `--arch host` and
import native rows from CI before merging.

## The pin

The scaffold depends on the MFDK by git at the commit the `mfdk` binary
was built from, which the build reads from `MFDK_SOURCE_REV`; a binary
built without it refuses unless `--mfdk-path` names a checkout, which
the scaffold then depends on by path. In the builder container, mount
the checkout at its path on the host, so that the scaffold also builds
outside, and let git read it there: `-v "$PWD:$PWD:ro"`, and
`git config --global --add safe.directory <checkout>` before `mfdk new`.
The binary's MFDK version sets
the default builder and runtime image tags. Those images match only
when the pin is the [release](images.md#release) commit. A later
commit can carry the same version. The pull then succeeds but
`mfdk check` rejects the builder's commit.

For any other pin, build both images at the pinned commit. Set
[`MFDK_BUILDER`](#a-builder-for-ci) to that builder for CI and pass
`BUILDER` and `RUNTIME` as [build arguments](images.md#builder) for
the function image.

The builder image carries `mfdk`, built from the commit the image is
built from, so `mfdk new` run there pins that commit. Cargo fetches the
MFDK from GitHub at that commit wherever the scaffold builds, so the
commit is one GitHub holds. [Upgrade the MFDK](../guides/upgrade.md) moves
a scaffold to a newer commit.

The identity is git's configuration where `mfdk new` runs; the new
repository has no configuration of its own, so its commit takes the
same. A step that fails after the first file is written removes what
`mfdk new` wrote, so a rerun can write it.

### Dependency updates

The generated `renovate.json` extends the public
[`github>qvest-digital/MFDK:mfdk`](../../mfdk.json) preset. Enable
Renovate on the function repository to receive one `deps(mfdk)` pull
request per [upgrade](../guides/upgrade.md#release-updates). A path
dependency stays local. The generated workflows pin every action by
commit, with its version in a comment; Renovate updates both. Without
Renovate they stay as generated.

### A builder for CI

A scaffold pinned at a [release](images.md#release) commit runs its CI in
the published builder and skips this. For another pin, this optional setup
requires native builds on both architectures, registry credentials to
push tags and create the index, and permission to set Actions variables
in the function's repository.

The scaffold's `.github/workflows/ci.yml` runs its `check` cells, one
on an amd64 runner and one on an arm64 runner, and its `ci` job in
the same builder image, and passes no registry credentials. So
that one reference holds amd64 and arm64, and its registry serves it
without credentials. A builder
[Start a function](../guides/install.md#5-start-a-function) step 5 builds
holds one arch, so one is built on a machine of each arch, from a
checkout at the commit the scaffold pins, and pushed under a tag of its
own. With `registry` naming a repository path in a registry this
machine can push to, from the checkout's root after step 5:

```sh
rev=$(git rev-parse HEAD)
arch=$(docker info --format '{{.Architecture}}' | sed 's/x86_64/amd64/; s/aarch64/arm64/')
docker tag mfdk-builder:host "$registry/mfdk-builder:$rev-$arch"
docker push "$registry/mfdk-builder:$rev-$arch"
```

The push ends with `<rev>-amd64: digest: sha256:<digest> size: <n>`.
On an arm64 machine, the domain runtime of Install step 3, the builder
of step 5 and the same commands, at the same commit, push the tag
`<rev>-arm64`. `docker buildx imagetools create` then writes one
image index over both tags, from either machine:

```sh
docker buildx imagetools create -t "$registry/mfdk-builder:$rev" \
  "$registry/mfdk-builder:$rev-amd64" "$registry/mfdk-builder:$rev-arm64"
```

Before switching CI, check both pulls on a machine without registry
credentials or credential helpers. Both must succeed anonymously.

```sh
docker pull --platform linux/amd64 "$registry/mfdk-builder:$rev"
docker pull --platform linux/arm64 "$registry/mfdk-builder:$rev"
```

Then, signed in with the GitHub CLI in the function's repository,
`gh variable set MFDK_BUILDER --body "$registry/mfdk-builder:$rev"` sets
the variable, which both cells and the `ci` job then run in.

## The scaffold

| path | what |
|---|---|
| `Cargo.toml` | the function crate and the workspace with `compute`, both default members, so a plain `cargo test` takes both |
| `src/lib.rs`, `src/main.rs` | a counter: one data output on a hard-rt domain at 50 grains per second, each grain the ticks processed plus an `offset` a command sets; the hard-rt host |
| `compute/` | the deterministic code the function crate calls, its dependencies the allowlist, `libm` pinned with software floats, and the MFDK's MFDK-LNT-001 list as its `clippy.toml` |
| `mfdk.descriptor.json`, `mfdk.lock.json` | blessed |
| `tests/golden/count.json` and its rows | one scenario with a command |
| `tests/no_alloc.rs` | the RT gates of `process` that [`mfdk check`](check.md#rt-gates-and-budget) runs: no allocation or free, and a `soak` it times |
| `Dockerfile`, `.dockerignore` | the function's image: built in the builder image of the MFDK version for the target platform, its binary given `cap_ipc_lock` and `cap_sys_nice`, on the runtime image of that version; the build arguments `BUILDER` and `RUNTIME` name other images, and `CARGO_BUILD_JOBS` limits the parallel compile jobs |
| `.github/workflows/ci.yml` | a native cell per arch in the builder image running fmt and [`mfdk check`](check.md), uploading its report and native golden rows, and the job `ci`, which fails unless every cell succeeded and merges their reports |
| `.github/workflows/release-please.yml` | release-please on each push to `main`, with the token in the secret `RELEASE_PLEASE_TOKEN`, else `GITHUB_TOKEN`, whose release PR and tag start no workflow, so neither the PR's CI nor `release.yml` runs |
| `.github/workflows/release.yml` | on a `v*` tag, the [function release](release.md) of the MFDK at the pin: the images, their index and the OCI chart; the variables `MFDK_BUILDER` and `MFDK_RUNTIME` override the default image tags for other commits. The `notes` job appends the change class to the release notes |
| `.github/release-please-*.json`, `renovate.json` | release-please, tags `v<version>`, and Renovate |
| `rust-toolchain.toml` | the MFDK's toolchain |
| `.agents/skills/`, `.claude/skills`, `.mfdk-skills.json` | the project [skills](skills.md) of the `mfdk` that ran |

### The templates

Take `source` for a function without inputs whose grains need
[nothing from an earlier tick](declarations.md#state-class), and whose tick
needs no guaranteed CPU, such as one small data grain per tick of 10 ms or
more. A count or a phase computed from the index needs no earlier tick. A command and its state can be
[added to it](../guides/port.md#5-move-the-function). Every other function
starts from `count`, a hard real-time counter with a command and state.

The table describes `count`. With `--template source` these files differ:

| path | what |
|---|---|
| `src/lib.rs`, `src/main.rs` | a source without inputs, commands or state: one data output on a soft-rt pull domain at the parameter `grain_rate`, each grain its own index in 8 bytes; the pull loop |
| `compute/src/lib.rs` | the bytes of a grain from its index |
| `tests/golden/count.json` | one scenario, a range of indices |
| `tests/no_alloc.rs` | `process` neither allocates nor frees, and writes the index; without the `soak`, as `mfdk check` times hard-rt domains only |
| `Cargo.toml` | ends with the record of the template, which an [upgrade](../guides/upgrade.md#3-carry-the-template-changes) reads |

```toml
[package.metadata.mfdk]
template = "source"
```

A function without this record is a `count`.

### A README badge

`mfdk new` writes no `README.md`. The one you write can show that the
function is built with the MFDK:

[![built with MFDK](../assets/built-with-mfdk.svg)](https://github.com/qvest-digital/MFDK)

```markdown
[![built with MFDK](https://raw.githubusercontent.com/qvest-digital/MFDK/main/docs/assets/built-with-mfdk.svg)](https://github.com/qvest-digital/MFDK)
```

### The profile

In both templates the profile offers the singleton, lockstep N and 2 + W by the instance's
`redundancy` keys, with the singleton as default and N = 3, and is
marked provisional: `Profile::per_booking(Mode::Lockstep).provisional()
.witness()`. In `source` the default of `grain_rate`, 50/1, is marked
[`provisional`](declarations.md#attributes) too.

# Images

The MFDK builds three images per arch, linux/amd64 and linux/arm64, each
natively on a host of that arch from `images/Dockerfile`. The runtime
and the witness images are `FROM scratch`: they hold no shell, package
manager or CA bundle. The builder is a Debian image.

| image | content |
|---|---|
| `mfdk-runtime` | the dynamic loader at its arch's path and the shared libraries `libmfdk.so`, libmxl and `mfdk-preflight` load, from Debian trixie; libmxl and [libmxl-monitoring](domain-runtime.md#libmxl-monitoring), stripped, and their licences from the domain runtime under `/opt/mxl`; `libmfdk.so.<major>` and `mfdk-preflight`; `/etc/ld.so.cache`; `/etc/nsswitch.conf`; the in-image BOM; licences, the crates' notices and the SBOM |
| `mfdk-witness` | `/mfdk-witness`, static against musl at the arch's generic baseline, its licence, musl's, the crates' notices and the SBOM |
| `mfdk-builder` | Debian trixie with the tools that build a function for both arches: [Builder](#builder) |

A function image is `FROM mfdk-runtime` with one binary. A Rust
function links the runtime crates statically and loads libmxl from
`/opt/mxl/lib/libmxl.so.1`; a C function links `libmfdk.so.<major>`,
which sits in the loader's directory for the arch. The image's entrypoint runs the binary
through the [preflight](../concepts/rt-setup.md#preflight), which checks the
CPU baseline and starts an engine that left to rejoin its set again:

```text
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/<function>"]
```

## Assembly

```mermaid
flowchart LR
  build["rust:1.100.1-trixie<br/>libmfdk.so, mfdk-preflight"] --> closure
  dr["domain runtime<br/>/opt/mxl"] --> closure
  closure["images/closure.sh"] --> runtime["mfdk-runtime"]
  bom["bom/bom.yaml + arch,<br/>mfdkVersion, domainRuntime"] -- "images/build.sh" --> runtime
```

The libraries the image holds come from a stage of the pinned base that
installs nothing, so they are the base digest's, whatever the build
stage's tools pulled in.

`images/closure.sh` asks the loader for the libraries each binary needs,
copies each with its symbolic links and the loader into the image tree,
and writes `/etc/ld.so.cache` with `ldconfig`. libmxl's own tree is
left out of that walk and copied as it is. Every library the walk copies
must belong to a Debian package: the script fails on one that does not,
and on one the loader does not resolve. It copies each package's
copyright file and prints the packages as a CycloneDX fragment for the
SBOM.

`/etc/nsswitch.conf` names `files` before `dns` for host names, so the
names a container's `/etc/hosts` holds, `localhost` and the host name
among them, win over DNS by the image's own configuration rather than
glibc's built-in default.

`images/build.sh TARGET DOMAIN_RUNTIME` builds a target for the arch of
the Docker daemon over the domain runtime tree `domain-runtime/build.sh`
exports. It writes the in-image BOM, `/opt/mfdk/share/mfdk/bom.json`:
`bom/bom.yaml` with `arch`, `mfdkVersion`, the `domainRuntime` key and
`libmxlSha256`, the sha256 of the domain runtime's libmxl.
The runtime image carries the label
`org.qvest-digital.mfdk.domain-runtime` with that key. It and the
witness image run as user and group 65532 unless the container names
others; an image built on the runtime inherits that, one on the
accelerator flavour has the user of its base.
Every checkout built on one Docker daemon shares the cache mounts for
the crates and for `/target`. Each build locks them, so a second one
waits, and touches its sources first: cargo judges a local crate fresh
by its files' times, which `COPY` keeps from the context, so a checkout
older than the cached output would reuse it. `images/cache_test.sh`
checks both in CI's `builder` job.

## SBOM and notices

Each image holds its SBOM at `/opt/mfdk/share/mfdk/sbom.cdx.json`, a
CycloneDX 1.6 JSON document, whose media type is
`application/vnd.cyclonedx+json`. Its `metadata.component` names the
image, `mfdk-runtime` (the runtime and the flavour) or `mfdk-witness`,
at the workspace's version. It lists:

| source | components | in |
|---|---|---|
| `images/closure.sh` | the Debian release as the operating system, and each Debian package the image copies, with its source package and version in the `aquasecurity:trivy:Src*` properties, as Debian names packages in its advisories by their source | runtime |
| the domain runtime | libmxl and libmxl-monitoring at the BOM's tags and commits, and each vcpkg port libmxl is built with, at its version and licence | runtime, flavour |
| `images/crates.sh` | the crates both in the list cargo-auditable embeds in each Rust binary's `.dep-v0` section and in `cargo tree` for the build that made it, without build-time crates and the workspace's own | all |
| the toolchain | `rust-std` at the Rust version, linked statically into every Rust binary | all |
| the toolchain | `musl` at the version the Rust toolchain's musl targets are built from, linked statically into the witness | witness |

The flavour's SBOM leaves out the base's packages, which belong to the
base. The Rust artifacts are built with cargo-auditable. Its list holds
the resolve's optional dependencies whether the build enables them or
not, so `crates.sh` keeps only the crates `cargo tree` also lists, and
fails on a binary without the `.dep-v0` section and on a crate of the
tree the list lacks.

`images/crates.sh` also writes `/usr/share/doc/mfdk/THIRD-PARTY-NOTICES`:
each crate's name, version and licence, and the licence texts its
published source holds. A crate that publishes none takes the texts in
`images/licenses/<crate>-<version>/`, from its repository at its tag; a
crate with neither fails the build. For a binary that links `mfdk-nmos`,
the LICENSE and NOTICE of the AMWA models it embeds follow.
`images/crates_test.sh` tests it in the build.

## CVE gate

`images/cve_gate.sh SBOM...` runs trivy on each SBOM and fails on a HIGH
or CRITICAL vulnerability that has a fixed version. It also fails where
trivy scans none of the SBOM's Debian and crate components, or fewer
than it lists.

`.trivyignore.yaml` accepts a finding with an entry of an `id`, a
`statement` and an `expired_at` in `YYYY-MM-DD`. The gate fails on an
entry where one is missing or empty, and on one whose `expired_at` is
today or earlier (UTC), so an acceptance says why and ends.

The `images` CI job runs it on the runtime, the witness and the flavour
on each arch, with trivy v0.77.0 by sha256. The vcpkg ports, the
toolchain components and libmxl carry generic or GitHub purls, which
trivy has no advisories for.

## Self-check

`<binary> --mfdk-selfcheck`, Rust or C, runs these steps in order in
the binary's image and exits 0, or 78 with `<step>: <why>`. A step is
named by the word `/status` or the descriptor uses for what it checks.

| step | passes when |
|---|---|
| `cpuBaseline` | the CPU has every feature of the BOM's baseline |
| `domainRuntime` | libmxl and libmxl-monitoring load, and libmxl's sha256 and the key of its domain runtime are the in-image BOM's |
| `mfdkVersion` | the binary's MFDK version is the in-image BOM's |
| `lock` | `/opt/mfdk/share/mfdk/lock.json`, or `MFDK_LOCK`, is the lock of the descriptor the binary builds |
| `capabilities` | the binary's permitted file capabilities hold CAP_SYS_NICE and CAP_IPC_LOCK where `rt.mode` is `capabilities`, and no other one in any mode |
| `resolver` | `localhost` resolves |
| `livez` | the ops listener, on a free loopback port, answers `/livez` with 200 |

`mfdk-witness --mfdk-selfcheck` runs `resolver` and `livez`.

## Accelerator flavour

The `flavour` target puts libmxl, `libmfdk.so`, `mfdk-preflight`, the
in-image BOM and its SBOM on a base the caller names with the build argument
`FLAVOUR_BASE`, such as one that carries an accelerator's user-space
runtime. The binaries then load that base's loader, glibc and
libstdc++, so the base needs at least what libmxl needs: `GLIBC_2.34`
and `GLIBCXX_3.4.32`. The build fails where `FLAVOUR_BASE` names no
digest, and where the base's loader cannot start a program that needs
libmxl and `libmfdk.so` with `LD_BIND_NOW=1`, which binds every symbol
of every library at start. The caller tags the result with a
suffix of its choice. A function image on it is
`FROM` the flavour with one binary, as on `mfdk-runtime`.

## Builder

`mfdk-builder` builds and blesses a function for both
`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` on a host of
either arch. It holds:

- Rust 1.100.1 with both targets, rustfmt and clippy, cargo-auditable,
  and the nightly the RealtimeSanitizer job uses, with `rust-src`;
- clang and lld 21, through `<triple>-clang`, which cargo, the cc crate
  and the CMake toolchain files `/opt/mfdk/cmake/<triple>.cmake` use;
- the other arch's glibc and libstdc++ from Debian's multiarch packages;
- per triple a sysroot, `/opt/mfdk/sysroot/<triple>`, with that arch's
  domain runtime under `opt/mxl` and the C libraries, headers,
  pkg-config and CMake files under `opt/mfdk`;
- qemu-user, CMake, pkg-config, git, setcap, valgrind, kind, kubectl and
  Helm;
- `mfdk`, the CLI, built from the commit the image is built from, which
  pins the functions `mfdk new` scaffolds at that commit; `images/build.sh`
  builds the builder only from a clean tree.
- [`mfdk-render`](chart.md#rendering-a-chart),
  [`mfdk-image-golden`](release.md#golden-replay) and
  [`mfdk-compare`](release.md#change-from-the-previous-release), built
  from the same commit, and that commit's library chart at
  `/opt/mfdk/share/mfdk-chart` for `mfdk-render`'s `--library`.

Its Debian packages come from the Debian snapshot archive at one date,
and kind, kubectl and Helm are release binaries by version and sha256,
so a rebuild holds the same tools.

```text
/opt/mxl                      -> the native sysroot's opt/mxl
/opt/mfdk/sysroot/emulated    -> the other arch's sysroot
QEMU_LD_PREFIX=/opt/mfdk/sysroot/emulated
```

qemu-user looks under `QEMU_LD_PREFIX` before the root, so the other
arch's binary loads that arch's libmxl and the multiarch glibc.
`mfdk bless --arch all` runs it through binfmt_misc, which a container
registers only with the privilege to.

The builder's build fails when the domain runtime of an arch it builds
for holds no `lib/libmxl.so.1`.

`images/build.sh builder-host DOMAIN_RUNTIME` builds the builder for the
host's arch alone, over the domain runtime `domain-runtime/build.sh
runtime` exports for that arch. It holds that arch's sysroot only, so
it builds and blesses for that arch, and a build for the other arch
fails at its linker, `<triple>-clang`, which says why; `mfdk bless
--arch all` there refuses before it compiles.
[Start a function](../guides/install.md#5-start-a-function) builds it at
a commit without a release and scaffolds a function in it, and
[Your first function](../guides/first-function.md#5-build-its-image)
builds that function's image on it with `docker build`, Docker's own
builder: the `docker` driver, which the `scaffold` CI job names as
`docker buildx build --builder default`.

## Image smoke

The `images` CI job runs on each arch. It tests `images/closure.sh`,
builds the runtime and witness images, the accelerator flavour on a
plain OS image as a stand-in base, and the function images on the
runtime image and, but for `smoke-count`, on the flavour, checks that
the flavour's build fails on a base named by tag and on one too old for
libmxl, and runs
`images/smoke.sh`, which starts each with `--mfdk-selfcheck`,
checks that the runtime image starts no shell and that it holds no
file outside the paths listed above.

| function image | binary |
|---|---|
| `smoke-timecode` | the Rust timecode example |
| `smoke-count` | the Rust hard-rt count example, permitting CAP_SYS_NICE and CAP_IPC_LOCK |
| `smoke-c` | the C timecode generator on `libmfdk.so` |
| `mfdk-demo` | a function `mfdk new` scaffolds, built by its own `Dockerfile`; the `scaffold` job builds and starts it |

The `builder` and `scaffold` CI jobs run where the images, the domain
runtime, the crates, the alerts, the dashboards, the chart, the timecode
example, the schemas, the skills, the BOM, the toolchain or CI changed,
both on each arch. `builder` checks first that `images/build.sh` refuses the
builder from a tree with a change, then builds the builder and runs
`images/builder_test.sh` in it: a check that its `mfdk` names the
commit, `mfdk new --arch all` on the checkout, which blesses the
scaffold's rows for both triples, `mfdk check` on that scaffold, which
builds both triples, `mfdk bless --dry-run --arch all` on
the timecode example, whose other-arch rows run under qemu-user, and
the C timecode generator built for both triples, whose descriptors
must be the same bytes. `scaffold` builds the `builder-host` builder,
scaffolds a function with its `mfdk`, pinned by git at the commit,
builds the scaffold's `Dockerfile` in that builder on the runtime image
of the commit, and runs `images/smoke.sh` on it.

These jobs publish no image; a [release](#release) does.

## Release

A tag `vX.Y.Z`, or `vX.Y.Z-rc.N` for a candidate, which release-please
creates when its release pull request merges, starts
`.github/workflows/release.yml`. It publishes to GitHub's container
registry, at the version that `Cargo.toml` holds at the tag, `X.Y.Z`
below:

| artifact | reference |
|---|---|
| runtime image | `ghcr.io/qvest-digital/mfdk-runtime:X.Y.Z` |
| witness image | `ghcr.io/qvest-digital/mfdk-witness:X.Y.Z` |
| builder image | `ghcr.io/qvest-digital/mfdk-builder:X.Y.Z` |
| library chart | `oci://ghcr.io/qvest-digital/charts/mfdk-chart`, version `X.Y.Z` |
| release BOM | `mfdk-bom-X.Y.Z.json` and its Sigstore bundle, assets of the GitHub release |

```mermaid
flowchart LR
  tag["tag vX.Y.Z"] --> cells["each arch and set, natively:<br/>build with SBOM and provenance,<br/>push by digest, smoke,<br/>CVE gate, sign"]
  cells --> index["one index per image<br/>over amd64 and arm64, signed"]
  index --> chart["mfdk-chart X.Y.Z<br/>pushed, pulled back, signed"]
  chart --> bom["release BOM<br/>signed, attached"]
```

No accelerator flavour is published: a function builds its own from the
`flavour` target on a base it chooses ([Accelerator
flavour](#accelerator-flavour)). Each arch's cell builds its images
with a BuildKit SBOM and provenance attestation and pushes them by
digest. It then starts the timecode example and the C timecode
generator built on the pushed runtime and the pushed witness through
`images/smoke.sh`, and checks that the pushed builder's `mfdk` names
the tag's commit. The cell runs the [CVE gate](#cve-gate) on the
runtime's and the witness's own SBOMs and signs each pushed digest. The
builder is not gated: it is a build tool image, never deployed into a
function's pod. A release creates indexes only once every cell passed.
The builder's version and commit tags name the same index.
The [function preset](new.md#dependency-updates) groups the builder
and runtime defaults in the Dockerfile with both builder defaults in
CI. Overrides still take precedence. Update or remove them when moving
to a release.

Every signature of a tag run is keyless, from the job's GitHub OIDC
token, with the identity `https://github.com/qvest-digital/MFDK/.github/workflows/release.yml@refs/tags/vX.Y.Z`
and the issuer `https://token.actions.githubusercontent.com`:

```sh
cosign verify ghcr.io/qvest-digital/mfdk-runtime:X.Y.Z \
  --certificate-identity https://github.com/qvest-digital/MFDK/.github/workflows/release.yml@refs/tags/vX.Y.Z \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

A function chart generated by the release depends on the library chart
at `X.Y.Z`, and its witness pods run `mfdk-witness:X.Y.Z`; the workflow
renders the timecode fixture at 2 + W to check that before it pushes
the chart. The release BOM is `bom/bom.yaml` with `mfdkVersion`, each
arch's domain runtime key and libmxl sha256 under `domainRuntime`, each
image's reference, index digest and per-arch digests under `images`,
and the chart's reference and digest under `chart`. A tag of another
version than `Cargo.toml` holds publishes nothing, nor does a tag on a
commit `main` does not hold, or a version with an image or chart tag
already in the registry, so a re-run never moves a published version.

The `ci` workflow calls the release workflow with `push: false` where a
change touches the workflow, the images, the domain runtime, the library
chart or the release-please manifest, which every release pull request
changes, and `ci-summary` needs it. That dry run runs the same jobs
against a registry inside each job, which ends with the job, signs and
verifies with a key pair made in the job and nothing in the public
transparency log, names the digests each index would hold, and keeps
the release BOM as a workflow artifact. It does not require the commit
to be on `main`, and runs `images/unpublished.sh`, the check that a
version is unpublished, against its own registry: it must refuse the
chart tag just pushed there and pass one never pushed. Nothing is
published from `main` or from a pull request.

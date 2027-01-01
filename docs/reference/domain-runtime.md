# Domain runtime and BOM

The domain runtime is libmxl built from one source revision, once per arch.
Every process on an MXL domain loads libmxl from the same domain runtime,
so processes of different MFDK builds on one domain run the same libmxl.

`bom/bom.yaml`, the bill of materials, pins that revision, the CPU
baseline per arch and the content pins. `schemas/bom.schema.json`
describes the file and refuses unknown keys.

| key | value |
|---|---|
| `libmxl.repository` | the public MXL repository |
| `libmxl.tag` | a release tag; libmxl reports this version |
| `libmxl.commit` | the commit the tag resolves to, the source digest |
| `baselines.amd64` | the amd64 CPU baseline: `x86-64` or `x86-64-v2` to `x86-64-v4` |
| `baselines.arm64` | the arm64 CPU baseline: `armv8-a` or `armv9-a`, or either with a minor version, such as `armv8.5-a` |
| `contentPins.<crate>` | a crate whose code decides a function's output bits: its `version`, crates.io `checksum` and `license`; `Cargo.lock` holds exactly these, which CI checks. `libm` is the one pinned, see [C ABI](c-abi.md#floating-point) |

Each baseline is passed to libmxl's build as `MXL_TARGET_ARCH`. They are
x86-64-v3 and armv8.5-a, the defaults libmxl's build picks itself.
libmxl is built unchanged with its own CMake preset and vcpkg manifest,
without its tests, tools, utilities, documentation or fabrics library.

```mermaid
flowchart LR
  bom[bom/bom.yaml] --> build[domain-runtime/build.sh]
  build --> source["source stage:<br>fetch the tag,<br>check its commit"]
  source --> runtime["runtime target:<br>/opt/mxl lib, include,<br>licences, key"]
  source --> bindings["bindings target:<br>bindings.rs"]
  bindings --> sys[crates/mxl-sys]
  runtime -. "dlopen at run time" .-> sys
```

## Building

`domain-runtime/build.sh TARGET DEST` builds a target of
`domain-runtime/Dockerfile` with the BOM's pins for the arch of the Docker
daemon, natively, and exports it to `DEST`. It needs Docker with buildx,
yq 4 and the network, which the first build uses to fetch libmxl's source
and its vcpkg ports; further arguments go to `docker buildx build`. A
process loads libmxl from `/opt/mxl`: [Run what needs
libmxl](../guides/install.md#4-run-what-needs-libmxl) runs the tests
against `DEST/opt/mxl` in a container.

- `runtime` exports the domain runtime under `DEST/opt/mxl`: `lib/` with
  `libmxl.so*`, stripped of its symbol table, `include/mxl/`, pkg-config and CMake files, the licences of
  libmxl and of the vcpkg ports it was built with under `share/licenses/`,
  the key in `share/mfdk/domain-runtime-key`, and libmxl with its vcpkg
  ports as a CycloneDX fragment in `share/mfdk/sbom.cdx.json`, which the
  key does not cover.
  `lib/` also holds
  [libmxl-monitoring](#libmxl-monitoring), whose licence and SBOM entry
  are beside libmxl's.
- `bindings` exports `bindings.rs` and `monitoring_bindings.rs` for
  `crates/mxl-sys/src/`.

## Key

The key names one build of the domain runtime for one arch:

```
dr-<first 8 hex of the libmxl commit>-<first 12 hex of a sha256>
```

The sha256 is taken over the `sha256sum` lines of the regular files named
`libmxl.so*` in `lib/`, sorted by name, after stripping; symbolic links do
not count.
`domain-runtime/key.sh` computes it. Two builds with different keys are
different libmxl binaries, even from one commit.

## mxl-sys

`mxl-sys` holds bindings to every public header of the pinned libmxl and
the pin itself, `LIBMXL_TAG` and `LIBMXL_COMMIT`. The headers are taken
from the source tree, which has no `version.h`, so the bindings have no
version macros. The crate neither builds nor links libmxl and builds on a
host without it. `Libmxl::new` opens a libmxl shared library with `dlopen`
and fails if the library lacks any function the headers declare.

## libmxl-monitoring

[libmxl-monitoring](https://github.com/marquies/libmxl-monitoring) counts
what a process reads from and writes to its MXL flows, and judges the
counts for the NMOS BCP-008 status monitors. The BOM pins its release
under `libmxlMonitoring`. The runtime, flavour and builder images carry it.
An engine that serves IS-12 judges its
[status monitors](../concepts/nmos.md#status-monitors) with it and does
not start without it; no other engine loads it.

- The build compiles its core against the pinned libmxl, for the same CPU
  baseline, and runs its own tests on the arch it builds for. A cached
  build skips them while the pins and the build files are unchanged.
- The core is one shared library, `lib/libmxl-monitoring.so.<version>`,
  without the project's Prometheus, HTTP and OTLP exporters. It loads the
  libmxl beside it.
- The domain runtime key does not cover it.
- `mxl_sys::monitoring` binds the functions that record, snapshot and
  judge. `LibmxlMonitoring::open` loads the library and fails if it is
  missing, lacks one of those functions, or writes a snapshot of another
  version or size. The library has no version call, so a release that
  changes only an enum value or a struct the caller fills is not noticed;
  the version in the file name is what tells releases apart.

## CI

The `repository` job checks that the BOM matches its schema and that
`libmxl.tag` still resolves to `libmxl.commit`, and the same for
`libmxlMonitoring`. The runtime build checks
the tag as well, but a restored or cached build skips that check.

The `domain-runtime` job runs on amd64 and arm64:

1. tests `key.sh`;
2. restores the `runtime` target's output from the Actions cache, or builds
   it where there is no entry. The entry's name holds the arch and the git
   hashes of `domain-runtime/` and `bom/bom.yaml`, so a change to either
   builds anew. A newer Debian package the build would install does not;
3. fails unless the key in the tree is the one `key.sh` gives for its
   libmxl, and prints it;
4. uploads the tree as the artifact
   `domain-runtime-<arch>`, from which the golden job loads libmxl
   ([Golden rows](../concepts/goldens.md)), and as the tarball
   `domain-runtime-tar-<arch>`, which keeps its symbolic links.

A release builds the runtime from source and reads no cache entry of it.

The `load-test` job runs on both after it:

1. restores or builds the `bindings` target in the same way and fails if
   either bindings file differs;
2. unpacks the tarball;
3. sets the runner kernel's TAI offset to 37 ([Time](time.md));
4. runs the tests of `mxl-sys`, `mfdk-time`, `mfdk-mxl`, `mfdk-rt` and
   `mfdk-runtime`, the ignored ones included, in a Debian trixie
   container, the distribution libmxl was built on, with
   `MFDK_DOMAIN_RUNTIME` naming the runtime. `mxl-sys`'s ignored test
   loads libmxl, checks that it reports the BOM's tag and commit, and
   creates and destroys an instance.

## Moving the pin

1. Set `libmxl.tag` and `libmxl.commit` in `bom/bom.yaml`.
2. Run `domain-runtime/build.sh bindings <dir>` and copy
   `<dir>/bindings.rs` to `crates/mxl-sys/src/`.
3. Run `domain-runtime/build.sh runtime <dir>` and regenerate
   `crates/mfdk-time/tests/libmxl-table.txt` against `<dir>/opt/mxl`, as
   [Time](time.md#the-harness-copy) describes.
4. Push; CI builds the runtime on both arches and runs the load test
   against it.

For `libmxlMonitoring`, set its tag and commit and copy
`<dir>/monitoring_bindings.rs` likewise. Renovate opens the pull request
for a new release with both set; its bindings check fails until the file
is copied. If the release changes the snapshot, `SNAPSHOT_VERSION` in
`crates/mxl-sys/src/monitoring.rs` changes with it.

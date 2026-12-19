# Images

The MFDK builds three images per arch, linux/amd64 and linux/arm64, each
natively on a host of that arch from `images/Dockerfile`. Both are
`FROM scratch`: they hold no shell, package manager or CA bundle.
The builder is not.

| image | content |
|---|---|
| `mfdk-runtime` | the dynamic loader at its arch's path and the shared libraries `libmfdk.so`, libmxl and `mfdk-preflight` load, from Debian trixie; libmxl, stripped, and its licences from the domain runtime under `/opt/mxl`; `libmfdk.so.<major>` and `mfdk-preflight`; `/etc/ld.so.cache`; `/etc/nsswitch.conf`; the in-image BOM; licences and an SBOM fragment |
| `mfdk-witness` | `/mfdk-witness`, static against musl at the arch's generic baseline, its licence and musl's |
| `mfdk-builder` | Debian trixie with the tools that build a function for both arches: [Builder](#builder) |

A function image is `FROM mfdk-runtime` with one binary. A Rust
function links the runtime crates statically and loads libmxl from
`/opt/mxl/lib/libmxl.so.1`; a C function links `libmfdk.so.<major>`,
which sits in the loader's directory for the arch. The image's entrypoint runs the binary
through the CPU baseline check:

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
copyright file and prints the packages as a CycloneDX fragment, which
the image holds at `/opt/mfdk/share/mfdk/closure.cdx.json`.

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
`org.qvest-digital.mfdk.domain-runtime` with that key.

## Self-check

`<binary> --mfdk-selfcheck`, Rust or C, runs these steps in order in
the binary's image and exits 0, or 78 with `<step>: <why>`. A step is
named by the word `/status` or the descriptor uses for what it checks.

| step | passes when |
|---|---|
| `cpuBaseline` | the CPU has every feature of the BOM's baseline |
| `domainRuntime` | libmxl loads, and its sha256 and the key of its domain runtime are the in-image BOM's |
| `mfdkVersion` | the binary's MFDK version is the in-image BOM's |
| `lock` | `/opt/mfdk/share/mfdk/lock.json`, or `MFDK_LOCK`, is the lock of the descriptor the binary builds |
| `capabilities` | the binary's permitted file capabilities are CAP_SYS_NICE and CAP_IPC_LOCK where `rt.mode` is `capabilities`, and none otherwise |
| `resolver` | `localhost` and the host name resolve |
| `livez` | the ops listener, on a free loopback port, answers `/livez` with 200 |

`mfdk-witness --mfdk-selfcheck` runs `resolver` and `livez`.

## Accelerator flavour

The `flavour` target puts libmxl, `libmfdk.so`, `mfdk-preflight` and the
in-image BOM on a base the caller names with the build argument
`FLAVOUR_BASE`, such as one that carries an accelerator's user-space
runtime. The binaries then load that base's loader, glibc and
libstdc++, so the base needs at least what libmxl needs: `GLIBC_2.34`
and `GLIBCXX_3.4.32`. The build fails where `FLAVOUR_BASE` names no
digest, and where the base's loader cannot start a program that needs
libmxl and `libmfdk.so` with every symbol bound. The caller tags the result with a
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
- qemu-user, CMake, pkg-config, git, valgrind, kind, kubectl and Helm.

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

## Image smoke

The `images` CI job runs on each arch. It tests `images/closure.sh`,
builds the runtime and witness images, the accelerator flavour on a
plain OS image as a stand-in base, and the function images on both the
runtime image and the flavour, checks that the flavour's build fails on
a base named by tag and on one too old for libmxl, and runs
`images/smoke.sh`, which starts each with `--mfdk-selfcheck`,
checks that the runtime image starts no shell and that it holds no
file outside the paths listed above.

| function image | binary |
|---|---|
| `smoke-timecode` | the Rust timecode example |
| `smoke-count` | the Rust hard-rt count example, permitting CAP_SYS_NICE and CAP_IPC_LOCK |
| `smoke-c` | the C timecode generator on `libmfdk.so` |

The `builder` CI job, which runs where the images, the domain runtime,
the crates, the timecode example, the schemas, the BOM, the toolchain
or CI changed, builds
the builder on each arch and runs
`images/builder_test.sh` in it: `mfdk bless --dry-run --arch all` on
the timecode example, whose other-arch rows run under qemu-user, and
the C timecode generator built for both triples, whose descriptors
must be the same bytes.

The images are built and checked, not published.

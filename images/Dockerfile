# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

# The MFDK images, built for the arch of the build host from the
# repository. build.sh passes the domain runtime and the in-image BOM as
# the named contexts `domain-runtime` and `meta`. Targets:
#   runtime         FROM scratch: the loader and the shared library closure,
#                   libmxl, libmfdk.so and mfdk-preflight, the loader cache,
#                   nsswitch.conf, the BOM, licences and an SBOM fragment
#   witness         FROM scratch: the static mfdk-witness, its licence and
#                   musl's
#   smoke-timecode  the timecode example, a Rust function, on runtime
#   smoke-count     the hard-rt count example on runtime, its binary
#                   permitting CAP_SYS_NICE and CAP_IPC_LOCK
#   smoke-c         the C timecode generator on runtime's libmfdk.so
#   flavour         the accelerator flavour: runtime's own files on the
#                   base FLAVOUR_BASE names; SMOKE_BASE=flavour puts the
#                   smoke targets on it
#   builder         Rust and clang for both linux-gnu triples, a sysroot
#                   per triple and qemu-user for the other arch; with
#                   TRIPLES the host's alone, the sysroot of the host
#                   triple only

# The base of the accelerator flavour, which the caller supplies by
# digest, and the base of the smoke targets: runtime or flavour.
ARG FLAVOUR_BASE=scratch
ARG SMOKE_BASE=runtime

FROM rust:1.100.1-trixie@sha256:a3425cc9e3be1e8aca3742fa9d3e149779c8c53f444da067f6747d5d0d6af882 AS build

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake jq libcap2-bin musl-tools pkg-config \
 && rm -rf /var/lib/apt/lists/*

# cargo-auditable puts each Rust artifact's crate list into a section of
# the binary.
RUN --mount=type=cache,id=mfdk-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    cargo +1.100.1 install --locked cargo-auditable@0.7.8

# The image's toolchain is the one rust-toolchain.toml names; naming it
# keeps rustup from fetching that file's further components.
ENV RUSTUP_TOOLCHAIN=1.100.1 \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    CARGO_TARGET_DIR=/target

WORKDIR /src
COPY . .

# cargo judges a local crate fresh by its files' times, and COPY keeps
# the context's, so a tree older than the output in the shared /target
# cache would reuse that output: every build into the cache touches the
# sources first. The cache mounts are locked, so builds run one at a time:
# one that waited only for cargo's lock on /target would find output newer
# than its touch and take another checkout's binary, and cargo's lock on
# the registry lies outside that mount.
# The witness is static against musl. setcap runs last on the examples, as
# rewriting a file drops its capabilities. The soft-rt timecode example
# takes them too, as a scaffold's Dockerfile sets them in every mode.
RUN --mount=type=cache,id=mfdk-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=mfdk-target,target=/target,sharing=locked \
    find . -type f -exec touch {} + \
 && triple="$(uname -m)-linux-gnu" \
 && musl="$(uname -m)-unknown-linux-musl" \
 && major=$(sed -n 's/^#define MFDK_ABI_MAJOR //p' crates/mfdk-c/include/mfdk.h) \
 && rustup target add "$musl" \
 && cargo auditable build --release --locked -p mfdk-c -p mfdk-libm -p mfdk-c-harness --lib \
 && cargo auditable build --release --locked -p mfdk-rt --bin mfdk-preflight \
 && cargo auditable build --release --locked -p mfdk-example-timecode -p mfdk-example-count --bin mfdk-example-timecode --bin mfdk-example-count \
 && cargo auditable build --release --locked -p mfdk-witness --target "$musl" \
 && for f in /target/release/mfdk-example-timecode /target/release/mfdk-example-count; do \
      readelf -S "$f" | grep -q '\.dep-v0' || { echo "$f carries no crate list" >&2; exit 1; }; \
    done \
 && images/crates_test.sh "$(uname -m)-unknown-linux-gnu" \
 && mkdir -p /out/sbom /out/runtime/usr/share/doc/mfdk /out/witness/usr/share/doc/mfdk \
 && images/crates.sh "$(uname -m)-unknown-linux-gnu" /out/runtime/usr/share/doc/mfdk/THIRD-PARTY-NOTICES \
      /target/release/libmfdk_c.so:mfdk-c,mfdk-libm,mfdk-c-harness \
      /target/release/mfdk-preflight:mfdk-rt > /out/sbom/runtime-crates.cdx.json \
 && images/crates.sh "$musl" /out/witness/usr/share/doc/mfdk/THIRD-PARTY-NOTICES \
      "/target/$musl/release/mfdk-witness:mfdk-witness" > /out/sbom/witness-crates.cdx.json \
 && crates/mfdk-c/install.sh /target/release /opt/mfdk-c \
 && cmake -S crates/mfdk-c/tests/c -B /tmp/c -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_PREFIX_PATH=/opt/mfdk-c -DCMAKE_SKIP_RPATH=ON \
 && cmake --build /tmp/c --target run_tcgen \
 && install -D -m 0755 /target/release/libmfdk_c.so "/out/runtime/usr/lib/$triple/libmfdk.so.$major" \
 && install -D -m 0755 /target/release/mfdk-preflight /out/runtime/usr/bin/mfdk-preflight \
 && install -D -m 0644 LICENSE /out/runtime/usr/share/doc/mfdk/LICENSE \
 && install -m 0644 /opt/mfdk-c/share/doc/mfdk/libm-LICENSE.txt /out/runtime/usr/share/doc/mfdk/ \
 && install -D -m 0755 "/target/$musl/release/mfdk-witness" /out/witness/mfdk-witness \
 && install -D -m 0644 LICENSE /out/witness/usr/share/doc/mfdk/LICENSE \
 && install -D -m 0644 /usr/share/doc/musl/copyright /out/witness/usr/share/doc/musl/copyright \
 && install -D -m 0755 /target/release/mfdk-example-timecode /out/timecode/usr/bin/timecode \
 && install -D -m 0755 /target/release/mfdk-example-count /out/count/usr/bin/count \
 && install -D -m 0755 -s /tmp/c/run_tcgen /out/c/usr/bin/tcgen \
 && setcap cap_ipc_lock,cap_sys_nice=p /out/count/usr/bin/count \
 && setcap cap_ipc_lock,cap_sys_nice=p /out/timecode/usr/bin/timecode


# The base without the build stage's packages, so the libraries
# closure.sh copies are those of the pinned digest.
FROM rust:1.100.1-trixie@sha256:a3425cc9e3be1e8aca3742fa9d3e149779c8c53f444da067f6747d5d0d6af882 AS assemble

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
COPY images/closure.sh /usr/local/bin/closure
COPY --from=build /out/runtime/ /out/runtime/
COPY --from=domain-runtime lib/ /opt/mxl/lib/
COPY --from=domain-runtime share/licenses/ /out/runtime/opt/mxl/share/licenses/
COPY --from=domain-runtime share/mfdk/domain-runtime-key /out/runtime/opt/mxl/share/mfdk/
COPY --from=meta bom.json /tmp/bom.json

# libmxl goes in as it is; closure adds what it, libmfdk.so and the
# preflight load from Debian. nsswitch.conf sets the order of name
# sources in the image rather than leaving it to glibc's default.
# install sets the BOM's mode, as COPY --chmod also applies to the
# directories it creates.
RUN root=/out/runtime \
 && install -D -m 0644 /tmp/bom.json "$root/opt/mfdk/share/mfdk/bom.json" \
 && mkdir -p "$root/opt/mxl/lib" \
 && cp -P /opt/mxl/lib/libmxl.so.1* /opt/mxl/lib/libmxl-monitoring.so.* "$root/opt/mxl/lib/" \
 && mkdir -p "$root/etc" \
 && printf '%s\n' 'passwd: files' 'group: files' 'hosts: files dns' > "$root/etc/nsswitch.conf" \
 && closure -x /opt/mxl "$root" "$root"/usr/lib/*/libmfdk.so.* \
      /opt/mxl/lib/libmxl.so.1 /opt/mxl/lib/libmxl-monitoring.so.* "$root/usr/bin/mfdk-preflight" \
      > /out/closure.cdx.json


# The images' SBOMs, each naming its image at the workspace's version:
# the Debian libraries closure.sh copied (runtime), the domain runtime's
# fragment (runtime and flavour), the crates the image's binaries list,
# and the Rust standard library they link statically, at the toolchain's
# version. The witness also links musl statically, at the version the
# toolchain's musl targets are built from, which RUST_MUSL records with
# that toolchain's version, so the build fails once the toolchain moves.
FROM build AS sbom
ARG RUST_MUSL="1.100.1 1.2.5"
COPY --from=assemble /out/closure.cdx.json /sbom/closure.cdx.json
COPY --from=domain-runtime share/mfdk/sbom.cdx.json /sbom/domain-runtime.cdx.json
RUN set -- $RUST_MUSL \
 && rust=$(rustc --version | cut -d ' ' -f 2) \
 && if [ "$rust" != "$1" ]; then echo "RUST_MUSL records the musl of Rust $1, not $rust" >&2; exit 1; fi \
 && version=$(cargo metadata --offline --no-deps --format-version 1 \
      | jq -r '.packages[] | select(.name == "mfdk-c") | .version') \
 && lib() { jq -n --arg n "$1" --arg v "$2" \
      '{components: [{type: "library", name: $n, version: $v, purl: "pkg:generic/\($n)@\($v)"}]}'; } \
 && lib rust-std "$rust" > /sbom/std.cdx.json \
 && lib musl "$2" > /sbom/musl.cdx.json \
 && merge() { name=$1; shift; jq -s --arg n "$name" --arg v "$version" '{bomFormat: "CycloneDX", \
      specVersion: "1.6", metadata: {component: {type: "container", name: $n, version: $v}}, \
      components: (map(.components) | add)}' "$@"; } \
 && merge mfdk-runtime /sbom/closure.cdx.json /sbom/domain-runtime.cdx.json \
      /out/sbom/runtime-crates.cdx.json /sbom/std.cdx.json > /sbom/runtime.cdx.json \
 && merge mfdk-runtime /sbom/domain-runtime.cdx.json /out/sbom/runtime-crates.cdx.json \
      /sbom/std.cdx.json > /sbom/flavour.cdx.json \
 && merge mfdk-witness /out/sbom/witness-crates.cdx.json /sbom/std.cdx.json /sbom/musl.cdx.json \
      > /sbom/witness.cdx.json


FROM scratch AS runtime
ARG DOMAIN_RUNTIME
LABEL org.qvest-digital.mfdk.domain-runtime="${DOMAIN_RUNTIME}"
COPY --from=assemble /out/runtime/ /
COPY --from=sbom /sbom/runtime.cdx.json /opt/mfdk/share/mfdk/sbom.cdx.json
# The user the chart runs engines as by default.
USER 65532:65532


FROM scratch AS witness
COPY --from=build /out/witness/ /
COPY --from=sbom /sbom/witness.cdx.json /opt/mfdk/share/mfdk/sbom.cdx.json
USER 65532:65532
ENTRYPOINT ["/mfdk-witness"]


# A program that needs libmxl and libmfdk.so, which the flavour runs on
# its base, and fails where LD_BIND_NOW is not set. FLAVOUR_BASE must
# name a digest.
FROM assemble AS flavour-check
ARG FLAVOUR_BASE
RUN case $FLAVOUR_BASE in \
      *@sha256:*) ;; \
      *) echo "FLAVOUR_BASE \"$FLAVOUR_BASE\" names no digest" >&2; exit 1 ;; \
    esac \
 && printf '#include <stdlib.h>\nint main(void) { return getenv("LD_BIND_NOW") == NULL; }\n' \
    | cc -x c - -x none -o /flavour-check -Wl,--no-as-needed -Wl,-rpath,/opt/mxl/lib \
      /opt/mxl/lib/libmxl.so.1 /opt/mxl/lib/libmxl-monitoring.so.* /out/runtime/usr/lib/*/libmfdk.so.*


# The accelerator flavour: libmxl, libmfdk.so, mfdk-preflight and the
# in-image BOM on FLAVOUR_BASE, whose loader and libraries they load.
# The closure fragment stays out, as the base's libraries are its own.
# The build fails where the base's loader cannot start flavour-check
# with every symbol bound.
FROM ${FLAVOUR_BASE} AS flavour
ARG DOMAIN_RUNTIME
LABEL org.qvest-digital.mfdk.domain-runtime="${DOMAIN_RUNTIME}"
COPY --from=assemble /out/runtime/opt/mxl/ /opt/mxl/
COPY --from=assemble /out/runtime/opt/mfdk/share/mfdk/bom.json /opt/mfdk/share/mfdk/bom.json
COPY --from=build /out/runtime/usr/ /usr/
COPY --from=sbom /sbom/flavour.cdx.json /opt/mfdk/share/mfdk/sbom.cdx.json
RUN ["ldconfig"]
# LD_BIND_NOW makes the loader bind every symbol of every library at
# start, not only of the program. A build argument is in RUN's
# environment and not in the image's.
ARG LD_BIND_NOW=1
RUN --mount=type=bind,from=flavour-check,source=/flavour-check,target=/flavour-check \
    ["/flavour-check"]


FROM ${SMOKE_BASE} AS smoke-timecode
COPY --from=build /out/timecode/ /
COPY --chmod=0644 examples/timecode/mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/timecode"]


FROM ${SMOKE_BASE} AS smoke-count
COPY --from=build /out/count/ /
COPY --chmod=0644 examples/count/mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/count"]


FROM ${SMOKE_BASE} AS smoke-c
COPY --from=build /out/c/ /
COPY --chmod=0644 examples/timecode/mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/tcgen"]


# The builder's tools. Debian's packages come from the snapshot archive
# at one date, so a rebuild installs the same ones. trixie's own clang
# is 19, trixie-backports carries 21. The other arch's glibc and
# libstdc++ come from Debian's multiarch packages, and clang reaches both
# triples through a wrapper each, which cargo, the cc crate and the
# CMake toolchain files use. kind, kubectl and Helm are release binaries
# by version and checksum; Helm's are those the chart job pins.
FROM rust:1.100.1-trixie@sha256:a3425cc9e3be1e8aca3742fa9d3e149779c8c53f444da067f6747d5d0d6af882 AS builder-tools

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

ARG DEBIAN_SNAPSHOT=20261219T000000Z
RUN case $(uname -m) in x86_64) other=arm64 ;; aarch64) other=amd64 ;; esac \
 && dpkg --add-architecture "$other" \
 && rm -f /etc/apt/sources.list.d/* \
 && for archive in debian debian-security; do \
      case $archive in \
        debian) suites='trixie trixie-updates trixie-backports' ;; \
        debian-security) suites=trixie-security ;; \
      esac; \
      printf '%s\n' 'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/$archive/$DEBIAN_SNAPSHOT" \
        "Suites: $suites" 'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' ''; \
    done > /etc/apt/sources.list.d/snapshot.sources \
 && apt-get -o Acquire::Check-Valid-Until=false update \
 && apt-get install -y --no-install-recommends -t trixie-backports clang-21 lld-21 llvm-21 \
 && apt-get install -y --no-install-recommends cmake git libcap2-bin pkg-config qemu-user-static \
      valgrind "libc6-dev:$other" "libstdc++-14-dev:$other" \
 && rm -rf /var/lib/apt/lists/*

RUN case $(uname -m) in \
      x86_64) arch=amd64 \
        helm=9adafecab4d406853bba163a70e9f104f47dbbf65ce24b7653bae7e36150bcb6 \
        kind=aee6151561422756b764a4ae28e7f44cda5af5a9eead3cc9985112b1de8d8e0d \
        kubectl=1926169e7cc6b4db41157ea544fb523ef2bf610602d2685839e5628fea9c6cdd ;; \
      aarch64) arch=arm64 \
        helm=78803142087a0069fa4b50d3f32a84d3ef25c14d1ee8a40fbccf86a6216d2f36 \
        kind=20022bee6cfcd5086cb7234d218e3454e6090022f2a8f55d1fa7fcf42c3867a2 \
        kubectl=221b7e17e75568a6b65f8c73e8c2db5392784c0083328b83e9c80e603817eee0 ;; \
    esac \
 && fetch() { curl -fsSL -o "$2" "$1" && echo "$3  $2" | sha256sum -c -; } \
 && fetch "https://get.helm.sh/helm-v4.2.2-linux-$arch.tar.gz" /tmp/helm.tgz "$helm" \
 && tar -xzf /tmp/helm.tgz -C /usr/local/bin --strip-components 1 "linux-$arch/helm" \
 && rm /tmp/helm.tgz \
 && fetch "https://github.com/kubernetes-sigs/kind/releases/download/v0.33.0/kind-linux-$arch" \
      /usr/local/bin/kind "$kind" \
 && fetch "https://dl.k8s.io/release/v1.38.0/bin/linux/$arch/kubectl" /usr/local/bin/kubectl "$kubectl" \
 && chmod 0755 /usr/local/bin/kind /usr/local/bin/kubectl

# The toolchain rust-toolchain.toml names, both linux-gnu targets,
# cargo-auditable, and the nightly the RealtimeSanitizer job pins.
RUN rustup toolchain install 1.100.1 --profile minimal --component rustfmt,clippy \
      --target x86_64-unknown-linux-gnu,aarch64-unknown-linux-gnu \
 && rustup toolchain install nightly-2026-12-16 --profile minimal --component rust-src \
 && cargo +1.100.1 install --locked cargo-auditable@0.7.8 \
 && rm -rf /usr/local/cargo/registry \
 && for arch in x86_64 aarch64; do \
      printf '#!/bin/sh\nexec clang-21 --target=%s-linux-gnu -fuse-ld=lld "$@"\n' "$arch" \
        > "/usr/local/bin/$arch-unknown-linux-gnu-clang"; \
      chmod 0755 "/usr/local/bin/$arch-unknown-linux-gnu-clang"; \
    done

ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-unknown-linux-gnu-clang \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-unknown-linux-gnu-clang \
    CC_x86_64_unknown_linux_gnu=x86_64-unknown-linux-gnu-clang \
    CC_aarch64_unknown_linux_gnu=aarch64-unknown-linux-gnu-clang \
    AR_x86_64_unknown_linux_gnu=llvm-ar-21 \
    AR_aarch64_unknown_linux_gnu=llvm-ar-21


# The C libraries per triple, under the prefix opt/mfdk of its sysroot,
# a CMake toolchain file per triple, and the mfdk CLI, which pins the
# functions it scaffolds at MFDK_SOURCE_REV, the commit built.
FROM builder-tools AS builder-c

ARG MFDK_SOURCE_REV
ARG TRIPLES="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu"
WORKDIR /src
COPY . .
# The sources are touched and the caches locked as in the build stage.
RUN --mount=type=cache,id=mfdk-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=mfdk-builder-target,target=/target,sharing=locked \
    find . -type f -exec touch {} + \
 && test -n "$MFDK_SOURCE_REV" \
 && MFDK_SOURCE_REV=$MFDK_SOURCE_REV CARGO_TARGET_DIR=/target \
      cargo +1.100.1 build --release --locked -p mfdk-cli --bin mfdk \
        -p mfdk-golden --bin mfdk-image-golden -p mfdk-chart --bin mfdk-render --bin mfdk-compare \
 && install -D -m 0755 /target/release/mfdk /out/bin/mfdk \
 && install -D -m 0755 /target/release/mfdk-render /out/bin/mfdk-render \
 && install -D -m 0755 /target/release/mfdk-compare /out/bin/mfdk-compare \
 && install -D -m 0755 /target/release/mfdk-image-golden /out/bin/mfdk-image-golden \
 && mkdir -p /out/share \
 && cp -r chart/mfdk-chart /out/share/mfdk-chart \
 && chmod -R a+rX /out/share/mfdk-chart
RUN --mount=type=cache,id=mfdk-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=mfdk-builder-target,target=/target,sharing=locked \
    find . -type f -exec touch {} + \
 && for t in $TRIPLES; do \
      CARGO_TARGET_DIR=/target cargo +1.100.1 build --release --locked --target "$t" \
        -p mfdk-c -p mfdk-libm -p mfdk-c-harness --lib; \
      crates/mfdk-c/install.sh "/target/$t/release" "/out/sysroot/$t/opt/mfdk"; \
      arch=${t%%-*}; \
      mkdir -p /out/cmake; \
      printf '%s\n' 'set(CMAKE_SYSTEM_NAME Linux)' "set(CMAKE_SYSTEM_PROCESSOR $arch)" \
        'set(CMAKE_C_COMPILER clang-21)' "set(CMAKE_C_COMPILER_TARGET $arch-linux-gnu)" \
        'set(CMAKE_CXX_COMPILER clang++-21)' "set(CMAKE_CXX_COMPILER_TARGET $arch-linux-gnu)" \
        'set(CMAKE_LINKER_TYPE LLD)' \
        "list(APPEND CMAKE_PREFIX_PATH /opt/mfdk/sysroot/$t/opt/mfdk)" \
        > "/out/cmake/$t.cmake"; \
    done


# The builder. Each triple's sysroot holds that arch's domain runtime
# under opt/mxl and the C libraries under opt/mfdk; /opt/mxl is the
# native one, and QEMU_LD_PREFIX names the other arch's sysroot, which
# qemu-user looks in before the root. A triple of TRIPLES whose domain
# runtime holds no libmxl fails the build. With the host's triple alone,
# the builder holds no sysroot for the other arch, and that arch's
# linker refuses with why.
FROM builder-tools AS builder

ARG TRIPLES="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu"
COPY --from=domain-runtime-x86_64 / /opt/mfdk/sysroot/x86_64-unknown-linux-gnu/opt/mxl/
COPY --from=domain-runtime-aarch64 / /opt/mfdk/sysroot/aarch64-unknown-linux-gnu/opt/mxl/
COPY --from=builder-c /out/ /opt/mfdk/
RUN host=$(uname -m) \
 && case $host in x86_64) other=aarch64 ;; aarch64) other=x86_64 ;; esac \
 && for t in $TRIPLES; do \
      [ -e "/opt/mfdk/sysroot/$t/opt/mxl/lib/libmxl.so.1" ] \
        || { echo "mfdk-builder: the domain runtime for $t holds no lib/libmxl.so.1" >&2; exit 1; }; \
    done \
 && ln -s "/opt/mfdk/sysroot/$host-unknown-linux-gnu/opt/mxl" /opt/mxl \
 && ln -s /opt/mfdk/bin/mfdk /usr/local/bin/mfdk \
 && ln -s /opt/mfdk/bin/mfdk-render /usr/local/bin/mfdk-render \
 && ln -s /opt/mfdk/bin/mfdk-compare /usr/local/bin/mfdk-compare \
 && ln -s /opt/mfdk/bin/mfdk-image-golden /usr/local/bin/mfdk-image-golden \
 && if [ "$TRIPLES" != "$host-unknown-linux-gnu" ]; then \
      ln -s "$other-unknown-linux-gnu" /opt/mfdk/sysroot/emulated; \
    else \
      rm -r "/opt/mfdk/sysroot/$other-unknown-linux-gnu" \
   && printf '#!/bin/sh\necho "mfdk-builder: this builder holds the %s domain runtime only; a build for %s needs the builder of images/build.sh builder" >&2\nexit 1\n' \
        "$host" "$other" > "/usr/local/bin/$other-unknown-linux-gnu-clang"; \
    fi
ENV QEMU_LD_PREFIX=/opt/mfdk/sysroot/emulated

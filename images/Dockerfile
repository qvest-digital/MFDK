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

FROM rust:1.100.1-trixie@sha256:197e079cca950a0a98a9f397bc58ba4a2f5880904437a92cd43c02bf42245401 AS build

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake libcap2-bin musl-tools pkg-config \
 && rm -rf /var/lib/apt/lists/*

# The image's toolchain is the one rust-toolchain.toml names; naming it
# keeps rustup from fetching that file's further components.
ENV RUSTUP_TOOLCHAIN=1.100.1 \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    CARGO_TARGET_DIR=/target

WORKDIR /src
COPY . .

# The witness is static against musl. setcap runs last on the count
# example, as rewriting a file drops its capabilities.
RUN --mount=type=cache,id=mfdk-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=mfdk-target,target=/target \
    triple="$(uname -m)-linux-gnu" \
 && musl="$(uname -m)-unknown-linux-musl" \
 && major=$(sed -n 's/^#define MFDK_ABI_MAJOR //p' crates/mfdk-c/include/mfdk.h) \
 && rustup target add "$musl" \
 && cargo build --release --locked -p mfdk-c -p mfdk-libm -p mfdk-c-harness --lib \
 && cargo build --release --locked -p mfdk-rt --bin mfdk-preflight \
 && cargo build --release --locked -p mfdk-example-timecode -p mfdk-example-count --bins \
 && cargo build --release --locked -p mfdk-witness --target "$musl" \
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
 && setcap cap_ipc_lock,cap_sys_nice=p /out/count/usr/bin/count


# The base without the build stage's packages, so the libraries
# closure.sh copies are those of the pinned digest.
FROM rust:1.100.1-trixie@sha256:197e079cca950a0a98a9f397bc58ba4a2f5880904437a92cd43c02bf42245401 AS assemble

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
COPY images/closure.sh /usr/local/bin/closure
COPY --from=build /out/runtime/ /out/runtime/
COPY --from=domain-runtime lib/ /opt/mxl/lib/
COPY --from=domain-runtime share/licenses/ /out/runtime/opt/mxl/share/licenses/
COPY --from=domain-runtime share/mfdk/domain-runtime-key /out/runtime/opt/mxl/share/mfdk/
COPY --from=meta bom.json /out/runtime/opt/mfdk/share/mfdk/bom.json

# libmxl goes in as it is; closure adds what it, libmfdk.so and the
# preflight load from Debian. nsswitch.conf sets the order of name
# sources in the image rather than leaving it to glibc's default.
RUN root=/out/runtime \
 && mkdir -p "$root/opt/mxl/lib" \
 && cp -P /opt/mxl/lib/libmxl.so.1* "$root/opt/mxl/lib/" \
 && mkdir -p "$root/etc" \
 && printf '%s\n' 'passwd: files' 'group: files' 'hosts: files dns' > "$root/etc/nsswitch.conf" \
 && closure -x /opt/mxl "$root" "$root"/usr/lib/*/libmfdk.so.* \
      /opt/mxl/lib/libmxl.so.1 "$root/usr/bin/mfdk-preflight" \
      > /tmp/closure.cdx.json \
 && mv /tmp/closure.cdx.json "$root/opt/mfdk/share/mfdk/closure.cdx.json"


FROM scratch AS runtime
ARG DOMAIN_RUNTIME
LABEL org.qvest-digital.mfdk.domain-runtime="${DOMAIN_RUNTIME}"
COPY --from=assemble /out/runtime/ /


FROM scratch AS witness
COPY --from=build /out/witness/ /
ENTRYPOINT ["/mfdk-witness"]


FROM runtime AS smoke-timecode
COPY --from=build /out/timecode/ /
COPY examples/timecode/mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/timecode"]


FROM runtime AS smoke-count
COPY --from=build /out/count/ /
COPY examples/count/mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/count"]


FROM runtime AS smoke-c
COPY --from=build /out/c/ /
COPY examples/timecode/mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/tcgen"]

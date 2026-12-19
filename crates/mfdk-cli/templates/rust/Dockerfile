# The function's image: built in the MFDK builder at the pinned commit
# for the target platform, on the MFDK runtime image of that commit.
# BUILDER and RUNTIME name other images of the same commit.
ARG BUILDER=ghcr.io/qvest-digital/mfdk-builder:{{rev}}
ARG RUNTIME=ghcr.io/qvest-digital/mfdk-runtime:{{rev}}

FROM --platform=$BUILDPLATFORM ${BUILDER} AS build
ARG TARGETARCH
WORKDIR /src
COPY . .
# cargo-auditable puts the crate list into the binary, as in the MFDK's
# own images; setcap runs last, as rewriting a file drops its
# capabilities.
RUN case $TARGETARCH in \
      amd64) triple=x86_64-unknown-linux-gnu ;; \
      arm64) triple=aarch64-unknown-linux-gnu ;; \
      *) echo "no MFDK platform for $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && cargo auditable build --release --locked --target "$triple" \
 && install -D -m 0755 "target/$triple/release/{{name}}" /out/usr/bin/{{name}} \
 && setcap cap_ipc_lock,cap_sys_nice=p /out/usr/bin/{{name}}

FROM ${RUNTIME}
COPY --from=build /out/ /
COPY mfdk.lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/usr/bin/mfdk-preflight", "/usr/bin/{{name}}"]

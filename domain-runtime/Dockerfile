# syntax=docker/dockerfile:1

# The domain runtime: libmxl built unchanged from the revision bom/bom.yaml
# pins, for the arch of the build host, at that arch's baseline. build.sh
# reads the BOM and passes the build arguments. Targets:
#   runtime   libmxl under /opt/mxl, with headers, licences and its key
#   bindings  mxl-sys's bindings.rs, from libmxl's public headers

FROM debian:trixie-20261123@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2 AS source

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/*

ARG LIBMXL_REPOSITORY
ARG LIBMXL_TAG
ARG LIBMXL_COMMIT

# Fetching the tag and comparing its commit checks both pins at once. The
# checkout keeps .git, so libmxl reports the commit in its full version.
RUN : "${LIBMXL_REPOSITORY:?}" "${LIBMXL_TAG:?}" "${LIBMXL_COMMIT:?}" \
 && git init -q /src \
 && git -C /src fetch -q --depth 1 "$LIBMXL_REPOSITORY" "refs/tags/$LIBMXL_TAG" \
 && got=$(git -C /src rev-parse 'FETCH_HEAD^{commit}') \
 && if [ "$got" != "$LIBMXL_COMMIT" ]; then \
      echo "$LIBMXL_TAG is $got, the BOM pins $LIBMXL_COMMIT" >&2; exit 1; \
    fi \
 && git -C /src checkout -q FETCH_HEAD


FROM source AS bindings-gen

RUN apt-get update \
 && apt-get install -y --no-install-recommends bindgen clang rustfmt \
 && rm -rf /var/lib/apt/lists/*

ARG LIBMXL_TAG
ARG LIBMXL_COMMIT
COPY bindings.sh /usr/local/bin/mxl-sys-bindings
RUN mxl-sys-bindings /src "$LIBMXL_TAG" "$LIBMXL_COMMIT" > /bindings.rs


FROM scratch AS bindings
COPY --from=bindings-gen /bindings.rs /


FROM source AS build

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      autoconf automake bison build-essential clang cmake curl flex libtool \
      linux-libc-dev lld nasm ninja-build pkg-config python3 tar unzip zip \
 && rm -rf /var/lib/apt/lists/*

# libmxl's CMake presets take the vcpkg toolchain from ~/vcpkg. The clone
# keeps the history vcpkg reads libmxl's builtin-baseline from. vcpkg
# uses the CMake and Ninja installed above on both arches. The commit is
# vcpkg's 2026.10.16 release.
ARG VCPKG_COMMIT=9eec002df1cd109f8f104cd966a763daf9751489
ENV VCPKG_FORCE_SYSTEM_BINARIES=1
RUN git clone -q --filter=tree:0 https://github.com/microsoft/vcpkg.git /root/vcpkg \
 && git -C /root/vcpkg checkout -q "$VCPKG_COMMIT" \
 && /root/vcpkg/bootstrap-vcpkg.sh -disableMetrics

ARG MXL_TARGET_ARCH
WORKDIR /src
RUN : "${MXL_TARGET_ARCH:?}" \
 && cmake --preset Linux-Clang-Release \
      -DBUILD_DOCS=OFF -DBUILD_TESTS=OFF -DBUILD_TOOLS=OFF -DBUILD_UTILS=OFF \
      -DMXL_TARGET_ARCH="$MXL_TARGET_ARCH" \
      -DCMAKE_INSTALL_PREFIX=/opt/mxl -DCMAKE_INSTALL_LIBDIR=lib \
 && if ! grep -qF -- "-march=$MXL_TARGET_ARCH" build/Linux-Clang-Release/compile_commands.json; then \
      echo "libmxl does not compile with -march=$MXL_TARGET_ARCH" >&2; exit 1; \
    fi \
 && cmake --build build/Linux-Clang-Release \
 && DESTDIR=/out cmake --install build/Linux-Clang-Release

# Licences of libmxl and of every vcpkg port it was built with, but the
# vcpkg-* build helpers.
RUN licences=/out/opt/mxl/share/licenses \
 && install -Dm0644 LICENSE.txt "$licences/mxl/LICENSE.txt" \
 && cp -r LICENSES "$licences/mxl/" \
 && for f in build/Linux-Clang-Release/vcpkg_installed/*-linux/share/*/copyright; do \
      port=$(basename "$(dirname "$f")"); \
      case $port in vcpkg-*) continue ;; esac; \
      install -Dm0644 "$f" "$licences/$port/copyright"; \
    done

ARG LIBMXL_REPOSITORY
ARG LIBMXL_TAG
ARG LIBMXL_COMMIT
COPY key.sh /usr/local/bin/domain-runtime-key
COPY sbom.py /usr/local/bin/domain-runtime-sbom
# libmxl and its vcpkg ports as a CycloneDX fragment for the images'
# SBOM; the key does not cover it.
RUN mkdir -p /out/opt/mxl/share/mfdk \
 && python3 /usr/local/bin/domain-runtime-sbom build/Linux-Clang-Release/vcpkg_installed \
      "$LIBMXL_REPOSITORY" "$LIBMXL_TAG" "$LIBMXL_COMMIT" > /out/opt/mxl/share/mfdk/sbom.cdx.json
# Stripped of its symbol table first, so the key names the shipped bytes.
RUN find /out/opt/mxl/lib -maxdepth 1 -type f -name 'libmxl.so*' -exec strip --strip-unneeded {} + \
 && mkdir -p /out/opt/mxl/share/mfdk \
 && domain-runtime-key "$LIBMXL_COMMIT" /out/opt/mxl/lib > /out/opt/mxl/share/mfdk/domain-runtime-key


FROM scratch AS runtime
COPY --from=build /out/ /

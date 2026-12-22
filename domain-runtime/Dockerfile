# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

# The domain runtime: libmxl built unchanged from the revision bom/bom.yaml
# pins, for the arch of the build host, at that arch's baseline. build.sh
# reads the BOM and passes the build arguments. Targets:
#   runtime   libmxl under /opt/mxl, with headers, licences and its key,
#             and libmxl-monitoring beside it
#   bindings  mxl-sys's bindings.rs and monitoring_bindings.rs, from the
#             public headers of the two

FROM debian:trixie-20261123@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2 AS source

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/*

ARG LIBMXL_REPOSITORY
ARG LIBMXL_TAG
ARG LIBMXL_COMMIT

COPY fetch.sh /usr/local/bin/fetch-release
RUN fetch-release "$LIBMXL_REPOSITORY" "$LIBMXL_TAG" "$LIBMXL_COMMIT" /src


FROM source AS monitoring-source
ARG LIBMXL_MONITORING_REPOSITORY
ARG LIBMXL_MONITORING_TAG
ARG LIBMXL_MONITORING_COMMIT
RUN fetch-release "$LIBMXL_MONITORING_REPOSITORY" "$LIBMXL_MONITORING_TAG" \
      "$LIBMXL_MONITORING_COMMIT" /monitoring


FROM source AS bindings-gen

RUN apt-get update \
 && apt-get install -y --no-install-recommends bindgen clang rustfmt \
 && rm -rf /var/lib/apt/lists/*

ARG LIBMXL_TAG
ARG LIBMXL_COMMIT
COPY bindings.sh /usr/local/bin/mxl-sys-bindings
RUN mxl-sys-bindings /src "$LIBMXL_TAG" "$LIBMXL_COMMIT" > /bindings.rs

ARG LIBMXL_MONITORING_TAG
ARG LIBMXL_MONITORING_COMMIT
COPY --from=monitoring-source /monitoring /monitoring
COPY monitoring_bindings.sh /usr/local/bin/monitoring-bindings
RUN monitoring-bindings /src /monitoring "$LIBMXL_MONITORING_TAG" "$LIBMXL_MONITORING_COMMIT" \
      > /monitoring_bindings.rs


FROM scratch AS bindings
COPY --from=bindings-gen /bindings.rs /monitoring_bindings.rs /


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

# libmxl-monitoring's core against that libmxl, with the JSON parser and
# the test framework of its vcpkg ports. Its build makes static
# libraries, and its own tests run on them here, so once per pin and
# arch. The core then goes into a shared library that exports the C API
# alone, binds every symbol when loaded and finds libmxl beside itself.
# The library has no version call, so its name carries the tag.
ARG LIBMXL_MONITORING_TAG
COPY --from=monitoring-source /monitoring /monitoring
RUN --mount=type=tmpfs,target=/dev/shm \
    ports=$(echo /src/build/Linux-Clang-Release/vcpkg_installed/*-linux) \
 && name="libmxl-monitoring.so.${LIBMXL_MONITORING_TAG#v}" \
 && cmake -S /monitoring -B /monitoring/build -G Ninja -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ \
      -DCMAKE_C_FLAGS="-march=$MXL_TARGET_ARCH" -DCMAKE_CXX_FLAGS="-march=$MXL_TARGET_ARCH" \
      -DCMAKE_PREFIX_PATH="/out/opt/mxl;$ports" -DMXL_MONITORING_BUILD_EXAMPLES=OFF \
 && cmake --build /monitoring/build \
 && LD_LIBRARY_PATH=/out/opt/mxl/lib /monitoring/build/tests/mxl-monitoring-tests \
 && echo '{ global: mxlMonitoring*; local: *; };' > /monitoring/exports \
 && clang++ -shared -fuse-ld=lld -s -o "/out/opt/mxl/lib/$name" -Wl,-soname,"$name" \
      -Wl,-z,defs -Wl,-z,now -Wl,-rpath,'$ORIGIN' -Wl,--version-script,/monitoring/exports \
      -Wl,--whole-archive /monitoring/build/libmxl-monitoring.a -Wl,--no-whole-archive \
      /out/opt/mxl/lib/libmxl.so.1 \
 && install -Dm0644 /monitoring/LICENSE /out/opt/mxl/share/licenses/libmxl-monitoring/LICENSE

ARG LIBMXL_REPOSITORY
ARG LIBMXL_TAG
ARG LIBMXL_COMMIT
ARG LIBMXL_MONITORING_REPOSITORY
ARG LIBMXL_MONITORING_COMMIT
COPY key.sh /usr/local/bin/domain-runtime-key
COPY sbom.py /usr/local/bin/domain-runtime-sbom
# libmxl, libmxl-monitoring and the vcpkg ports as a CycloneDX fragment
# for the images' SBOM; the key does not cover it.
RUN mkdir -p /out/opt/mxl/share/mfdk \
 && python3 /usr/local/bin/domain-runtime-sbom build/Linux-Clang-Release/vcpkg_installed \
      "$LIBMXL_REPOSITORY" "$LIBMXL_TAG" "$LIBMXL_COMMIT" Apache-2.0 \
      "$LIBMXL_MONITORING_REPOSITORY" "$LIBMXL_MONITORING_TAG" "$LIBMXL_MONITORING_COMMIT" \
      Apache-2.0 > /out/opt/mxl/share/mfdk/sbom.cdx.json
# Stripped of its symbol table first, so the key names the shipped bytes.
RUN find /out/opt/mxl/lib -maxdepth 1 -type f -name 'libmxl.so*' -exec strip --strip-unneeded {} + \
 && mkdir -p /out/opt/mxl/share/mfdk \
 && domain-runtime-key "$LIBMXL_COMMIT" /out/opt/mxl/lib > /out/opt/mxl/share/mfdk/domain-runtime-key


FROM scratch AS runtime
COPY --from=build /out/ /

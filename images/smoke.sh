#!/bin/sh
# The image smoke: starts each image with --mfdk-selfcheck on this host,
# without a network, each of which must exit 0, and checks that RUNTIME starts no shell,
# holds no file beyond its listed paths and has an nsswitch.conf whose
# hosts line is "files dns".
# usage: smoke.sh RUNTIME IMAGE...
set -eu

if [ $# -lt 2 ]; then
    echo "usage: $0 RUNTIME IMAGE..." >&2
    exit 2
fi
runtime=$1
shift

for image in "$@"; do
    echo "$image --mfdk-selfcheck"
    docker run --rm --network none "$image" --mfdk-selfcheck
done

if docker run --rm --entrypoint /bin/sh "$runtime" -c true 2> /dev/null; then
    echo "$runtime starts a shell" >&2
    exit 1
fi
id=$(docker create "$runtime" /none)
files=$(docker export "$id" | tar -t)
hosts=$(docker export "$id" | tar -xO etc/nsswitch.conf | grep '^hosts:' || true)
docker rm "$id" > /dev/null
for f in $files; do
    case $f in
        # Directories, and what Docker adds to every container.
        */ | .dockerenv | dev/* | etc/hostname | etc/hosts | etc/resolv.conf | etc/mtab) ;;
        etc/ld.so.cache | etc/nsswitch.conf | lib | lib64) ;;
        opt/mfdk/share/mfdk/bom.json | opt/mfdk/share/mfdk/sbom.cdx.json) ;;
        opt/mxl/lib/libmxl.so.1* | opt/mxl/lib/libmxl-monitoring.so.* | opt/mxl/share/licenses/* | opt/mxl/share/mfdk/domain-runtime-key) ;;
        usr/bin/mfdk-preflight | usr/lib/*.so* | usr/lib64/ld-linux-*.so.* | usr/share/doc/*) ;;
        *)
            echo "$runtime holds $f" >&2
            exit 1
            ;;
    esac
done
if [ "$hosts" != "hosts: files dns" ]; then
    echo "$runtime: nsswitch.conf says \"$hosts\", not \"hosts: files dns\"" >&2
    exit 1
fi
echo "smoke: ok"

#!/bin/sh
# Whether a version is unpublished: exits 0 when every REPOSITORY:TAG
# under REGISTRY answers 404, and 1 when one exists or answers anything
# else, which cannot tell. REGISTRY is a host and a path prefix, such as
# ghcr.io/qvest-digital, with http:// for a plain-HTTP one. A registry
# that asks for a token gets one for pulling, authenticated with
# REGISTRY_USER and REGISTRY_TOKEN where REGISTRY_TOKEN is set. Needs
# curl and jq.
# usage: unpublished.sh REGISTRY TAG REPOSITORY...
set -eu

if [ $# -lt 3 ]; then
    echo "usage: $0 REGISTRY TAG REPOSITORY..." >&2
    exit 2
fi
registry=$1 tag=$2
shift 2
case $registry in
    http://*) scheme=http registry=${registry#http://} ;;
    *) scheme=https ;;
esac
host=${registry%%/*}
prefix=${registry#"$host"}
prefix=${prefix#/}
accept='application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json'
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

status=0
for repository in "$@"; do
    name=${prefix:+$prefix/}$repository
    url=$scheme://$host/v2/$name/manifests/$tag
    : > "$tmp/auth"
    code=$(curl -s -o /dev/null -D "$tmp/headers" -w '%{http_code}' -H "Accept: $accept" "$url" || true)
    if [ "$code" = 401 ]; then
        challenge=$(tr -d '\r' < "$tmp/headers" | sed -n 's/^[Ww][Ww][Ww]-[Aa]uthenticate: Bearer //p')
        realm=$(echo "$challenge" | sed -n 's/.*realm="\([^"]*\)".*/\1/p')
        service=$(echo "$challenge" | sed -n 's/.*service="\([^"]*\)".*/\1/p')
        # The credentials go to curl on stdin, never on its command line.
        if [ -n "${REGISTRY_TOKEN:-}" ]; then
            printf 'user = "%s:%s"\n' "${REGISTRY_USER:-token}" "$REGISTRY_TOKEN" > "$tmp/auth"
        fi
        if ! token=$(curl -fsS -K - -G --data-urlencode "service=$service" \
            --data-urlencode "scope=repository:$name:pull" "$realm" < "$tmp/auth" |
            jq -er '.token // .access_token'); then
            echo "$name:$tag: no pull token from $realm, so it cannot be told" >&2
            status=1
            continue
        fi
        printf 'header = "Authorization: Bearer %s"\n' "$token" > "$tmp/auth"
        code=$(curl -s -o /dev/null -w '%{http_code}' -K - -H "Accept: $accept" "$url" < "$tmp/auth" || true)
    fi
    if [ "$code" != 404 ]; then
        echo "$name:$tag answers $code, not 404: it is published or cannot be told" >&2
        status=1
    else
        echo "$name:$tag is unpublished"
    fi
done
exit "$status"

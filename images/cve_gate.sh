#!/bin/sh
# The CVE gate: fails where trivy finds a HIGH or CRITICAL vulnerability
# that has a fixed version in one of the SBOMs, but for those the ignore
# file accepts. It also fails where trivy scans none of an SBOM's Debian
# and crate components or fewer of them than it lists, as trivy passes
# packages it cannot read. Every entry of the ignore file needs an id, a
# statement and an expired_at in YYYY-MM-DD after today (UTC), so an
# acceptance says why and ends; an expired entry fails the gate. TRIVY
# names trivy, IGNORE the ignore file; trivy reads its other settings
# from TRIVY_* variables.
# usage: cve_gate.sh SBOM...
set -eu

if [ $# -lt 1 ]; then
    echo "usage: $0 SBOM..." >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
ignore=${IGNORE:-$(dirname "$here")/.trivyignore.yaml}
trivy=${TRIVY:-trivy}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

yq -o json '.vulnerabilities // []' "$ignore" |
    jq -r --arg today "$(date -u +%F)" '.[]
        | select((.id // "") == "" or (.statement // "") == ""
            or ((.expired_at // "") | test("^[0-9]{4}-[0-9]{2}-[0-9]{2}$") | not)
            or .expired_at <= $today)
        | "\(.id // "an entry"): needs a statement and an expired_at after \($today)"' \
    > "$tmp/entries"
if [ -s "$tmp/entries" ]; then
    sed "s|^|$ignore: |" "$tmp/entries" >&2
    exit 1
fi

failed=0
for sbom in "$@"; do
    "$trivy" sbom --quiet --format json --list-all-pkgs --severity HIGH,CRITICAL \
        --ignore-unfixed --ignorefile "$ignore" --output "$tmp/report.json" "$sbom"
    want=$(jq '[.components[]? | select((.purl // "") | test("^pkg:(deb|cargo)/"))] | length' "$sbom")
    got=$(jq '[.Results[]?.Packages[]?] | length' "$tmp/report.json")
    if [ "$want" = 0 ] || [ "$got" != "$want" ]; then
        echo "$sbom: trivy scanned $got of $want Debian and crate packages" >&2
        failed=1
        continue
    fi
    jq -r '.Results[]?.Vulnerabilities[]?
        | "\(.PkgName) \(.InstalledVersion): \(.VulnerabilityID) \(.Severity), fixed in \(.FixedVersion)"' \
        "$tmp/report.json" | sed "s|^|$sbom: |" > "$tmp/found"
    if [ -s "$tmp/found" ]; then
        cat "$tmp/found" >&2
        failed=1
    else
        echo "$sbom: $got packages, no fixable HIGH or CRITICAL"
    fi
done
exit "$failed"

#!/bin/sh
# Tests images/cve_gate.sh: SBOMs with a fixable HIGH or CRITICAL fail,
# a clean one and one whose finding has no fix pass, an SBOM trivy scans
# nothing or only part of fails, an unexpired acceptance passes, and an
# expired, empty or incomplete entry fails. Needs trivy and its
# database.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
gate=$here/cve_gate.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

bom() { printf '{"bomFormat":"CycloneDX","specVersion":"1.6","components":[%s]}\n' "$1" > "$2"; }
src() { printf '{"name":"aquasecurity:trivy:%s","value":"%s"}' "$1" "$2"; }
os='{"type":"operating-system","name":"debian","version":"13.8"}'
libc6="{\"type\":\"library\",\"name\":\"libc6\",\"version\":\"2.36-1\",
\"purl\":\"pkg:deb/debian/libc6@2.36-1?arch=amd64&distro=debian-13.8\",
\"properties\":[$(src SrcName glibc),$(src SrcVersion 2.36),$(src SrcRelease 1)]}"
crate() { printf '{"type":"library","name":"%s","version":"%s","purl":"pkg:cargo/%s@%s"}' "$1" "$2" "$1" "$2"; }
bom "$os,$libc6" "$tmp/deb.json"
bom "$libc6" "$tmp/deb-no-os.json"
bom "$(crate smallvec 1.6.0)" "$tmp/crate.json"
bom "$(crate smallvec 1.6.1)" "$tmp/clean.json"
# failure is abandoned; its CRITICAL advisories have no fixed version.
bom "$(crate failure 0.1.8)" "$tmp/unfixed.json"
bom '' "$tmp/empty.json"

echo 'vulnerabilities: []' > "$tmp/none.yaml"
gate() { IGNORE=${IGNORE:-$tmp/none.yaml} "$gate" "$@" > "$tmp/out" 2>&1; }
says() { grep -qF -- "$1" "$tmp/out" || fail "the gate did not say \"$1\": $(cat "$tmp/out")"; }
# An ignore file accepting every fixable finding of deb.json and
# crate.json, its entries' lines after the id given as arguments.
accept() {
    {
        echo 'vulnerabilities:'
        for sbom in "$tmp/deb.json" "$tmp/crate.json"; do
            "${TRIVY:-trivy}" sbom --quiet --severity HIGH,CRITICAL --ignore-unfixed \
                --format json "$sbom"
        done | jq -r '.Results[]?.Vulnerabilities[]?.VulnerabilityID' | sort -u |
            while read -r id; do
                printf '  - id: %s\n' "$id"
                for line in "$@"; do printf '    %s\n' "$line"; done
            done
    } > "$tmp/accept.yaml"
}
later=$(date -u -d '+30 days' +%F)

gate "$tmp/clean.json" || fail "a clean SBOM failed: $(cat "$tmp/out")"
gate "$tmp/unfixed.json" || fail "a finding without a fix failed: $(cat "$tmp/out")"
! gate "$tmp/deb.json" || fail "a fixable HIGH in a Debian package passed"
says 'libc6 2.36-1'
! gate "$tmp/crate.json" || fail "a fixable CRITICAL in a crate passed"
says 'CVE-2021-25900'
! gate "$tmp/empty.json" || fail "an SBOM without packages passed"
says 'scanned 0 of 0'
! gate "$tmp/deb-no-os.json" || fail "an SBOM trivy scans none of passed"
says 'scanned 0 of 1'

accept 'statement: test' "expired_at: $later"
IGNORE=$tmp/accept.yaml gate "$tmp/deb.json" "$tmp/crate.json" ||
    fail "unexpired acceptances did not pass: $(cat "$tmp/out")"
for entry in \
    "statement: test|expired_at: $(date -u -d '-1 day' +%F)" \
    "statement: test|expired_at: $(date -u +%F)" \
    "expired_at: $later" \
    "statement:|expired_at: $later" \
    "statement: \"\"|expired_at: $later" \
    "statement: test" \
    "statement: test|expired_at:" \
    "statement: test|expired_at: soon"; do
    IFS='|'
    # shellcheck disable=SC2086
    accept $entry
    unset IFS
    ! IGNORE=$tmp/accept.yaml gate "$tmp/clean.json" || fail "the entry \"$entry\" passed"
    says "needs a statement and an expired_at after"
done
echo "cve_gate.sh: ok"

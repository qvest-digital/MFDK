#!/usr/bin/env bash
# Runs the helm-unittest suites of every fixture chart, then renders each
# fixture in every mode under modes/ and validates the objects with
# kubeconform. Needs helm with the unittest plugin, kubeconform, go and
# curl. KUBERNETES_VERSION, KUBERNETES_SCHEMA_REF, CRDS_CATALOG_REF and
# MXL_K8S_REF pin the schemas.
set -euo pipefail

: "${KUBERNETES_VERSION:?}" "${KUBERNETES_SCHEMA_REF:?}" "${CRDS_CATALOG_REF:?}" "${MXL_K8S_REF:?}"
tests=$(cd "$(dirname "$0")" && pwd)
chart=$(dirname "$tests")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

schemas=$work/schemas
mkdir -p "$schemas"
curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 "https://raw.githubusercontent.com/qvest-digital/mxl-k8s/$MXL_K8S_REF/config/crd/mxl.qvest-digital.com_mxlflowredundancysets.yaml" |
	(cd "$tests" && go run ./crd2schema "$schemas")

for fixture in "$chart"/fixtures/*/; do
	name=$(basename "$fixture")
	cp -r "$fixture" "$work/$name"
	helm package "$chart/mfdk-chart" -d "$work/$name/charts" >/dev/null
	cp -r "$tests/unit/$name" "$work/$name/tests"
	cp -r "$tests/modes" "$work/$name/tests/modes"
	helm unittest --strict "$work/$name"

	for mode in "$tests/modes/$name"/*.yaml; do
		echo "kubeconform $name $(basename "$mode" .yaml)"
		# A bare true is a bool in YAML and a bare 2024 an integer: the names of
		# the release and its namespace have to be quoted. The schemas of custom
		# resources do not type the metadata, so the namespace is searched for.
		helm template true "$work/$name" -n 2024 -f "$tests/modes/cluster.yaml" -f "$mode" >"$work/objects.yaml"
		! grep -n "namespace: 2024" "$work/objects.yaml" || { echo "namespace not quoted" >&2; exit 1; }
		kubeconform -strict -summary \
			-kubernetes-version "$KUBERNETES_VERSION" \
			-schema-location "https://raw.githubusercontent.com/yannh/kubernetes-json-schema/$KUBERNETES_SCHEMA_REF/{{.NormalizedKubernetesVersion}}-standalone{{.StrictSuffix}}/{{.ResourceKind}}{{.KindSuffix}}.json" \
			-schema-location "https://raw.githubusercontent.com/datreeio/CRDs-catalog/$CRDS_CATALOG_REF/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
			-schema-location "$schemas/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
			"$work/objects.yaml"
	done
done

# A function chart generated for one library version refuses another.
mkdir "$work/contract"
cp -r "$chart/fixtures/single/." "$work/contract"
helm package "$chart/mfdk-chart" --version 0.0.1 -d "$work/contract/charts" >/dev/null
want="mfdk: the function chart was generated for mfdk-chart 0.0.0, this is mfdk-chart 0.0.1"
if got=$(helm template r "$work/contract" -n ns1 -f "$tests/modes/cluster.yaml" 2>&1); then
	echo "rendered against another library version" >&2
	exit 1
fi
grep -qF "$want" <<<"$got" || { echo "$got" >&2; exit 1; }
echo "contract mismatch refused"

# Settings past what a pod's annotations hold are refused at the render.
mkdir "$work/large"
cp -r "$chart/fixtures/timecode/." "$work/large"
helm package "$chart/mfdk-chart" -d "$work/large/charts" >/dev/null
printf 'mfdk: {io: [{direction: Output, type: MxlFlow, port: timecode, id: "%0250000d"}]}\n' 0 >"$work/large.yaml"
if got=$(helm template r "$work/large" -n ns1 -f "$tests/modes/cluster.yaml" -f "$work/large.yaml" 2>&1); then
	echo "rendered settings larger than a pod's annotations" >&2
	exit 1
fi
grep -qF "as pod annotations, more than 245760" <<<"$got" || { echo "$got" >&2; exit 1; }
echo "oversized settings refused"

# The peer CA is ECDSA P-256 and valid for five years.
mkdir "$work/ca"
cp -r "$chart/fixtures/timecode/." "$work/ca"
helm package "$chart/mfdk-chart" -d "$work/ca/charts" >/dev/null
helm template r "$work/ca" -n ns1 -f "$tests/modes/cluster.yaml" -f "$tests/modes/timecode/n.yaml" |
	awk '/^kind: Secret/{s=1} s && /ca.crt:/{print $2; exit}' | base64 -d >"$work/ca.pem"
openssl x509 -in "$work/ca.pem" -noout -text | grep -q "ASN1 OID: prime256v1" || { echo "peer CA is not P-256" >&2; exit 1; }
openssl x509 -in "$work/ca.pem" -noout -checkend $((5 * 365 * 86400 - 86400)) || { echo "peer CA is valid for under five years" >&2; exit 1; }
! openssl x509 -in "$work/ca.pem" -noout -checkend $((6 * 365 * 86400)) || { echo "peer CA is valid for over five years" >&2; exit 1; }
echo "peer CA is P-256 for five years"

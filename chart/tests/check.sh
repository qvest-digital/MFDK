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
curl -fsSL "https://raw.githubusercontent.com/qvest-digital/mxl-k8s/$MXL_K8S_REF/config/crd/mxl.qvest-digital.com_mxlflowredundancysets.yaml" |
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
		helm template r "$work/$name" -n ns1 -f "$tests/modes/cluster.yaml" -f "$mode" |
			kubeconform -strict -summary \
				-kubernetes-version "$KUBERNETES_VERSION" \
				-schema-location "https://raw.githubusercontent.com/yannh/kubernetes-json-schema/$KUBERNETES_SCHEMA_REF/{{.NormalizedKubernetesVersion}}-standalone{{.StrictSuffix}}/{{.ResourceKind}}{{.KindSuffix}}.json" \
				-schema-location "https://raw.githubusercontent.com/datreeio/CRDs-catalog/$CRDS_CATALOG_REF/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
				-schema-location "$schemas/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json"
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

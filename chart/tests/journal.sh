#!/bin/bash
# Exercise both singleton stores with the same timecode binary.
set -euo pipefail
work=$(mktemp -d)
export KUBECONFIG="$work/config"
name=mfdk-journal-$(openssl rand -hex 4)
cleanup() {
    kind delete cluster --name "$name"
    rm -rf "$work"
}
trap cleanup EXIT
kind create cluster --name "$name" --image "$NODE_IMAGE" --wait 180s
kind load docker-image --name "$name" "$1"
cargo run --locked -p mfdk-chart --bin mfdk-render -- \
    --descriptor examples/timecode/mfdk.descriptor.json --image "$1" --version 0.1.0 \
    --out "$work/chart" --library chart/mfdk-chart
echo '{"args":{"bits":165}}' >"$work/command.json"

state() {
    kubectl get --raw "$api/state" | jq -e '.view.state.user_bits == 165'
}

restarted() {
    jq -e --arg old "$container" '.status.containerStatuses[0] | .ready and .containerID != $old' <<<"$after" >/dev/null
}

for release in ephemeral persistent; do
    if [ "$release" = persistent ]; then
        # The profile is fixed at chart generation. Vary only the store
        # in the test fixture, keeping the image's descriptor digest.
        schema=$work/chart/values.schema.json
        jq '.properties.mfdk.properties.profile.const.persistent = true' "$schema" >"$work/schema"
        mv "$work/schema" "$schema"
        sed -i 's/persistent: false/persistent: true/' "$work/chart/values.yaml"
    fi
    helm install "$release" "$work/chart" -f chart/tests/modes/timecode/1.yaml \
        --set image="$1",auth.mode=off \
        --set-json 'networkPolicy.nmosFrom=[]' \
        --set-json 'mxl.volume={"emptyDir":{"medium":"Memory","sizeLimit":"64Mi"}}' --wait
    pod=$release-tcgen-0
    api=/api/v1/namespaces/default/pods/$pod:8080/proxy/api/v1
    before=$(kubectl get pod "$pod" -o json)
    uid=$(jq -r .metadata.uid <<<"$before")
    container=$(jq -er '.status.containerStatuses[0].containerID' <<<"$before")
    kubectl create --raw "$api/commands/set_user_bits" -f "$work/command.json" | jq -e '.status == "applied"'
    state
    if [ "$release" = ephemeral ]; then
        jq -e '.spec.volumes[] | select(.name=="store") | .emptyDir != null and (.emptyDir.medium // "") == ""' <<<"$before"
        node=$(jq -r .spec.nodeName <<<"$before")
        docker exec "$node" ctr -n k8s.io tasks kill --signal SIGKILL "${container#containerd://}"
    else
        volume=$(kubectl get pvc "$release-tcgen-store" -o jsonpath='{.spec.volumeName}')
        test -n "$volume"
        kubectl delete pod "$pod" --timeout=120s
    fi
    for _ in {1..150}; do
        after=$(kubectl get pod "$pod" --ignore-not-found -o json)
        if restarted; then
            break
        fi
        sleep 2
    done
    restarted || { echo "$pod did not restart" >&2; exit 1; }
    if [ "$release" = ephemeral ]; then
        test "$(jq -r .metadata.uid <<<"$after")" = "$uid"
    else
        test "$(jq -r .metadata.uid <<<"$after")" != "$uid"
        test "$(kubectl get pvc "$release-tcgen-store" -o jsonpath='{.spec.volumeName}')" = "$volume"
    fi
    kubectl logs "$pod" | grep -E 'journal replayed: [1-9][0-9]* entries'
    state
    if [ "$release" = persistent ]; then
        # The new config hash is refused, and the rollback alone brings the
        # pod back.
        helm upgrade "$release" "$work/chart" --reuse-values --set config.grain_rate.numerator=25
        for _ in {1..90}; do
            code=$(kubectl get pod "$pod" --ignore-not-found -o json |
                jq -r '.status.containerStatuses[0] | (.state.terminated // .lastState.terminated).exitCode')
            [ "$code" != 78 ] || break
            sleep 2
        done
        test "$code" = 78
        helm rollback "$release" 1
        kubectl rollout status "statefulset/$release-tcgen" --timeout=180s
        state
    fi
    helm uninstall "$release" --wait
done

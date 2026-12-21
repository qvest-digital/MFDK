#!/bin/bash
# Check the same MXL indices on each engine, including a fractional video rate.
set -euo pipefail
work=$(mktemp -d)
export KUBECONFIG="$work/config"
name=lanegsmoke-$(openssl rand -hex 6)
cleanup() {
  kind delete cluster --name "$name" || { sleep 20; kind delete cluster --name "$name"; }
  for image in "$name:v210" "$name:gain"; do
    if docker image inspect "$image" >/dev/null 2>&1; then docker image rm "$image"; fi
  done
  rm -rf "$work"
}
trap cleanup EXIT
export CARGO_PROFILE_DEV_DEBUG=0
bin=${CARGO_TARGET_DIR:-target}/debug
cargo build --locked -p mfdk-example-gain -p mfdk-example-v210 -p mfdk-chart
cargo build --locked -p mfdk-mxl --example media
cp "$bin/examples/media" "$work/"
video=30000/1001
audio=48000/1
for example in v210 gain; do
  cp "$bin/mfdk-example-$example" "$work/engine"
  cp "examples/$example/mfdk.lock.json" "$work/lock.json"
  rate=$video
  if [ "$example" = gain ]; then rate=$audio; fi
  docker build -t "$name:$example" -f - "$work" <<DOCKER
FROM $1
COPY media engine /
COPY lock.json /opt/mfdk/share/mfdk/lock.json
ENTRYPOINT ["/media","$example","$rate"]
DOCKER
  "$bin/mfdk-render" --descriptor "examples/$example/mfdk.descriptor.json" \
    --library chart/mfdk-chart --image "$name:$example" --version 0.0.0 --out "$work/$example"
done
kind create cluster --name "$name" --image "$NODE_IMAGE" --wait 180s --config - <<YAML
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
- role: control-plane
- role: worker
- role: worker
YAML
kubectl taint nodes "$name-control-plane" node-role.kubernetes.io/control-plane:NoSchedule-
kind load docker-image --name "$name" "$name:v210" "$name:gain"
kubectl apply -f "$2"
install_example() {
  helm install "$1" "$work/$1" --set "$5" -f - <<YAML
auth: {mode: "off"}
rt: {mode: none}
nmos: {clusterSeed: media-smoke}
redundancy: {enabled: $4}
mxl: {volume: {emptyDir: {medium: Memory, sizeLimit: 128Mi}}}
mfdk:
  io:
    - {direction: Input, port: $2, type: MxlFlow, id: 8f7e9be3-e818-4a43-92ff-e945410ed730}
    - {direction: Output, port: $3, type: MxlFlow, id: 6fe114bb-07db-471b-a3bf-f39c06c11ed8}
YAML
  helm get manifest "$1" | grep -A1 'name: MFDK_NMOS_SEED$' | grep -F 'value: "media-smoke"'
}
install_example v210 src clean true "config.rate.numerator=${video%/*},config.rate.denominator=${video#*/}"
install_example gain audio-in-00 audio-out false config.channels=1,config.block=960
kubectl rollout status statefulset/gain-gain --timeout=180s
kubectl wait statefulset/v210-v210-pass --for=jsonpath='{.status.availableReplicas}'=3 --timeout=180s
echo '{"args":{"ch":0,"db_q8":5120,"ramp_ms":0}}' >"$work/gain.json"
activation=$(kubectl create --raw /api/v1/namespaces/default/pods/gain-gain-0:8080/proxy/api/v1/commands/set_gain \
  -f "$work/gain.json" | jq -er 'select(.status == "applied") | .activation.activation_time')
timeout 30 kubectl exec gain-gain-0 -- /media gain "$audio" "$activation"
timeout 60 python3 - "$video" <<'PYTHON'
import subprocess
import sys
import time
from contextlib import ExitStack

with ExitStack() as stack:
    readers = []
    for slot in range(3):
        if slot == 2:
            # Exercise a launch later than five seconds plus a full video ring.
            time.sleep(7)
        reader = stack.enter_context(subprocess.Popen(
            ["kubectl", "exec", "-i", f"v210-v210-pass-{slot}", "--",
             "/media", "v210", sys.argv[1], str(slot)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        ))
        readers.append(reader)
        if reader.stdout.readline().strip() != "ready":
            sys.exit(f"reader {slot} failed to open")

    # Only disjoint or insufficiently overlapping captures may retry.
    # A bad picture terminates its reader before it reports a range.
    while True:
        for reader in readers:
            reader.stdin.write("read\n")
            reader.stdin.flush()
        ranges = [tuple(map(int, r.stdout.readline().split())) for r in readers]
        start = max(first for first, last in ranges)
        end = min(last for first, last in ranges)
        if end - start >= 6:
            print(f"all three members verified pictures {start}..{end}")
            break
    for reader in readers:
        reader.stdin.close()
        if reader.wait():
            sys.exit("video reader failed")
PYTHON

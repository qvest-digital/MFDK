#!/bin/sh
tool=$(basename "$0")
echo "$tool $*" >> "$FAKE_LOG"
case "$tool $*" in
*" get nodes "*) exit 1 ;;
*" install mxl "*) exit 0 ;;
*" install "*) [ -z "$FAKE_INSTALL" ] || { echo "$FAKE_INSTALL" >&2; exit 1; } ;;
"kubectl "*" get statefulsets "*)
  echo '{"items": [{"metadata": {"name": "fn-count", "annotations": {"mfdk.qvest-digital.com/ready-min": "1"}},
    "spec": {"replicas": 2}, "status": {"readyReplicas": 2, "availableReplicas": 2}}]}' ;;
"kubectl "*"/proxy/status")
  # Refused once, then one more tick at each look.
  looks=$(grep -c "/fn-count-1:9090/proxy/status" "$FAKE_LOG")
  case "$*" in *"/fn-count-1:"*) [ "$looks" -gt 1 ] || { echo "connection refused" >&2; exit 1; } ;; esac
  echo "{\"outputs\": [{\"name\": \"out\", \"member\": \"committing\", \"ticks\": $(wc -l < "$FAKE_LOG")}]}" ;;
"kubectl "*" get "*) echo '{"items": []}' ;;
esac
exit 0

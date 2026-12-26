#!/bin/sh
tool=$(basename "$0")
echo "$tool $*" >> "$FAKE_LOG"
case "$tool $*" in
*" get nodes "*) exit 1 ;;
*" install mxl "*) exit 0 ;;
*" install "*) echo "$FAKE_INSTALL" >&2; exit 1 ;;
"kubectl "*" get "*) echo '{"items": []}' ;;
esac
exit 0

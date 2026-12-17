"""Fails unless clippy flags every entry of crates/mfdk-rt/clippy.toml in
the lint probe.

clippy ignores an entry whose path no longer resolves, so a renamed
method would leave RT code unchecked without any error. The probe uses
each entry once and is built only with --cfg mfdk_lint_probe.
"""

import json
import os
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CONFIG = ROOT / "crates/mfdk-rt/clippy.toml"
PROBE = "crates/mfdk-rt/src/lint_probe.rs"
KINDS = {
    "disallowed-methods": "method",
    "disallowed-macros": "macro",
    "disallowed-types": "type",
}


def entries(config: dict) -> set[tuple[str, str]]:
    """Each (kind, path) the clippy configuration disallows."""
    return {(KINDS[key], e["path"]) for key, v in config.items() if key in KINDS for e in v}


def flagged(lines: list[str]) -> set[tuple[str, str]]:
    """Each (kind, path) clippy's JSON messages flag in the probe."""
    found = set()
    for line in lines:
        msg = json.loads(line)
        if msg.get("reason") != "compiler-message":
            continue
        diag = msg["message"]
        code = (diag.get("code") or {}).get("code", "")
        if not code.startswith("clippy::disallowed_"):
            continue
        if not any(s["file_name"] == PROBE for s in diag["spans"]):
            continue
        kind, _, path = diag["message"].removeprefix("use of a disallowed ").partition(" ")
        found.add((kind, path.strip("`")))
    return found


def main() -> int:
    config = tomllib.loads(CONFIG.read_text())
    out = subprocess.run(
        ["cargo", "clippy", "-p", "mfdk-rt", "--lib", "--locked", "--message-format=json"],
        cwd=ROOT,
        env=dict(os.environ, RUSTFLAGS="--cfg mfdk_lint_probe"),
        capture_output=True,
        text=True,
        check=True,
    )
    missing = entries(config) - flagged(out.stdout.splitlines())
    for kind, path in sorted(missing):
        print(f"{CONFIG.name}: {kind} {path} is not flagged in {PROBE}", file=sys.stderr)
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())

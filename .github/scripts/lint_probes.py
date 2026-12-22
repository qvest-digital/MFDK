"""Fails unless clippy flags every entry of each deny list in its probe.

clippy only warns about an entry whose path does not resolve, and
-D warnings leaves that warning a warning, so a renamed item would drop
out of a list with the lint step still green. Each probe uses every
entry of its list once.
"""

import json
import os
import platform
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
KINDS = {
    "disallowed-methods": "method",
    "disallowed-macros": "macro",
    "disallowed-types": "type",
}
# Entries that resolve on one arch only, by path or path prefix, checked
# on that arch's runner.
ARCH = {
    "std::is_x86_feature_detected": "x86_64",
    "std::arch::is_aarch64_feature_detected": "aarch64",
    "std::arch::x86_64::": "x86_64",
}
# Each list: its clippy.toml, its probe, and the clippy run that builds it.
PROBES = [
    (
        "crates/mfdk-rt/clippy.toml",
        "crates/mfdk-rt/src/lint_probe.rs",
        ["cargo", "clippy", "-p", "mfdk-rt", "--lib", "--locked", "--message-format=json"],
        {"RUSTFLAGS": "--cfg mfdk_lint_probe"},
    ),
    (
        "crates/mfdk-lint/compute/clippy.toml",
        "src/lib.rs",
        [
            "cargo", "clippy", "--locked", "--message-format=json",
            "--manifest-path", "crates/mfdk-lint/compute/probe/Cargo.toml",
        ],
        # The probe is a workspace of its own; its build goes beside the
        # main one instead of into the source tree.
        {
            "CLIPPY_CONF_DIR": str(ROOT / "crates/mfdk-lint/compute"),
            "CARGO_TARGET_DIR": os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target")),
        },
    ),
]


def arch_of(path: str) -> str | None:
    """The one arch path resolves on, or None for every arch."""
    return next((a for prefix, a in ARCH.items() if path.startswith(prefix)), None)


def entries(config: dict, arch: str) -> set[tuple[str, str]]:
    """Each (kind, path) the clippy configuration disallows on arch."""
    return {
        (KINDS[key], e["path"])
        for key, v in config.items()
        if key in KINDS
        for e in v
        if arch_of(e["path"]) in (None, arch)
    }


def flagged(lines: list[str], probe: str) -> set[tuple[str, str]]:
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
        if not any(s["file_name"] == probe for s in diag["spans"]):
            continue
        kind, _, path = diag["message"].removeprefix("use of a disallowed ").partition(" ")
        found.add((kind, path.strip("`")))
    return found


def main() -> int:
    failed = False
    for config, probe, cmd, env in PROBES:
        out = subprocess.run(
            cmd, cwd=ROOT, env=dict(os.environ, **env), stdout=subprocess.PIPE, text=True, check=True
        )
        want = entries(tomllib.loads((ROOT / config).read_text()), platform.machine())
        for kind, path in sorted(want - flagged(out.stdout.splitlines(), probe)):
            print(f"{config}: {kind} {path} is not flagged in its probe", file=sys.stderr)
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

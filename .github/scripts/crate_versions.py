"""Fails unless every workspace member takes version.workspace = true.

release-please moves only the workspace version, so a crate with a version
of its own would keep it across releases. cargo metadata lists the members;
their manifests are parsed, since cargo metadata reports the resolved
version and TOML spells the inherited one three ways.

Usage: crate_versions.py [ROOT]
"""

import json
import subprocess
import sys
import tomllib
from pathlib import Path


def offenders(root: Path) -> list[Path]:
    """The manifests of the members of the workspace at root that do not
    inherit the version, relative to root."""
    root = root.resolve()
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1",
         "--manifest-path", str(root / "Cargo.toml")],
        check=True, stdout=subprocess.PIPE, text=True,
    ).stdout
    manifests = sorted(Path(p["manifest_path"]) for p in json.loads(metadata)["packages"])
    bad = []
    for manifest in manifests:
        with manifest.open("rb") as f:
            version = tomllib.load(f).get("package", {}).get("version")
        if version != {"workspace": True}:
            bad.append(manifest.relative_to(root))
    return bad


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path()
    bad = offenders(root)
    for manifest in bad:
        print(f"::error file={manifest}::{manifest} does not take version.workspace = true")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

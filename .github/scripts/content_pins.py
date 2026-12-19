"""Fails unless Cargo.lock holds each crate the BOM's contentPins pin, at
the pinned version and checksum, and no other version of it.

A content pin decides a function's output bits, so a lock that moves it
moves the goldens; the BOM records it so the move is a reviewed change.

Usage: content_pins.py BOM_JSON CARGO_LOCK
(BOM_JSON is bom/bom.yaml as JSON, such as yq -o json writes it.)
"""

import json
import sys
import tomllib
from pathlib import Path


def mismatches(pins: dict, lock: dict) -> list[str]:
    """What differs between the pins and the lock's packages."""
    bad = []
    for name, pin in sorted(pins.items()):
        locked = [p for p in lock.get("package", []) if p["name"] == name]
        found = sorted((p["version"], p.get("checksum")) for p in locked)
        want = [(pin["version"], pin["checksum"])]
        if found != want:
            bad.append(f"{name}: the BOM pins {want[0]}, Cargo.lock holds {found}")
    return bad


def main() -> int:
    pins = json.loads(Path(sys.argv[1]).read_text())["contentPins"]
    with open(sys.argv[2], "rb") as f:
        lock = tomllib.load(f)
    bad = mismatches(pins, lock)
    for line in bad:
        print(f"::error file=bom/bom.yaml::{line}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

"""Fails unless CI's rust jobs test every workspace member.

The Test step of the rust job takes the workspace without a few crates, the
one of the rust-runtime job takes crates by name. A crate left out of the
first and not named in the second would be tested by neither.

Usage: rust_jobs.py
"""

import json
import shlex
import subprocess
import sys

JOBS = ("rust", "rust-runtime")


def tested(script: str, members: set[str]) -> set[str]:
    """The members the one cargo test command in script tests. An argument
    that could narrow it in another way is an error, and so is a name that is
    no member."""
    [command] = [line for line in script.splitlines() if line.strip().startswith("cargo test")]
    args = iter(shlex.split(command)[2:])
    crates: set[str] = set()
    excluded: set[str] = set()

    def member() -> str:
        # cargo takes a pattern here, which would match more than its name.
        name = next(args)
        if name not in members:
            raise ValueError(f"{name} is no workspace member, in: {command.strip()}")
        return name

    for arg in args:
        if arg == "--workspace":
            crates |= members
        elif arg == "--exclude":
            excluded.add(member())
        elif arg == "-p":
            crates.add(member())
        elif arg != "--locked":
            raise ValueError(f"{arg} in: {command.strip()}")
    return crates - excluded


def main() -> int:
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        check=True, stdout=subprocess.PIPE, text=True,
    ).stdout
    untested = members = {p["name"] for p in json.loads(metadata)["packages"]}
    for job in JOBS:
        step = f'.jobs["{job}"].steps[] | select(.name == "Test") | .run'
        script = subprocess.run(
            ["yq", "-e", "-r", step, ".github/workflows/ci.yml"],
            check=True, stdout=subprocess.PIPE, text=True,
        ).stdout
        untested = untested - tested(script, members)
    for name in sorted(untested):
        print(f"{name}: no rust job of ci.yml tests it", file=sys.stderr)
    return 1 if untested else 0


if __name__ == "__main__":
    sys.exit(main())

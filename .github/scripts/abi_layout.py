"""Fails unless the C ABI's layout only grows from a base layout.

Both layouts are bindgen's bindings of mfdk.h, crates/mfdk-c/src/bindings.rs:
the base is the last release's, or main's until a release exists. Every
constant, type alias and function keeps its definition, every struct
member its type and offset, and a member added later starts at or after
the struct's base size, so it never lies in an older caller's tail
padding. MFDK_ABI_MINOR never falls, and rises whenever the layout
grows: a struct, member, constant, type alias or function is added. A
struct of REDEFINED may take another layout once, at the minor named.

Usage: abi_layout.py BASE NEW
"""

import re
import sys
from pathlib import Path

CONST = re.compile(r"^pub const (\w+): (.+);$", re.M)
ALIAS = re.compile(r"^pub type (\w+) = (.+);$", re.M)
FN = re.compile(r"pub fn (mfdk_\w+)([^;]*);")
STRUCT = re.compile(r"^pub struct (\w+) \{\n(.*?)^\}", re.M | re.S)
SIZE = re.compile(r'\["Size of (\w+)"\]\s*\[::std::mem::size_of::<\w+>\(\) - (\d+)usize\]')
OFFSET = re.compile(
    r'\["Offset of field: (\w+)::(\w+)"\]\s*\[::std::mem::offset_of!\(\w+, \w+\) - (\d+)usize\]'
)


def flat(s: str) -> str:
    return " ".join(s.split())


def members(body: str) -> dict:
    """Each member's type; a function pointer's spans several lines."""
    out = {}
    for chunk in re.split(r"^    pub ", body, flags=re.M)[1:]:
        name, ty = chunk.split(":", 1)
        out[name.strip()] = flat(ty).rstrip(",")
    return out


def layout(text: str) -> dict:
    structs = {}
    for name, body in STRUCT.findall(text):
        structs[name] = {"members": members(body), "offsets": {}}
    for name, size in SIZE.findall(text):
        structs.setdefault(name, {"members": {}, "offsets": {}})["size"] = int(size)
    for name, member, offset in OFFSET.findall(text):
        structs[name]["offsets"][member] = int(offset)
    return {
        "constants": dict(CONST.findall(text)),
        "aliases": dict(ALIAS.findall(text)),
        "functions": {n: flat(sig) for n, sig in FN.findall(text)},
        "structs": structs,
    }


MINOR = "MFDK_ABI_MINOR"
# The minor that gives a struct a new layout, held to from then on.
REDEFINED = {"mfdk_command_desc": 12}


def minor(constants: dict) -> int:
    return int(constants.get(MINOR, "u32 = -1").split("=")[1])


def breaks(base: str, new: str) -> list[str]:
    """What `new` changes of `base`, beyond growing it."""
    b, n = layout(base), layout(new)
    out = []
    for kind in ("constants", "aliases", "functions"):
        for name, value in b[kind].items():
            if name != MINOR and n[kind].get(name) != value:
                out.append(f"{kind[:-1]} {name} was {value}, is {n[kind].get(name)}")
    grew = any(set(n[k]) - set(b[k]) for k in ("constants", "aliases", "functions", "structs"))
    grew |= any(
        set(t["offsets"]) - set(b["structs"].get(name, t)["offsets"])
        for name, t in n["structs"].items()
    )
    was, now = minor(b["constants"]), minor(n["constants"])
    if now < was:
        out.append(f"{MINOR} fell from {was} to {now}")
    elif grew and now == was:
        out.append(f"the layout grew, so {MINOR} rises above {was}")
    for name, s in b["structs"].items():
        if was < REDEFINED.get(name, 0) <= now:
            continue
        t = n["structs"].get(name)
        if t is None:
            out.append(f"struct {name} is gone")
            continue
        size = s.get("size", 0)
        if t.get("size", 0) < size:
            out.append(f"struct {name} shrank from {size} to {t.get('size')} bytes")
        for member, ty in s["members"].items():
            if t["members"].get(member) != ty or t["offsets"].get(member) != s["offsets"].get(member):
                out.append(f"{name}::{member} changed its type or offset")
        for member, offset in t["offsets"].items():
            if member not in s["members"] and offset < size:
                out.append(f"{name}::{member} at {offset} lies within the base size {size}")
    return out


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    base, new = Path(sys.argv[1]), Path(sys.argv[2])
    found = breaks(base.read_text(), new.read_text())
    for line in found:
        print(f"abi_layout: {line}", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())

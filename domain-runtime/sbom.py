"""Prints the domain runtime's CycloneDX fragment: each source release at
the BOM's tag and commit, and each vcpkg port libmxl was built with, but the vcpkg-*
build helpers, with the version and licence from the SBOM vcpkg writes
per port. Fails where vcpkg wrote none.

usage: sbom.py VCPKG_INSTALLED [REPOSITORY TAG COMMIT LICENCE]...
"""

import glob
import json
import sys

installed, *releases = sys.argv[1:]
components = []
for repository, tag, commit, licence in zip(*[iter(releases)] * 4, strict=True):
    owner, name = repository.removesuffix(".git").split("/")[-2:]
    components.append(
        {
            "type": "library",
            "name": name,
            "version": tag.removeprefix("v"),
            "purl": f"pkg:github/{owner}/{name}@{tag}",
            "licenses": [{"expression": licence}],
            "properties": [{"name": "commit", "value": commit}],
        }
    )
sources = len(components)
for path in sorted(glob.glob(f"{installed}/*-linux/share/*/vcpkg.spdx.json")):
    with open(path) as f:
        port = next(p for p in json.load(f)["packages"] if p["SPDXID"] == "SPDXRef-port")
    if port["name"].startswith("vcpkg-"):
        continue
    version = port["versionInfo"].split("#")[0]
    component = {
        "type": "library",
        "name": port["name"],
        "version": version,
        "purl": f"pkg:generic/{port['name']}@{version}",
    }
    if port.get("licenseConcluded", "NOASSERTION") != "NOASSERTION":
        component["licenses"] = [{"expression": port["licenseConcluded"]}]
    components.append(component)
if len(components) == sources:
    sys.exit(f"no vcpkg port SBOM under {installed}")
json.dump({"bomFormat": "CycloneDX", "specVersion": "1.6", "components": components}, sys.stdout)

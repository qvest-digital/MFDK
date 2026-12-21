"""Tests sbom.py on a vcpkg installed tree of three ports: libmxl comes
first at the tag with its commit, the vcpkg-* helper is left out, a
port's version loses its port revision, a concluded licence becomes an
expression and NOASSERTION none, and a tree without port SBOMs fails.

usage: python3 -I sbom_test.py
"""

import json
import os
import subprocess
import sys
import tempfile

sbom = os.path.join(os.path.dirname(os.path.abspath(__file__)), "sbom.py")


def run(installed):
    return subprocess.run(
        [sys.executable, "-I", sbom, installed, "https://github.com/owner/mxl.git", "v1.1.0", "c0ffee", "MIT",
         "https://github.com/other/monitoring", "v0.6.0", "decade", "Apache-2.0"],
        capture_output=True, text=True)


with tempfile.TemporaryDirectory() as tmp:
    for port, version, licence in [("fmt", "11.0.2#1", "MIT"), ("vcpkg-cmake", "2024-04-23", "MIT"),
                                   ("zlib", "1.3.1", "NOASSERTION")]:
        os.makedirs(f"{tmp}/x64-linux/share/{port}")
        with open(f"{tmp}/x64-linux/share/{port}/vcpkg.spdx.json", "w") as f:
            json.dump({"packages": [
                {"name": port, "SPDXID": "SPDXRef-port", "versionInfo": version, "licenseConcluded": licence},
                {"name": f"{port}:x64-linux", "SPDXID": "SPDXRef-binary", "versionInfo": "0"},
            ]}, f)
    result = run(tmp)
    assert result.returncode == 0, result.stderr
    got = json.loads(result.stdout)["components"]
    want = [
        {"type": "library", "name": "mxl", "version": "1.1.0", "purl": "pkg:github/owner/mxl@v1.1.0",
         "licenses": [{"expression": "MIT"}],
         "properties": [{"name": "commit", "value": "c0ffee"}]},
        {"type": "library", "name": "monitoring", "version": "0.6.0",
         "purl": "pkg:github/other/monitoring@v0.6.0",
         "licenses": [{"expression": "Apache-2.0"}],
         "properties": [{"name": "commit", "value": "decade"}]},
        {"type": "library", "name": "fmt", "version": "11.0.2", "purl": "pkg:generic/fmt@11.0.2",
         "licenses": [{"expression": "MIT"}]},
        {"type": "library", "name": "zlib", "version": "1.3.1", "purl": "pkg:generic/zlib@1.3.1"},
    ]
    assert got == want, json.dumps(got, indent=1)

with tempfile.TemporaryDirectory() as tmp:
    result = run(tmp)
    assert result.returncode != 0 and "no vcpkg port SBOM" in result.stderr, result

print("sbom.py: ok")

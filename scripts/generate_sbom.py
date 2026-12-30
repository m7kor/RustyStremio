#!/usr/bin/env python3
"""Generate a deterministic CycloneDX 1.5 SBOM from Cargo.lock.

Only the Python standard library is used so the release workflow can run it
without installing extra tooling. Every locked package becomes a CycloneDX
component with its Cargo registry/git source and SHA-256 checksum when present.
"""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

PACKAGE_HEADER = re.compile(r"^\[\[package\]\]\s*$")
FIELD = re.compile(r'^([A-Za-z0-9_-]+)\s*=\s*"((?:[^"\\]|\\.)*)"\s*$')


def parse_cargo_lock(path: Path) -> list[dict[str, str]]:
    packages: list[dict[str, str]] = []
    current: dict[str, str] | None = None
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if PACKAGE_HEADER.match(line):
            if current and "name" in current and "version" in current:
                packages.append(current)
            current = {}
            continue
        if current is None:
            continue
        if line.startswith("["):
            if "name" in current and "version" in current:
                packages.append(current)
            current = None
            continue
        match = FIELD.match(line)
        if match:
            current[match.group(1)] = bytes(
                match.group(2), "utf-8"
            ).decode("unicode_escape")
    if current and "name" in current and "version" in current:
        packages.append(current)
    return packages


def purl_for(package: dict[str, str]) -> str:
    name = package["name"]
    version = package["version"]
    # Cargo package names may contain characters that are not purl-safe.
    safe_name = name.replace("%", "%25").replace("/", "%2F").replace("@", "%40")
    safe_version = version.replace("%", "%25").replace("/", "%2F").replace("@", "%40")
    return f"pkg:cargo/{safe_name}@{safe_version}"


def build_sbom(packages: list[dict[str, str]], name: str, version: str) -> dict:
    components = []
    for package in sorted(
        packages, key=lambda pkg: (pkg.get("name", ""), pkg.get("version", ""))
    ):
        component: dict[str, object] = {
            "type": "library",
            "bom-ref": purl_for(package),
            "name": package["name"],
            "version": package["version"],
            "purl": purl_for(package),
        }
        checksum = package.get("checksum")
        if checksum and re.fullmatch(r"[0-9a-fA-F]{64}", checksum):
            component["hashes"] = [{"alg": "SHA-256", "content": checksum.lower()}]
        source = package.get("source")
        if source:
            component["properties"] = [
                {"name": "cargo:source", "value": source},
            ]
        components.append(component)
    return {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "tools": {
                "components": [
                    {
                        "type": "application",
                        "name": "generate_sbom.py",
                        "version": "1.0.0",
                    }
                ]
            },
            "component": {
                "type": "application",
                "name": name,
                "version": version,
            },
        },
        "components": components,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lockfile", type=Path, default=Path("Cargo.lock"))
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--name", default="stremio-native-enhanced")
    parser.add_argument("--version", default="0.0.0")
    args = parser.parse_args()

    packages = parse_cargo_lock(args.lockfile)
    if not packages:
        raise SystemExit(f"no packages found in {args.lockfile}")
    sbom = build_sbom(packages, args.name, args.version)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(
        json.dumps(sbom, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(f"Wrote CycloneDX SBOM with {len(packages)} components to {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

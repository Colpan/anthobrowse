#!/usr/bin/env python3
"""Audit Cargo.lock against OSV.dev (which mirrors the RustSec Advisory Database).

Zero third-party Python dependencies. Exits 0 if 0 vulnerabilities are found, 1 otherwise.
"""
import json
import re
import sys
import urllib.request


def main() -> int:
    with open("Cargo.lock", "r", encoding="utf-8") as f:
        lock = f.read()

    pkgs = re.findall(r'\[\[package\]\]\nname = "([^"]+)"\nversion = "([^"]+)"', lock)
    if not pkgs:
        print("ERROR: No packages parsed from Cargo.lock", file=sys.stderr)
        return 1

    queries = [{"package": {"name": n, "ecosystem": "crates.io"}, "version": v} for n, v in pkgs]
    vulns_found = []
    for i in range(0, len(queries), 100):
        batch = queries[i : i + 100]
        req = urllib.request.Request(
            "https://api.osv.dev/v1/querybatch",
            data=json.dumps({"queries": batch}).encode("utf-8"),
            headers={"Content-Type": "application/json", "User-Agent": "anthobrowse-osv-audit"},
        )
        with urllib.request.urlopen(req, timeout=30) as resp:
            results = json.loads(resp.read().decode("utf-8")).get("results", [])
        for (name, version), item in zip(pkgs[i : i + 100], results):
            if item.get("vulns"):
                vulns_found.append((name, version, [v["id"] for v in item["vulns"]]))

    print(f"OSV/RustSec audit checked {len(pkgs)} locked crates: {len(vulns_found)} vulnerabilities found")
    if vulns_found:
        for name, version, ids in vulns_found:
            print(f"  VULNERABLE: {name} {version} -> {', '.join(ids)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

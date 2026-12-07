#!/usr/bin/env python3
"""Topological crates.io publish planner and verifier for wtime's zero-dep core crates.

Default mode (`--dry-run`) validates workspace metadata, zero-external-dependency invariants,
version alignment, and topological dependency order without performing any network requests or
publishing to crates.io.
"""
from __future__ import annotations

import argparse
from collections import deque
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import tomllib

ROOT = Path(__file__).resolve().parents[2]

CORE_CRATES = (
    "wtime-types",
    "wtime-decode",
    "wtime-validate",
    "wtime-runtime",
    "wtime-cli",
)

REQUIRED_METADATA_FIELDS = (
    "description",
    "license",
    "repository",
    "readme",
    "edition",
    "rust-version",
)

SEMVER_RE = re.compile(
    r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$"
)


def _resolve_field(pkg: dict, ws_pkg: dict, key: str):
    value = pkg.get(key)
    if isinstance(value, dict) and value.get("workspace") is True:
        return ws_pkg.get(key)
    return value


def load_core_crate_graph(root: Path = ROOT) -> tuple[str, dict[str, dict]]:
    """Load root Cargo.toml and all core crate manifests, returning `(ws_version, crates)`."""
    root_toml = root / "Cargo.toml"
    if not root_toml.is_file():
        raise ValueError(f"missing root Cargo.toml at {root_toml}")
    ws_data = tomllib.loads(root_toml.read_text(encoding="utf-8"))
    ws_pkg = ws_data.get("workspace", {}).get("package", {})
    ws_deps = ws_data.get("workspace", {}).get("dependencies", {})

    ws_version = ws_pkg.get("version")
    if not isinstance(ws_version, str) or not SEMVER_RE.match(ws_version):
        raise ValueError(f"invalid or missing [workspace.package].version: {ws_version!r}")

    crates: dict[str, dict] = {}
    core_set = set(CORE_CRATES)
    for name in CORE_CRATES:
        manifest_path = root / "crates" / name / "Cargo.toml"
        if not manifest_path.is_file():
            raise ValueError(f"missing core crate manifest: {manifest_path}")
        data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        pkg = data.get("package", {})
        actual_name = pkg.get("name")
        if actual_name != name:
            raise ValueError(f"{manifest_path}: package.name {actual_name!r} != {name!r}")
        if pkg.get("publish") is False:
            raise ValueError(f"{manifest_path}: core crate '{name}' has publish = false")

        version = _resolve_field(pkg, ws_pkg, "version")
        if version != ws_version:
            raise ValueError(
                f"{manifest_path}: version {version!r} does not match workspace version {ws_version!r}"
            )

        for field in REQUIRED_METADATA_FIELDS:
            val = _resolve_field(pkg, ws_pkg, field)
            if not val:
                raise ValueError(f"{manifest_path}: missing required crates.io field '{field}'")

        deps_table = data.get("dependencies", {})
        internal_deps: list[str] = []
        for dep_name, dep_spec in deps_table.items():
            if dep_name not in core_set:
                raise ValueError(
                    f"{manifest_path}: core crate '{name}' declares non-core production dependency '{dep_name}'"
                )
            if isinstance(dep_spec, dict) and dep_spec.get("workspace") is True:
                ws_spec = ws_deps.get(dep_name)
                if not isinstance(ws_spec, dict) or ws_spec.get("version") != ws_version:
                    raise ValueError(
                        f"{root_toml}: [workspace.dependencies].{dep_name} version must equal {ws_version!r}"
                    )
            elif isinstance(dep_spec, dict):
                if dep_spec.get("version") != ws_version:
                    raise ValueError(
                        f"{manifest_path}: dependency '{dep_name}' version {dep_spec.get('version')!r} != {ws_version!r}"
                    )
            internal_deps.append(dep_name)

        crates[name] = {
            "name": name,
            "version": version,
            "manifest_path": str(manifest_path.relative_to(root)),
            "dependencies": sorted(internal_deps),
            "command": ["cargo", "publish", "--locked", "-p", name],
        }

    return ws_version, crates


def compute_publish_order(crates: dict[str, dict]) -> list[str]:
    """Compute a deterministic topological publish order (dependencies before dependents)."""
    indegree = {name: 0 for name in crates}
    dependents: dict[str, list[str]] = {name: [] for name in crates}
    for name, info in crates.items():
        for dep in info["dependencies"]:
            if dep not in crates:
                raise ValueError(f"crate '{name}' depends on unknown core crate '{dep}'")
            dependents[dep].append(name)
            indegree[name] += 1

    canonical_rank = {name: idx for idx, name in enumerate(CORE_CRATES)}
    ready = sorted(
        (n for n, deg in indegree.items() if deg == 0),
        key=lambda n: (canonical_rank.get(n, 999), n),
    )
    queue = deque(ready)
    order: list[str] = []
    while queue:
        cur = queue.popleft()
        order.append(cur)
        newly_ready: list[str] = []
        for nxt in dependents[cur]:
            indegree[nxt] -= 1
            if indegree[nxt] == 0:
                newly_ready.append(nxt)
        if newly_ready:
            merged = sorted(
                list(queue) + newly_ready,
                key=lambda n: (canonical_rank.get(n, 999), n),
            )
            queue = deque(merged)

    if len(order) != len(crates):
        cycle = sorted(n for n, deg in indegree.items() if deg > 0)
        raise ValueError(f"dependency cycle detected in core crates: {', '.join(cycle)}")
    return order


def build_publish_plan(
    root: Path = ROOT,
    expected_version: str | None = None,
) -> dict:
    """Validate all core crates and return a structured topological publish plan."""
    ws_version, crates = load_core_crate_graph(root)
    if expected_version is not None:
        cleaned = expected_version[1:] if expected_version.startswith("v") else expected_version
        if ws_version != cleaned:
            raise ValueError(
                f"workspace version {ws_version!r} does not match expected version {cleaned!r}"
            )
    order = compute_publish_order(crates)
    return {
        "version": ws_version,
        "order": order,
        "crates": [crates[name] for name in order],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Plan, verify, or execute topological crates.io publishing for core wtime crates."
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="Repository root directory (defaults to the current wtime checkout)",
    )
    parser.add_argument(
        "--expected-version",
        default=None,
        help="Optional expected version or tag (e.g. 0.8.0 or v0.8.0) to enforce",
    )
    parser.add_argument(
        "--verify-versions",
        action="store_true",
        help="Validate metadata, zero-dep invariants, and version alignment and exit",
    )
    parser.add_argument(
        "--plan-json",
        action="store_true",
        help="Emit the topological publish plan as JSON",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the topological publish plan without publishing (default when --execute is omitted)",
    )
    parser.add_argument(
        "--package-check",
        action="store_true",
        help="Run `cargo package --locked --no-verify` for each core crate in topological order",
    )
    parser.add_argument(
        "--execute",
        action="store_true",
        help="Execute `cargo publish --locked` for each core crate in topological order",
    )
    parser.add_argument(
        "--wait-seconds",
        type=int,
        default=20,
        help="Seconds to pause between crate publishes when --execute is set (default: 20)",
    )
    args = parser.parse_args(argv)

    if args.execute and args.dry_run:
        print("error: --execute and --dry-run are mutually exclusive", file=sys.stderr)
        return 2

    try:
        plan = build_publish_plan(root=args.root, expected_version=args.expected_version)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if args.plan_json:
        print(json.dumps(plan, indent=2))
        return 0

    if args.verify_versions:
        print(
            f"ok: verified {len(plan['order'])} zero-dep core crates at v{plan['version']}: "
            + " -> ".join(plan["order"])
        )
        return 0

    if args.package_check:
        for entry in plan["crates"]:
            cmd = ["cargo", "package", "--locked", "--no-verify", "-p", entry["name"]]
            print("+", " ".join(cmd))
            res = subprocess.run(cmd, cwd=args.root, check=False)
            if res.returncode != 0:
                return res.returncode
        return 0

    if not args.execute:
        print(f"wtime core crate publish plan (v{plan['version']}, dry-run):")
        for idx, entry in enumerate(plan["crates"], start=1):
            deps = ", ".join(entry["dependencies"]) or "none"
            print(f"  {idx}. {' '.join(entry['command'])}  # deps: {deps}")
        return 0

    if not os.environ.get("CARGO_REGISTRY_TOKEN"):
        print(
            "error: CARGO_REGISTRY_TOKEN must be set before running --execute",
            file=sys.stderr,
        )
        return 1

    for idx, entry in enumerate(plan["crates"]):
        cmd = entry["command"]
        print("+", " ".join(cmd))
        res = subprocess.run(cmd, cwd=args.root, check=False)
        if res.returncode != 0:
            return res.returncode
        if idx + 1 < len(plan["crates"]) and args.wait_seconds > 0:
            time.sleep(args.wait_seconds)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

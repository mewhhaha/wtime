#!/usr/bin/env python3
"""Replay Rust v0.15.0's release inputs and compare complete probe responses."""
from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import random
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools/checks"))
import fuzz_decode as generator

# SHA-256 of ordered, canonical JSON response arrays from Rust 2fe6f48.
# Running with --oracle also checks each response and identifies differing inputs.
RELEASE = "711780031d5807be5c9d71a15ef8db1da40a080c146b8ad090c406828a002485"
PROFILES = "e2d4e0a4333072a62de310a00f75c0423052981b91020f56d49abb938ded1a38"


def verify(path: Path, expected: str) -> bytes:
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != expected:
        raise SystemExit(f"input differs from v0.15.0: {path}")
    return data


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", type=Path, default=ROOT / "build/wtime-probe")
    parser.add_argument("--oracle", type=Path, help="Rust wtime-probe from 2fe6f48")
    args = parser.parse_args()
    baseline = json.loads((ROOT / "docs/verification/fuzz.json").read_bytes())
    verify(Path(generator.__file__), baseline["generator_sha256"])
    fixtures = {
        Path(name).name: verify(ROOT / "tests/fixtures/feature_profiles" / Path(name).name, sha)
        for name, sha in baseline["corpus_sha256"].items()
    }
    rng = random.Random(baseline["seed"])
    seeds = generator.structure_seeds(rng) + list(fixtures.values())
    failures = 0

    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "case.wasm"

        def probe(name: str, profile: str, data: bytes) -> dict:
            nonlocal failures
            path.write_bytes(data)
            result = generator.run_process([args.target, profile, path])
            if args.oracle:
                expected = generator.run_process([args.oracle, profile, path])
                if result != expected:
                    failures += 1
                    if failures <= 10:
                        print(name, profile, "expected", expected, "got", result, file=sys.stderr)
            return result

        release = []
        for i in range(baseline["selected"]):
            data = seeds[i % len(seeds)]
            if i >= len(seeds):
                data = generator.mutate(data, rng)
            release.append(probe(f"release input {i}", baseline["profile"], data))
        profiles = [
            probe(name, profile, fixtures[name])
            for profile in ("mvp", "stable-core", "all-phase3-core")
            for name in sorted(fixtures)
        ]

    for name, results, expected in (("release", release, RELEASE), ("profiles", profiles, PROFILES)):
        counts = Counter(r["status"] for r in results)
        payload = json.dumps(results, sort_keys=True, separators=(",", ":")).encode()
        digest = hashlib.sha256(payload).hexdigest()
        print(f"{name} ({len(results)}) {dict(counts)} sha256={digest}")
        if digest != expected or (name == "release" and counts != baseline["statuses"]):
            print(f"{name} differs from Rust 2fe6f48. Use --oracle for details.", file=sys.stderr)
            failures += 1
    return int(failures != 0)


if __name__ == "__main__":
    raise SystemExit(main())

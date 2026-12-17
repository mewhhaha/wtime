"""Check all per-file counts against the pinned Rust decoded runner."""
import hashlib
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SUITES = {"mvp": "mvp", "core3": "stable-core", "phase3": "all-phase3-core", "interactions": "all-phase3-core"}


def verify(reports):
    baseline = json.loads((ROOT / "tests/fixtures/conformance/rust-counts.json").read_bytes())
    lock = (ROOT / "docs/architecture/corpus-lock.json").read_bytes()
    if hashlib.sha256(lock).hexdigest() != baseline["lock_sha256"]:
        raise ValueError("Corpus lock differs from the Rust reference")
    suites = json.loads(lock)["suites"]
    for suite, profile in SUITES.items():
        report = reports[suite]
        if (report["suite"] != suite or report["profile"] != profile
                or report["lock_sha256"] != baseline["lock_sha256"]
                or set(report["results"]) != set(suites[suite])):
            raise ValueError(f"{suite} selection or profile differs from the reference")
        for path, row in report["results"].items():
            expected = baseline["assertions"][path], baseline["compatibility"][profile].get(path, 0)
            actual = row.get("passed"), row.get("compatibility")
            if not row["ok"] or actual != expected:
                raise ValueError(f"{suite} {path} expected {expected}, got {actual}, ok={row['ok']}")
        print(f"{suite} matched {len(report['results'])} files against Rust {baseline['rust_revision'][:7]}")


if __name__ == "__main__":
    verify({s: json.loads((ROOT / "build" / f"{s}.json").read_bytes()) for s in SUITES})

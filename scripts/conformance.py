"""Run hash-locked WAST files independently, optionally checking counts against Rust."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
LOCK = ROOT / "docs/architecture/corpus-lock.json"
TOTAL = re.compile(r"total: passed=(\d+) failed=(\d+) unsupported=(\d+) setup=(\d+)")
PROFILES = {"mvp": "mvp", "core3": "stable-core"}


def inputs(args, lock):
    files = {f["path"]: f for f in lock["files"]}
    selected = [files[name] for name in lock["suites"][args.suite]
                if not args.filter or Path(name).stem.startswith(tuple(args.filter))]
    if not selected:
        raise SystemExit("No files selected")
    for source in lock["sources"]:
        name = source["name"]
        if source.get("local") or not any(f["source"] == name for f in selected):
            continue
        checkout = args.cache / name
        if not checkout.exists() and args.fetch:
            checkout.mkdir(parents=True)
            subprocess.run(["git", "init", "-q", checkout], check=True)
            subprocess.run(["git", "-C", checkout, "fetch", "--depth=1", source["repository"],
                            source["revision"]], check=True)
            subprocess.run(["git", "-C", checkout, "checkout", "--detach", source["revision"]], check=True)
        if not checkout.exists():
            raise SystemExit(f"Missing {checkout}. Supply --cache or use --fetch.")
    paths = {}
    for item in selected:
        name = item["path"]
        if item["source"] == "local":
            path = ROOT / Path(name).relative_to("..")
        else:
            path = args.cache / name
        if hashlib.sha256(path.read_bytes()).hexdigest() != item["sha256"]:
            raise SystemExit(f"Corpus hash mismatch for {path}")
        paths[name] = path.resolve()
    return paths


def run_file(args, path, profile, scratch):
    record = {"ok": False}
    if args.oracle:
        report = scratch / "rust.json"
        report.unlink(missing_ok=True)
        ref = subprocess.run([args.oracle, "run", "--mode", "decoded", "--profile", profile,
                              "--suite", path, "--filter", "all", "--report", report],
                             capture_output=True, timeout=args.timeout)
        if not report.is_file():
            raise RuntimeError(f"Rust reference failed on {path}: {ref.stderr[:500]!r}")
        original = json.loads(report.read_bytes())
        # A standalone module-only file returns 1 for an empty selection.
        # Such files still contribute setup checks inside a complete suite.
        empty = ref.returncode == 1 and original["selected"] == 0 and not original["errors"]
        if (ref.returncode and not empty) or original["executed"] != original["selected"] or any(
                original[key] for key in ("skipped", "failed", "unsupported", "text_tool_errors")):
            raise RuntimeError(f"Incomplete Rust reference on {path}")
        record["expected"] = original["selected"]
        record["expected_compatibility"] = original["compatibility_assertions"]
    try:
        result = subprocess.run([args.runner, "run", "--profile", profile, path],
                                capture_output=True, timeout=args.timeout)
    except subprocess.TimeoutExpired:
        return {**record, "error": "timeout"}
    match = TOTAL.search(result.stdout.decode(errors="replace"))
    if not match:
        return {**record, "error": f"exit {result.returncode} without totals",
                "diagnostic": result.stderr[:500].decode(errors="replace")}
    passed, failed, unsupported, setup = map(int, match.groups())
    compatibility = re.search(rb"^compatibility_assertions=(\d+)$", result.stdout, re.MULTILINE)
    record["compatibility"] = int(compatibility[1]) if compatibility else 0
    record.update(passed=passed, failed=failed, unsupported=unsupported, setup=setup)
    if result.stderr:
        record["diagnostic"] = result.stderr[:500].decode(errors="replace")
    if result.returncode or failed or unsupported:
        record["error"] = "script failed"
    elif not passed and not setup:
        record["error"] = "no checks or setup"
    elif args.oracle and passed != record["expected"]:
        record["error"] = "assertion count mismatch"
    elif args.oracle and record["compatibility"] != record["expected_compatibility"]:
        record["error"] = "compatibility assertion count mismatch"
    else:
        record["ok"] = True
    return record


def main():
    lock = json.loads(LOCK.read_bytes())
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", choices=lock["suites"], default="core3")
    parser.add_argument("--filter", action="append", help="file stem prefix, repeat to select more")
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--fetch", action="store_true", help="fetch missing repositories at locked commits")
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--oracle", type=Path, help="previous Rust wtime-conformance executable")
    parser.add_argument("--jobs", type=int, default=1, help="parallel WAST processes")
    parser.add_argument("--timeout", type=float, default=30)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    profile = PROFILES.get(args.suite, "all-phase3-core")
    paths = inputs(args, lock)
    report = args.report or ROOT / "build" / f"{args.suite}.json"
    report.parent.mkdir(parents=True, exist_ok=True)
    records = {}

    def execute(path):
        # The optional reference runner writes rust.json for each input.
        with tempfile.TemporaryDirectory(dir=report.parent) as temp:
            return run_file(args, path, profile, Path(temp))

    # Start the million-call scripts early, but keep the lock's report order.
    slow = {"return_call.wast", "return_call_ref.wast"}
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        order = sorted(paths, key=lambda name: paths[name].name not in slow) if args.jobs > 1 else paths
        pending = {name: pool.submit(execute, paths[name]) for name in order}
        for name in paths:
            row = pending[name].result()
            records[name] = row
            if not row["ok"]:
                print(f"{name}: {row['error']} {row.get('diagnostic','').split(chr(10))[0]}", flush=True)
    summary = {"suite": args.suite, "profile": profile,
               "lock_sha256": hashlib.sha256(LOCK.read_bytes()).hexdigest(),
               "files": len(records), "clean_files": sum(x["ok"] for x in records.values()),
               "compatibility_assertions": sum(x.get("compatibility", 0) for x in records.values()),
               "reported_passes": sum(x.get("passed", 0) for x in records.values()),
               "incomplete_files": sum("passed" not in x for x in records.values())}
    if args.oracle:
        summary["expected"] = sum(x["expected"] for x in records.values())
        summary["matched_in_clean_files"] = sum(x["expected"] for x in records.values() if x["ok"])
    report.write_text(json.dumps({**summary, "results": records}, indent=2) + "\n")
    print(json.dumps(summary))
    return int(summary["files"] != summary["clean_files"])


if __name__ == "__main__":
    raise SystemExit(main())

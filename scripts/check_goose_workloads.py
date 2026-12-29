"""Replay the ten examples and eight self-hosted compiler cases from issue #25."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import resource
import statistics
import subprocess
import sys
import tempfile
import time

from benchmark_common import digest, identity, machine

FIXTURE = Path(__file__).resolve().parents[1] / "tests/fixtures/goose-workloads.json"
PROFILE = "bench/results/2026-11-21/shared-emitters/training.profile"
COMPILERS = {
    "compiler32": ["--wasm-bundled-host", "--wasm-initial-pages", "65535",
                   "--wasm-max-pages", "65535", "--wasm-region-profile", PROFILE],
    "compiler64": ["--wasm-memory64", "--wasm-max-pages", "262144"],
    "compiler64-8g": ["--wasm-memory64", "--wasm-max-pages", "131072"],
}


def arguments(source):
    return [source, "--stdlib", "stdlib", "--target", "wasm-direct", "-O2"]


def prepare(root, modules, name, expected, generate):
    path = modules / (name + ".wasm")
    if generate:
        source = "selfhost/main.goose" if name in COMPILERS else f"examples/{name}.goose"
        subprocess.run(["build/bin/goose", *arguments(source), *COMPILERS.get(name, []),
                        "-o", path], cwd=root, check=True)
    if digest(path) != expected:
        raise ValueError(f"{path} differs from the frozen Goose input")
    return path


def measure(host, module, root, example, output, expected):
    command = [host, module]
    if example:
        output.unlink(missing_ok=True)
        command.extend(["--", *arguments(f"examples/{example}.goose"), "-o", output])
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter_ns()
    run = subprocess.run(command, cwd=root, input=b"", capture_output=True, timeout=600, check=True)
    wall = (time.perf_counter_ns() - start) / 1e6
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime) * 1000
    if run.stderr or (example and run.stdout):
        raise ValueError(f"unexpected output from {module}: {run.stderr[:200]!r} {run.stdout[:200]!r}")
    actual = digest(output) if example else hashlib.sha256(run.stdout).hexdigest()
    if actual != expected:
        raise ValueError(f"{module} {example or ''} returned {actual}, expected {expected}")
    return dict(wall_ms=wall, cpu_ms=cpu)


def compare(name, hosts, rounds, warmups, module, root, example, output, expected):
    rows = {key: [] for key in hosts}
    for i in range(-warmups, rounds):
        for key in reversed(hosts) if i % 2 else hosts:
            try:
                row = measure(hosts[key], module, root, example, output, expected)
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                phase = f"warmup {i + warmups + 1}" if i < 0 else f"round {i + 1}"
                raise RuntimeError(f"{name}, {key} ({hosts[key]}), {phase}: {exc}") from exc
            if i >= 0:
                rows[key].append(row)
    return rows


def wall_summary(rows):
    times = [r["wall_ms"] for r in rows]
    return f"{statistics.median(times):9.3f} ms median [{min(times):.3f}, {max(times):.3f}]"


def main():
    frozen = json.loads(FIXTURE.read_text())
    cases = {name: (name, None, checksum) for name, checksum in frozen["stdout"].items()}
    for compiler, prefix in zip(COMPILERS, ("compile", "compile64", "compile64-8g")):
        examples = ("squares", "vm", "sudoku", "functions") if compiler == "compiler32" else ("vm", "functions")
        for example in examples:
            # Compiling an example must reproduce its frozen Wasm input byte for byte.
            cases[f"{prefix}-{example}"] = compiler, example, frozen["modules"][example]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help=f"goose-to-wasm checkout at {frozen['source']}")
    parser.add_argument("--modules", type=Path, help="reuse previously generated Wasm inputs")
    parser.add_argument("--host", type=Path, default=Path("build/wtime-goose"))
    parser.add_argument("--before", type=Path, help="alternate with this reference wtime-goose")
    parser.add_argument("--revision", help="revision label for --host")
    parser.add_argument("--before-revision", help="revision label for --before")
    parser.add_argument("--warmups", type=int, default=0, help="checked rounds per case excluded from results")
    parser.add_argument("--only", choices=cases, nargs="+")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    if args.warmups < 0:
        parser.error("--warmups must be nonnegative")
    if args.before_revision and not args.before:
        parser.error("--before-revision requires --before")
    hosts = {}
    if args.before:
        hosts["before"] = args.before.resolve()
    hosts["host"] = args.host.resolve()
    report = dict(machine=machine(), host=identity(hosts["host"]), rounds=args.rounds,
                  source=frozen["source"], workloads={}, warmups=args.warmups,
                  revision=args.revision, argv=sys.argv)
    if hasattr(os, "sched_getaffinity"):
        report["affinity"] = sorted(os.sched_getaffinity(0))
    if args.before:
        report.update(before=identity(hosts["before"]), before_revision=args.before_revision,
                      order=["before-first" if i % 2 == 0 else "host-first" for i in range(args.rounds)])
    with tempfile.TemporaryDirectory() as tmp:
        modules = args.modules.resolve() if args.modules else Path(tmp)
        inputs = {}
        for name in args.only or cases:
            module, example, expected = cases[name]
            checksum = frozen["modules"][module]
            if module not in inputs:
                inputs[module] = prepare(args.source, modules, module, checksum, not args.modules)
            rows = compare(name, hosts, args.rounds, args.warmups, inputs[module],
                           args.source, example, Path(tmp) / "output.wasm", expected)
            result = dict(input=checksum, output=expected, samples=rows["host"])
            summary = wall_summary(rows["host"])
            if args.before:
                ratios = [a["wall_ms"] / b["wall_ms"]
                          for a, b in zip(rows["host"], rows["before"])]
                result.update(before_samples=rows["before"], wall_ratios=ratios)
                summary = (f"before {wall_summary(rows['before'])}  host {summary}  "
                           f"paired host/before {statistics.median(ratios):.3f}x "
                           f"({sum(r < 1 for r in ratios)}/{args.rounds} faster)")
            report["workloads"][name] = result
            print(f"{name:24} {summary}", flush=True)
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()

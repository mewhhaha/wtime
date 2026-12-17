"""Replay the ten examples and eight self-hosted compiler cases from issue #25."""
import argparse
import hashlib
import json
from pathlib import Path
import resource
import statistics
import subprocess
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
    parser.add_argument("--only", choices=cases, nargs="+")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    host = args.host.resolve()
    report = dict(machine=machine(), host=identity(host), rounds=args.rounds,
                  source=frozen["source"], workloads={})
    with tempfile.TemporaryDirectory() as tmp:
        modules = args.modules.resolve() if args.modules else Path(tmp)
        inputs = {}
        for name in args.only or cases:
            module, example, expected = cases[name]
            checksum = frozen["modules"][module]
            if module not in inputs:
                inputs[module] = prepare(args.source, modules, module, checksum, not args.modules)
            rows = [measure(host, inputs[module], args.source, example, Path(tmp) / "output.wasm",
                            expected) for _ in range(args.rounds)]
            report["workloads"][name] = dict(input=checksum, output=expected, samples=rows)
            times = [r["wall_ms"] for r in rows]
            print(f"{name:24} {statistics.median(times):9.3f} ms median "
                  f"[{min(times):.3f}, {max(times):.3f}]", flush=True)
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()

"""Interleave previous release and bootstrapped Goose binaries on identical Wasm inputs."""

import argparse
import hashlib
import json
import platform
import resource
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / "build"
EXIT = '(import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))'
LOOP = """
    (local $i i64) (local $acc i64)
    (loop $L
      (local.set $acc (i64.add (local.get $acc) (local.get $i)))
      (local.set $i (i64.add (local.get $i) (i64.const 1)))
      (br_if $L (i64.lt_u (local.get $i) (i64.const {}))))
"""
FIB = """
  (func $fib (param $n i32) (result i32)
    (if (result i32) (i32.lt_s (local.get $n) (i32.const 2))
      (then (local.get $n))
      (else (i32.add (call $fib (i32.sub (local.get $n) (i32.const 1)))
                     (call $fib (i32.sub (local.get $n) (i32.const 2)))))))
"""
MEMORY = """
  (memory 1)
  (func (export "mem_bench") (result i32)
    (local $p i32) (local $i i32) (local $sum i32)
    (loop $P
      (local.set $i (i32.const 0))
      (loop $W
        (i32.store (local.get $i) (i32.add (local.get $i) (local.get $p)))
        (local.set $i (i32.add (local.get $i) (i32.const 4)))
        (br_if $W (i32.lt_u (local.get $i) (i32.const 65536))))
      (local.set $i (i32.const 0))
      (loop $R
        (local.set $sum (i32.add (local.get $sum) (i32.load (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 4)))
        (br_if $R (i32.lt_u (local.get $i) (i32.const 65536))))
      (local.set $p (i32.add (local.get $p) (i32.const 1)))
      (br_if $P (i32.lt_u (local.get $p) (i32.const 10))))
    (local.get $sum))
"""


def encode(tmp, name, body):
    src = tmp / f"{name}.wat"
    wasm = src.with_suffix(".wasm")
    src.write_text(f"(module {body})")
    subprocess.run([BUILD / "wtime-conformance", "encode", src, "-o", wasm], check=True)
    return wasm


def child_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (usage.ru_utime + usage.ru_stime) * 1000


def compare(name, commands, runs, status=0, expected=None, *, products=(), samples=None):
    times = [[] for _ in commands]
    cpu = [[] for _ in commands]
    for i in range(runs + 2):
        outputs = []
        for offset in range(len(commands)):
            j = (i + offset) % len(commands)
            if products:
                products[j].unlink(missing_ok=True)
            cpu_start = child_cpu()
            start = time.perf_counter_ns()
            r = subprocess.run(commands[j], capture_output=True, timeout=30)
            elapsed = (time.perf_counter_ns() - start) / 1e6
            if r.returncode != status or r.stderr or (expected is not None and r.stdout != expected):
                raise RuntimeError((commands[j], r.returncode, r.stdout, r.stderr))
            outputs.append(r.stdout)
            if i >= 2:
                times[j].append(elapsed)
                cpu[j].append(child_cpu() - cpu_start)
        if len(set(outputs)) > 1:
            raise RuntimeError((name, outputs))
    if samples is not None:
        samples[name] = [
            {"wall_ms": times[j], "cpu_ms": cpu[j], "status": status,
             "stdout_sha256": hashlib.sha256(outputs[0]).hexdigest(),
             "tool_bytes": Path(cmd[0]).stat().st_size,
             "tool_sha256": hashlib.sha256(Path(cmd[0]).read_bytes()).hexdigest(),
             "product_bytes": products[j].stat().st_size if products else None}
            for j, cmd in enumerate(commands)
        ]
    if not runs:
        print(f"{name}: verified", flush=True)
        return
    def medians(samples):
        values = list(map(statistics.median, samples))
        return "".join(f"{v:10.3f}" for v in values) + f"{values[1]/values[0]:7.2f}x"

    print(f"{name:20}{medians(times)}  {medians(cpu)}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("release", type=Path, help="directory with wtime-cli and wtime-aot")
    parser.add_argument("--report", type=Path, help="save raw paired samples and tool identities as JSON")
    parser.add_argument("--module", type=Path, default=BUILD / "wtime-cli.wasm")
    parser.add_argument("--before-build", type=Path, help="also measure an earlier Goose build directory")
    parser.add_argument("--installed-aot", type=Path,
                        help="use the single-file release compiler, including its launcher")
    parser.add_argument("--verify-only", action="store_true", help="check results without reporting timings")
    parser.add_argument("--runs", type=int, default=9)
    parser.add_argument("--only", choices=["cli", "aot"])
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    if args.installed_aot and args.before_build:
        parser.error("--before-build compares the two build trees and requires their internal compilers")
    if args.verify_only:
        args.runs = 0
    samples = {} if args.report else None
    builds = [BUILD]
    if args.before_build:
        builds.append(args.before_build)
    extra = "    Before" if args.before_build else ""
    if args.runs:
        print("Medians in ms. Ratios compare current Goose to previous.")
        print(f"{'Wall time':20}      previous     Goose{extra}   ratio    CPU previous     Goose{extra}   ratio")
    with tempfile.TemporaryDirectory() as d:
        tmp = Path(d)
        if args.only != "aot":
            loop = encode(tmp, "loop", '(func (export "sum_interp") (result i64)' +
                          LOOP.format(1000000) + '(local.get $acc))')
            fib = encode(tmp, "fib", FIB + '(func (export "fib26") (result i32) (call $fib (i32.const 26)))')
            mem = encode(tmp, "mem", MEMORY)
            for name, params, expected in [
                ("memory64", ["run", ROOT / "examples/memory64-table64.wasm", "memory_roundtrip"], b"I32(42)\n"),
                ("check", ["check", args.module], b"valid\n"),
                ("exports", ["exports", args.module], None),
                ("loop 1M", ["run", loop, "sum_interp"], b"I64(499999500000)\n"),
                ("fib(26)", ["run", fib, "fib26"], b"I32(121393)\n"),
                ("memory 10x64KiB", ["run", mem, "mem_bench"], b"I32(1074151424)\n"),
            ]:
                commands = [[args.release / "wtime-cli", *params]]
                for build in builds:
                    commands.append([build / "wtime-cli", *params])
                compare(name, commands, args.runs, expected=expected, samples=samples)
        if args.only != "cli":
            def native_loop(count):
                return encode(tmp, f"loop_{count}", EXIT + '(func (export "_start")' + LOOP.format(count)
                              + '(call $exit (i32.wrap_i64 (i64.rem_u (local.get $acc) (i64.const 100)))))')
            fib = encode(tmp, "native_fib", EXIT + FIB + '(func (export "_start")'
                         + '(call $exit (i32.rem_u (call $fib (i32.const 36)) (i32.const 100))))')
            # The original loop exits zero, as would a missing call to _start.
            # Exercise the same lowering with a nonzero result before timing.
            for name, wasm, status, runs in [
                ("loop control", native_loop(50000013), 78, 0),
                ("loop 50M", native_loop(50000000), 0, args.runs),
                ("fib(36)", fib, 52, args.runs),
            ]:
                outputs = [tmp / "previous"]
                options = [wasm, "--backend", "x64", "-o"]
                commands = [[args.release / "wtime-aot", *options, outputs[0]]]
                for idx, build in enumerate(builds):
                    outputs.append(tmp / f"goose-{idx}")
                    compiler = ([args.installed_aot] if args.installed_aot else
                                [build / "wtime-aot.elf", "--allow-files", "/", "--"])
                    commands.append([*compiler, *options, outputs[-1]])
                compare("compile " + name, commands, runs, expected=b"", products=outputs, samples=samples)
                if not args.installed_aot:
                    # The internal compiler relies on its launcher to set the mode.
                    for path in outputs[1:]:
                        path.chmod(0o700)
                compare("native " + name, [[path] for path in outputs], runs, status, b"", samples=samples)

    if args.report:
        report = {"platform": platform.platform(), "warmups": 2, "runs": args.runs,
                  "tools": ["main", "goose"] + (["before"] if args.before_build else []),
                  "installed_aot": bool(args.installed_aot), "cases": samples}
        if args.only != "aot":
            report["module_sha256"] = hashlib.sha256(args.module.read_bytes()).hexdigest()
        args.report.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()

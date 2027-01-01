"""Verify and time the six original AOT kernels with one or two Goose compilers."""
import argparse
import json
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

from benchmark_common import digest, identity, machine

FIXTURES = Path(__file__).resolve().parents[1] / "tests/fixtures/aot"
# Original inputs, argument, timed calls and frozen result hashes (docs/benchmarks.md).
KERNELS = {
    "graph_bfs": (1024, 500, "04aa4f2359a193ae"),
    "parser_hash": (4096, 2000, "0501be7dc7425cf0"),
    "image_filter": (4096, 500, "79b786ce0d4a3fc0"),
    "ecs_kernel": (2048, 500, "9f9dd941bb465bbb"),
    "matmul_f64": (64, 50, "d439b84aa68434e6"),
    "heapsort_i32": (2048, 25, "2fa61a2b53989045"),
}
# The same kernels in modules that are compiled in parallel.
PARALLEL = {"ecs_parallel" if name == "ecs_kernel" else name + "_parallel": name for name in KERNELS}


def parallel_module(root, name):
    # Keep the original exports, bodies and call indices. Additional unused
    # bodies and a custom section cross both parallel compilation thresholds.
    from check_x64_sparse import sec

    source = subprocess.check_output(["wasm2wat", FIXTURES / (name + ".wasm")], text=True)
    extra = "".join(f"(func (param i32) (result i32) (i32.add (local.get 0) (i32.const {i})))"
                    for i in range(24))
    wat, wasm = root / "parallel.wat", root / "parallel.wasm"
    wat.write_text(source.rstrip()[:-1] + extra + ")")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    return wasm


def build(command):
    start = time.perf_counter_ns()
    path = subprocess.check_output(command, timeout=300, text=True).strip()
    return Path(path), (time.perf_counter_ns() - start) / 1e6


def measure(tool, backend, args, driver, wasm, cache, arg, iters, expected):
    cache.mkdir(mode=0o700)
    command = [tool, "build", wasm, "--cache", cache, "--cdylib", "--backend", backend,
               "--target-cpu", args.target_cpu, "--jobs", str(args.jobs)]
    if backend == "c":
        command.extend(["--c-opt", "auto"])
    lib, cold = build(command)
    stamp, fingerprint = lib.stat().st_mtime_ns, digest(lib)
    again, hit = build(command)
    if again != lib or stamp != lib.stat().st_mtime_ns or fingerprint != digest(lib):
        raise ValueError(f"{wasm.stem} {backend} failed to reuse {lib}")
    run = [driver, lib, str(arg), str(iters)]
    if args.cpu is not None:
        run = ["taskset", "-c", str(args.cpu), *run]
    load, runtime, checksum = subprocess.check_output(run, text=True, timeout=60).split()
    if checksum != expected:
        raise ValueError(f"{tool} {wasm.stem} {backend} returned {checksum}, expected {expected}")
    return dict(cold_ms=cold, hit_ms=hit, load_ms=float(load), runtime_us=float(runtime),
                library_bytes=lib.stat().st_size, library_sha256=fingerprint)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--before", type=Path, help="interleave a previous Goose compiler")
    parser.add_argument("--backend", choices=["x64", "c", "both"], default="both")
    parser.add_argument("--target-cpu", default="native")
    parser.add_argument("--only", choices=[*KERNELS, *PARALLEL], nargs="+")
    parser.add_argument("--jobs", type=int, default=0, help="compiler workers, 0 for automatic")
    parser.add_argument("--cpu", type=int, help="pin execution only, leaving compiler workers unpinned")
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.jobs < 0 or (args.cpu is not None and args.cpu < 0):
        parser.error("--jobs and --cpu must be nonnegative")
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    tools = {"current": args.compiler.resolve()}
    if args.before:
        tools["before"] = args.before.resolve()
    backends = ["x64", "c"] if args.backend == "both" else [args.backend]
    report = dict(machine=machine(), target_cpu=args.target_cpu, rounds=args.rounds, jobs=args.jobs, cpu=args.cpu,
                  warmup_calls=20, tools={k: identity(p) for k, p in tools.items()}, kernels={})
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        driver = root / "driver"
        subprocess.run(["cc", "-O2", FIXTURES / "benchmark.c", "-ldl", "-o", driver], check=True)
        for name in args.only or KERNELS:
            parallel = name in PARALLEL
            arg, iters, expected = KERNELS[PARALLEL.get(name, name)]
            wasm = parallel_module(root, PARALLEL[name]) if parallel else FIXTURES / (name + ".wasm")
            samples = {}
            report["kernels"][name] = dict(wasm=digest(wasm), arg=arg, iterations=iters,
                                           checksum=expected, samples=samples)
            for backend in backends:
                for i in range(args.rounds):
                    for key in reversed(tools) if i % 2 else tools:
                        label = f"{key}-{backend}"
                        cache = root / f"{name}-{label}-{i}"
                        row = measure(tools[key], backend, args, driver, wasm,
                                      cache, arg, iters, expected)
                        samples.setdefault(label, []).append(row)
            for label, rows in samples.items():
                values = [r["runtime_us"] for r in rows]
                print(f"{name:14} {label:12} {statistics.median(values):9.3f} µs median "
                      f"[{min(values):.3f}, {max(values):.3f}] {expected}", flush=True)
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()

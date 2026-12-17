"""Replay the Rust release's complete AOT kernel set with both installed compilers."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import subprocess
import tempfile

# Match tools/wtime-aot/bench.py at 6946bfe6. Use its actual inputs,
# generator and ABI driver, including the 20-call warmup before re-prepare.
KERNELS = (
    ("graph_bfs", 1024, 500),
    ("parser_hash", 4096, 2000),
    ("image_filter", 4096, 500),
    ("ecs_kernel", 2048, 500),
    ("matmul_f64", 64, 50),
    ("heapsort_i32", 2048, 25),
)
OPTIONS = {"x64": [], "c": ["--c-opt", "auto"], "rust": ["--toolchain", "1.99.0"]}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check(args, tmp):
    directory = args.reference.resolve() / "tools/wtime-aot"
    suite = runpy.run_path(str(directory / "bench.py"))
    driver = tmp / "driver"
    source = tmp / "driver.c"
    source.write_text(suite["DRIVER_C"])
    subprocess.run(["cc", "-O2", source, "-ldl", "-o", driver], check=True)
    ecs = tmp / "ecs_kernel.wasm"
    ecs.write_bytes(suite["build_ecs_kernel_wasm"]())
    tools = {"main": args.oracle.resolve() if args.oracle else directory / "target/release/wtime-aot", "goose": args.compiler.resolve()}
    results = {"tools": {name: digest(path) for name, path in tools.items()}, "kernels": {}}
    failures = []
    for name, arg, iters in KERNELS:
        wasm = ecs if name == "ecs_kernel" else directory / "fixtures" / (name + ".wasm")
        kernel = {"wasm": digest(wasm), "outputs": {}}
        results["kernels"][name] = kernel
        expected = None
        for backend, options in OPTIONS.items():
            for producer, tool in tools.items():
                key = f"{producer}-{backend}"
                cache = tmp / f"{name}-{key}"
                cache.mkdir(mode=0o700)
                argv = [tool, "build", wasm, "--cache", cache, "--cdylib", "--backend", backend,
                        "--target-cpu", "native", "--jobs", "0", *options]
                try:
                    output = subprocess.check_output(argv, text=True, timeout=300)
                    lib = Path(output.strip())
                    fingerprint = digest(lib)
                    stamp = lib.stat().st_mtime_ns
                    hit = subprocess.check_output(argv, text=True, timeout=300)
                    if hit != output or fingerprint != digest(lib) or lib.stat().st_mtime_ns != stamp:
                        raise ValueError(f"{key} did not reuse the compiled library")
                    cmd = [str(driver), str(lib), "prepare", "run", str(arg), str(iters), "20"]
                    _, checksum = suite["run_kernel_driver"](cmd)
                    if expected is None:
                        expected = checksum
                    if checksum != expected:
                        raise ValueError(f"{key} returned {checksum}, expected {expected}")
                    kernel["outputs"][key] = checksum
                except (OSError, ValueError, subprocess.SubprocessError) as error:
                    failures.append(f"{name} {key} {error}")
                    print(failures[-1], flush=True)
        print(f"{name} {len(kernel['outputs'])}/6 verified builds and cache hits, hash {expected}", flush=True)
    if args.report:
        args.report.write_text(json.dumps({**results, "failures": failures}, indent=2) + "\n")
    if failures:
        raise SystemExit(f"{len(failures)} build, cache or execution failures")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, help="Override the reference release binary")
    parser.add_argument("--compiler", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--report", type=Path)
    opts = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        check(opts, Path(work))

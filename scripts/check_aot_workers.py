"""Compile a large module on several threads: same output, and more than one CPU at work."""
import argparse
import hashlib
import os
from pathlib import Path
import resource
import subprocess
import sys
import tempfile
import time


def compile_module(aot, module, out, backend, jobs):
    """Return the output's hash, the elapsed time and the CPU time."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    subprocess.run([aot, module, "--backend", backend, "--jobs", str(jobs), "-o", out], check=True)
    wall = time.perf_counter() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime
    return hashlib.sha256(out.read_bytes()).hexdigest(), wall, cpu


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, required=True)
    parser.add_argument("--module", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    aot = args.aot.resolve()
    cpus = os.cpu_count() or 1
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "out"
        # Only the Linux compilers make x64 programs.
        for backend in ("aarch64", "aarch64-macos" if sys.platform == "darwin" else "x64"):
            expected = None
            for jobs in (1, 2, 3, 4, 8):
                runs = [compile_module(aot, args.module, out, backend, jobs) for _ in range(args.rounds)]
                hashes = {run[0] for run in runs}
                expected = expected or hashes
                assert len(hashes) == 1 and hashes == expected, (backend, jobs, hashes, expected)
                wall = min(run[1] for run in runs)
                busy = max(run[2] / run[1] for run in runs)
                print(f"{backend} --jobs {jobs}: {wall * 1000:.0f} ms, {busy:.1f} CPUs", flush=True)
                # Falling back to one thread gives the same output, so look at the CPU time too.
                assert min(jobs, cpus) == 1 or busy > 1.2, (backend, jobs, runs)
    print("ok aot_workers")


if __name__ == "__main__":
    main()

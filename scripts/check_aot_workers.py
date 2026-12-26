"""Compile a large module on several threads: same output, and more than one CPU at work."""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

if os.name == "nt":
    import ctypes
    from ctypes import wintypes
else:
    import resource


def cpu_time(process):
    """Return the CPU time of the finished process, on Unix that of all processes up to it."""
    if os.name != "nt":
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        return usage.ru_utime + usage.ru_stime
    times = [wintypes.FILETIME() for _ in range(4)]
    handle = wintypes.HANDLE(int(process._handle))
    if not ctypes.windll.kernel32.GetProcessTimes(handle, *map(ctypes.byref, times)):
        raise ctypes.WinError()
    return sum((t.dwHighDateTime << 32) + t.dwLowDateTime for t in times[2:]) / 1e7


def compile_module(aot, module, out, backend, jobs):
    """Return the output's hash, the elapsed time and the CPU time."""
    before = 0 if os.name == "nt" else cpu_time(None)
    start = time.perf_counter()
    process = subprocess.Popen([aot, module, "--backend", backend, "--jobs", str(jobs), "-o", out])
    assert process.wait() == 0, (backend, jobs, process.returncode)
    wall = time.perf_counter() - start
    return hashlib.sha256(out.read_bytes()).hexdigest(), wall, cpu_time(process) - before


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
        for backend in ("aarch64", "x64" if sys.platform == "linux" else "aarch64-macos"):
            expected = None
            for jobs in (1, 2, 3, 4, 8):
                runs = []
                # A busy machine may leave the threads less than one CPU for a while. One thread never gets more.
                while len(runs) < args.rounds or min(jobs, cpus) > 1 and len(runs) < 8 * args.rounds and max(run[2] / run[1] for run in runs) <= 1.2:
                    runs.append(compile_module(aot, args.module, out, backend, jobs))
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

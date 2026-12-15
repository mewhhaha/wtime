#!/usr/bin/env python3
"""Exercise the Linux x64 shutdown listener with real process signals."""
import argparse
from pathlib import Path
import re
import select
import signal
import subprocess
import tempfile

import build
from test import build_linux_test


def mask(pid):
    fields = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
    return int(fields["SigBlk"], 16), int(fields["SigCgt"], 16)


def check_shutdown(exe, inherited):
    original = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT} if inherited else set())
    try:
        proc = subprocess.Popen([exe, "--"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE)
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, original)
    with proc as p:
        try:
            bits = (1 << (signal.SIGINT - 1)) | (1 << (signal.SIGTERM - 1))
            for stage, sig in [("initial", None), ("listeners", signal.SIGTERM),
                               ("again", signal.SIGINT), ("restored", None),
                               ("reinstalled", signal.SIGTERM), ("done", None)]:
                if not select.select([p.stdout], [], [], 5)[0]:
                    raise AssertionError(f"shutdown test stuck at {stage}")
                actual = p.stdout.readline()
                if actual != (stage + "\n").encode():
                    raise AssertionError((stage, actual, p.poll(), p.stderr.read() if p.poll() is not None else b""))
                current = mask(p.pid)
                if stage == "initial":
                    before = current
                    if inherited and not before[0] & (1 << (signal.SIGINT - 1)):
                        raise AssertionError("child did not inherit blocked SIGINT")
                    opened = set(Path(f"/proc/{p.pid}/fd").iterdir())
                elif sig is None and set(Path(f"/proc/{p.pid}/fd").iterdir()) != opened:
                    raise AssertionError(f"descriptor mismatch at {stage}")
                if current != (before[0] | (bits if sig else 0), before[1]):
                    raise AssertionError((stage, before, current))
                if sig:
                    p.send_signal(sig)
                p.stdin.write(b"!")
                p.stdin.flush()
            if p.wait(timeout=5) != 0:
                raise AssertionError((p.returncode, p.stderr.read()))
            diagnostic = p.stderr.read()
            if not re.fullmatch(rb"goose runtime error: assertion failed \(line [0-9]+\)\n", diagnostic):
                raise AssertionError(f"expected only the first callback to fail, got {diagnostic!r}")
        finally:
            if p.poll() is None:
                p.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", nargs="?", type=Path, help="Rust checkout at 2fe6f48")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    if args.reference:
        rust = subprocess.check_output(
            ["cargo", "test", "--locked", "--lib", "shutdown_signal::tests::"],
            cwd=args.reference / "tools/wtime-wasi-host", text=True,
        )
        if "4 passed; 0 failed; 0 ignored;" not in rust:
            raise AssertionError(rust)
        print("All four Rust shutdown tests passed")
    with tempfile.TemporaryDirectory() as directory:
        exe = build_linux_test(Path(directory), "shutdown", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
        for inherited in (False, True):
            check_shutdown(exe, inherited)
    print("Goose shutdown flags, callback assertion recovery, reentrancy, SIGTERM, SIGINT, reinstall, "
          "descriptor cleanup and mask restoration passed")


if __name__ == "__main__":
    main()

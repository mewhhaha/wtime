#!/usr/bin/env python3
"""Replay the Rust runtime's integer, SIMD and memory fixtures on Linux x64."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_linux_test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    tests = subprocess.run(
        ["cargo", "test", "--locked", "--test", "performance", "--all-features", "--",
         "p025::", "p026::", "p027::", "p028::", "p063::"], cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    print(tests.stdout, end="")
    if "29 passed; 0 failed; 0 ignored;" not in tests.stdout:
        raise AssertionError("unexpected number of Rust memory tests")
    cancel = subprocess.run(
        ["cargo", "test", "--locked", "--lib", "t046_cancel_during_bulk_after_committed_first_chunk"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    print(cancel.stdout, end="")
    if "1 passed; 0 failed; 0 ignored;" not in cancel.stdout:
        raise AssertionError("missing Rust cancellation test")
    fixtures = root / "tests/fixtures"
    with tempfile.TemporaryDirectory() as directory:
        exe = build_linux_test(Path(directory), "memory_api", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
        subprocess.run([exe, "--allow-files", fixtures, "--", fixtures], timeout=90, check=True)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Replay the Rust runtime's integer, SIMD and memory fixtures on Linux x64."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_linux_test, build_test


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
    library = subprocess.run(
        ["cargo", "test", "--locked", "--lib", "--", "linear::tests::",
         "t046_cancel_during_bulk_after_committed_first_chunk"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    print(library.stdout, end="")
    if ("13 passed; 0 failed; 0 ignored;" not in library.stdout
            or library.stdout.count("test linear::tests::") != 12):
        raise AssertionError("unexpected Rust linear memory or cancellation test count")
    fixtures = root / "tests/fixtures"
    with tempfile.TemporaryDirectory() as directory:
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        linear = build_test(Path(directory), "linear", goosew, bootstrap)
        subprocess.run([linear, "--"], timeout=30, check=True)
        exe = build_linux_test(Path(directory), "memory_api", goosew, bootstrap, memory_views=True)
        subprocess.run([exe, "--allow-files", fixtures, "--", fixtures], timeout=90, check=True)


if __name__ == "__main__":
    main()

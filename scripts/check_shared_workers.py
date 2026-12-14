#!/usr/bin/env python3
"""Run the original shared-memory tests and their Linux x64 Goose counterparts."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_linux_test


ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust checkout at 2fe6f48")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve()
    result = subprocess.run(
        ["cargo", "test", "--locked", "-p", "wtime-runtime", "--all-features", "--lib", "--",
         "shared_memory::tests::", "shared_store_tests::t134", "aggregate_budget_tests::t037",
         "cancellation_tests::t045_"],
        cwd=root, stdout=subprocess.PIPE, text=True, check=True,
    )
    print(result.stdout, end="")
    if "12 passed; 0 failed; 0 ignored;" not in result.stdout:
        raise AssertionError("unexpected number of Rust shared-memory tests")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        module = tmp / "shared-workers.wasm"
        direct = tmp / "direct_call.wasm"
        direct.write_bytes((root / "crates/wtime-runtime/tests/fixtures/performance/p064/direct_call.wasm").read_bytes())
        fixture = ROOT / "tests/fixtures/interactions/shared-workers.wat"
        subprocess.run([root / "target/debug/wtime-conformance", "encode", fixture, "-o", module], check=True)
        exe = build_linux_test(tmp, "shared_workers", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
        # A stalled rendezvous must fail the test even if a worker exits early.
        subprocess.run([exe, "--allow-files", tmp, "--", module, direct], timeout=90, check=True)


if __name__ == "__main__":
    main()

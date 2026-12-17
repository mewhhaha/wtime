#!/usr/bin/env python3
"""Replay the Rust core and exception tests using their original Wasm fixtures."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    for name, count, features in (("core", 10, []), ("exceptions", 5, []),
                                  ("exception_root_safety", 1, []),
                                  ("exception_root_safety", 2, ["--all-features"]),
                                  ("lib", 2, ["p017_"]),
                                  ("performance", 3, ["p017::"]),
                                  ("performance", 4, ["p020::"]),
                                  ("performance", 8, ["--all-features", "p022::"]),
                                  ("performance", 5, ["p023::"]),
                                  ("performance", 5, ["--all-features", "p023::"])):
        target = ["--lib"] if name == "lib" else ["--test", name]
        p = subprocess.run(["cargo", "test", "--locked", *target, *features], cwd=root,
                           stdout=subprocess.PIPE, text=True)
        print(p.stdout, end="", flush=True)
        p.check_returncode()
        if f"{count} passed; 0 failed; 0 ignored;" not in p.stdout:
            raise AssertionError(f"unexpected number of Rust cases in {name}")
    with tempfile.TemporaryDirectory() as directory:
        exe = build_test(Path(directory), "core_api", build.find_goosew(args.goosew),
                         build.find_prev_wtime_aot(args.wtime_aot))
        subprocess.run([exe, "--allow-files", "/", "--", root / "tests/fixtures", root / "examples"],
                       timeout=60, check=True)


if __name__ == "__main__":
    main()

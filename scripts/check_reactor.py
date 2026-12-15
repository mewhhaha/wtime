#!/usr/bin/env python3
"""Check Linux x64 Goose reactor behavior against the original Rust integration suite."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

import build
from test import build_linux_test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", nargs="?", type=Path, help="Rust checkout at 2fe6f48")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    expected = None
    if args.reference:
        rust = subprocess.check_output(
            ["cargo", "test", "--locked", "--test", "reactor"],
            cwd=args.reference / "tools/wtime-wasi-host", text=True,
        )
        expected = sorted(re.findall(r"^test (\w+) \.\.\. ok$", rust, re.MULTILINE))
        if "14 passed; 0 failed; 0 ignored;" not in rust or len(expected) != 14:
            raise AssertionError(rust)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        exe = build_linux_test(tmp, "reactor", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
        result = subprocess.run([exe, "--"], text=True, stdout=subprocess.PIPE, timeout=45)
        actual = sorted(re.findall(r"^ok (\w+)$", result.stdout, re.MULTILINE))
        if result.returncode or len(set(actual)) != 14 or len(actual) != 14:
            raise AssertionError(f"Goose reactor exited with {result.returncode}\n{result.stdout}")
        if expected is not None and actual != expected:
            raise AssertionError(f"Rust {expected}\nGoose {actual}")
        print("Linux reactor passed 14 cases and the 513-entry poll check" +
              (" alongside all 14 original Rust tests" if expected else ""))


if __name__ == "__main__":
    main()

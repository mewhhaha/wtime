#!/usr/bin/env python3
"""Replay the Rust x64 CLI integration suite against the Goose launcher on Linux."""

import argparse
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust wtime checkout at 2fe6f48")
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("x64_cli.rs requires Linux x86-64")
    root = args.reference.resolve() / "tools/wtime-aot"
    launcher = args.aot.resolve(strict=True)
    # First execute the original suite with Cargo's binary. Retain the
    # matching Rust library as the independent profile format reader.
    build = subprocess.run(
        ["cargo", "test", "--locked", "--test", "x64_cli", "--no-run", "--message-format=json"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    artifacts = [json.loads(line) for line in build.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in artifacts if a["reason"] == "compiler-artifact"}
    library = next(Path(p) for p in targets["wtime_aot"]["filenames"] if p.endswith(".rlib"))
    runner = targets["x64_cli"]["executable"]
    print("Rust reference", flush=True)
    subprocess.run([runner, "--test-threads=1"], cwd=root, check=True, timeout=120)
    with tempfile.TemporaryDirectory() as tmp:
        replay = Path(tmp) / "x64_cli"
        subprocess.run(
            ["rustc", "--edition=2024", "--test", "tests/x64_cli.rs",
             "-L", f"dependency={library.parent}", "--extern", f"wtime_aot={library}", "-o", replay],
            env={**os.environ, "CARGO_BIN_EXE_wtime-aot": str(launcher)}, cwd=root, check=True,
        )
        print("Goose launcher", flush=True)
        return subprocess.run([replay, "--test-threads=1"], cwd=root, timeout=120).returncode


if __name__ == "__main__":
    raise SystemExit(main())

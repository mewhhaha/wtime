#!/usr/bin/env python3
"""Replay the Rust x64 CLI integration suite against the Goose launcher on Linux."""

import argparse
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile


def replay_arm(source):
    """Replay the clock policy and two cross-compiled cases on ARM64."""
    start = source.index("fn standalone_x64_clock_policy()")
    end = source.index("#[test]", start)
    clock = source[start:end]
    if clock.count('["--backend", "x64"]') != 1 or clock.count("Command::new(&exe)") != 2:
        raise RuntimeError("Unexpected clock policy test")
    clock = clock.replace('["--backend", "x64"]', '["--backend", "aarch64"]')
    clock = clock.replace('Command::new(&exe)', 'Command::new(env!("WTIME_QEMU")).arg(&exe)')
    # Rust's ARM64 emitter accepts --timing-json but does not publish
    # the file. Preserve the clock checks and report this difference.
    if clock.count("assert!(timing.is_file());") != 1:
        raise RuntimeError("Unexpected timing sidecar assertion")
    clock = clock.replace("assert!(timing.is_file());",
                          'eprintln!("ARM64 timing JSON present = {}", timing.is_file());')
    source = source[:start] + clock + source[end:]
    replacements = (
        ('Command::new(&exe_x64)', 'Command::new(env!("WTIME_QEMU")).arg(&exe_a64)', 3),
        ('let mut child = Command::new(&binary)', 'let mut child = Command::new(env!("WTIME_QEMU")).arg(&binary_a64)', 1),
        ('.arg(&reent_exe)\n        .args(["--backend", "x64"])',
         '.arg(&reent_exe)\n        .args(["--backend", "aarch64"])', 1),
        ('Command::new(&reent_exe)', 'Command::new(env!("WTIME_QEMU")).arg(&reent_exe)', 1),
    )
    for old, new, count in replacements:
        if source.count(old) != count:
            raise RuntimeError(f"Unexpected execution count for {old}")
        source = source.replace(old, new)
    return source


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust wtime checkout at 2fe6f48")
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--qemu", help="also replay three standalone cases with qemu-aarch64")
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
        status = subprocess.run([replay, "--test-threads=1"], cwd=root, timeout=120).returncode
        if status or not args.qemu:
            return status
        source = Path(tmp) / "arm_cli.rs"
        source.write_text(replay_arm((root / "tests/x64_cli.rs").read_text()))
        for label, compiler in (("Rust", targets["wtime-aot"]["executable"]), ("Goose", launcher)):
            print(label, "AArch64 standalone replay", flush=True)
            subprocess.run(
                ["rustc", "--edition=2024", "--test", source, "-L", f"dependency={library.parent}",
                 "--extern", f"wtime_aot={library}", "-o", replay],
                env={**os.environ, "CARGO_BIN_EXE_wtime-aot": str(compiler), "WTIME_QEMU": args.qemu},
                cwd=root, check=True,
            )
            result = subprocess.run(
                [replay, "--test-threads=1", "--nocapture", "standalone_goose_os_search", "standalone_x64_goose_remove",
                 "standalone_x64_clock_policy"],
                cwd=root, timeout=120, stdout=subprocess.PIPE,
            )
            print(result.stdout.decode(), flush=True)
            if result.returncode or b"3 passed; 0 failed; 0 ignored" not in result.stdout:
                return 1
        return 0


if __name__ == "__main__":
    raise SystemExit(main())

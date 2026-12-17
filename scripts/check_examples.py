#!/usr/bin/env python3
"""Build and run the core embedding examples, optionally comparing Rust main."""
import argparse
from pathlib import Path
import subprocess

import build

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path)
    parser.add_argument("--out-dir", type=Path, default=ROOT / "build")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    goosew = build.find_goosew(args.goosew)
    bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
    out = args.out_dir.resolve() / "examples"
    out.mkdir(parents=True, exist_ok=True)
    guest = out / "suspension.wasm"
    subprocess.run([out.parent / "wtime-conformance", "encode", ROOT / "examples/suspension.wat",
                    "-o", guest], check=True)
    if args.reference:
        original = args.reference / "crates/wtime-runtime/examples/suspension.wasm"
        if guest.read_bytes() != original.read_bytes():
            raise AssertionError("suspension fixture differs from Rust")
    for name in ("embedding", "suspension"):
        wasm = out / f"{name}.host.wasm"
        exe = out / name
        build.build_host(goosew, ["--target", "wasm-direct", "--wasm-memory64", "--wasm-max-pages",
                                  "262144", "-O2", "-o", str(wasm)],
                         str(ROOT / "examples" / f"{name}.goose"), linux=False)
        subprocess.run([bootstrap, wasm, "--backend", "x64", "-o", exe], check=True)
        exe.chmod(0o755)
        command = [exe] if name == "embedding" else [exe, "--allow-files", out, "--", guest]
        result = subprocess.check_output(command, timeout=10)
        if args.reference:
            expected = subprocess.check_output(
                ["cargo", "run", "--quiet", "--locked", "-p", "wtime-runtime", "--example", name],
                cwd=args.reference)
            if result != expected:
                raise AssertionError((name, result, expected))
        print(result.decode(), end="")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Build and run the core embedding examples."""
import argparse
import hashlib
from pathlib import Path
import subprocess

import build

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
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
    assert hashlib.sha256(guest.read_bytes()).hexdigest() == "468832dbb3e8083aafc5b27f7c0a142904cef4272d4c86fc6e0bc9997f68f431"
    for name in ("embedding", "suspension"):
        wasm = out / f"{name}.host.wasm"
        exe = out / name
        build.build_host(goosew, ["--target", "wasm-direct", "--wasm-memory64", "--wasm-fixed-regions", "--wasm-max-pages",
                                  "262144", "-O2", "-o", str(wasm)],
                         str(ROOT / "examples" / f"{name}.goose"), linux=False)
        subprocess.run([bootstrap, wasm, "--backend", "x64", "-o", exe], check=True)
        exe.chmod(0o755)
        command = [exe] if name == "embedding" else [exe, "--allow-files", out, "--", guest]
        result = subprocess.check_output(command, timeout=10)
        expected = b"20 + 22 = 42\n" if name == "embedding" else b"suspended with 7; resumed with 9\n"
        assert result == expected, (name, result)
        print(result.decode(), end="")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Replay the Rust direct-host workloads and compare guest output, including generated Wasm."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile


def run(host, module, case, root, output, timeout):
    output.unlink(missing_ok=True)
    argv = [host, module]
    if "arguments" in case:
        arguments = case["arguments"].copy()
        # The benchmark discards the compiled module. Capture it at the
        # same path on both runs so a successful exit alone cannot pass.
        assert arguments[-2:] == ["-o", "/dev/null"]
        arguments[-1] = str(output)
        argv.extend(["--", *arguments])
    result = subprocess.run(argv, cwd=root, input=b"", capture_output=True, timeout=timeout)
    if result.returncode:
        raise ValueError(f"{host} exited {result.returncode}: {result.stderr[:500]!r}")
    wasm = b""
    if "arguments" in case:
        wasm = output.read_bytes()
        if not wasm.startswith(b"\x00asm\x01\x00\x00\x00"):
            raise ValueError(f"{host} did not emit a core Wasm module")
    return result.stdout, result.stderr, wasm


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path, help="Rust wtime checkout with a release wtime-goose")
    parser.add_argument("source", type=Path, help="goose-to-wasm checkout containing examples and stdlib")
    parser.add_argument("--modules", type=Path, help="directory with prepared Wasm files, default SOURCE/build/cmp")
    parser.add_argument("--host", type=Path, default=Path("build/wtime-goose"))
    parser.add_argument("--only", nargs="+", help="run the named cases")
    parser.add_argument("--timeout", type=int, default=7200, help="seconds allowed per process")
    args = parser.parse_args()
    tool = args.rust.resolve() / "tools/wtime-goose"
    root = args.source.resolve()
    modules = args.modules.resolve() if args.modules else root / "build/cmp"
    cases = []
    for suite in ("examples", "compiler"):
        cases.extend(json.loads((tool / "cases" / f"{suite}.json").read_text()))
    if args.only:
        unknown = set(args.only) - {case["name"] for case in cases}
        if unknown:
            parser.error(f"unknown cases {sorted(unknown)}")
        cases = [case for case in cases if case["name"] in args.only]
    passed = 0
    with tempfile.TemporaryDirectory() as td:
        for case in cases:
            name = case["name"]
            module = modules / Path(case["module"]).name
            output = Path(td).resolve() / "output.wasm"
            print(f"{name} ({module.name})", flush=True)
            try:
                reference = run(tool / "target/release/wtime-goose", module, case, root, output, args.timeout)
                if "expected" in case:
                    expected = root / "examples/expected" / Path(case["expected"]).name
                    if reference[0] != expected.read_bytes():
                        raise ValueError("Rust output differs from expected file")
                actual = run(args.host.resolve(), module, case, root, output, args.timeout)
                for label, before, after in zip(("stdout", "stderr", "wasm"), reference, actual):
                    if before != after:
                        at = next((i for i, (a, b) in enumerate(zip(before, after)) if a != b),
                                  min(len(before), len(after)))
                        raise ValueError(f"{label} differs at byte {at}: {before[at:at+32]!r} vs {after[at:at+32]!r}")
                print(f"  PASS sha256={hashlib.sha256(actual[2] or actual[0]).hexdigest()}", flush=True)
                passed += 1
            except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
                print(f"  FAIL {exc}", flush=True)
    print(f"Matched {passed}/{len(cases)} direct workloads")
    if passed != len(cases):
        raise SystemExit(1)


if __name__ == "__main__":
    main()

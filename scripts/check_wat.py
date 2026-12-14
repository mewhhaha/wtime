#!/usr/bin/env python3
"""Replay v0.15.0's annotation tests and compare both conformance encoders."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


def annotations(root, target, tmp):
    build = subprocess.run(
        ["cargo", "test", "--locked", "-p", "wtime-conformance", "--test", "annotations",
         "--no-run", "--message-format=json"],
        cwd=root, stdout=subprocess.PIPE, text=True, check=True,
    )
    artifacts = [json.loads(line) for line in build.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in artifacts if a["reason"] == "compiler-artifact"}
    library = next(Path(p) for p in targets["wtime_runtime"]["filenames"] if p.endswith(".rlib"))
    subprocess.run([targets["annotations"]["executable"]], cwd=root, check=True, timeout=30)
    # Keep Rust's own decoder, validator and runtime for the compile and invocation assertions.
    replay = tmp / "annotations"
    subprocess.run(
        ["rustc", "--edition=2024", "--test", "tests/annotations.rs", "-L", f"dependency={library.parent}",
         "--extern", f"wtime_runtime={library}", "-o", replay],
        cwd=root, env={**os.environ, "CARGO_BIN_EXE_wtime-conformance": str(target)}, check=True,
    )
    subprocess.run([replay], cwd=root, check=True, timeout=30)
    return Path(targets["wtime-conformance"]["executable"])


def inputs(root):
    annotation = (root / "tests/annotations.rs").read_text()
    cli = (root / "src/cli.rs").read_text()
    originals = re.findall(r'r#"(.*?)"#', annotation, re.S)
    compact = re.findall(r'r#"(.*?)"#', cli.split("fn t089_case_01()")[1], re.S)
    if len(originals) != 3 or len(compact) != 6 or 'std::fs::write(&wat, "(module)")' not in cli:
        raise RuntimeError("Unexpected Rust WAT fixtures")
    yield "(module)"
    yield from originals
    yield from compact
    # Compare the *encoder* outcome. Some malformed binaries (including
    # duplicate starts) must be emitted for the decoder to reject later.
    cases = Path(__file__).resolve().parents[1] / "tests/fixtures/conformance/encoder-cases.txt"
    yield from cases.read_text().splitlines()
    # Deliberately put fields out of section order. Empty anchors still have a position.
    sections = "type import func table memory tag global export start elem code data".split()
    fields = [f'(@custom "{key}" ({side} {key}) "a" "\\ff\\00")'
              for key in reversed(sections) for side in ("after", "before")]
    yield '(module (@custom "begin" (before first)) ' + " ".join(fields) + ' (func) (@custom "end" (after last)))'
    yield from [
        '(module $foo (@name "demo") (func $a (@name "xxx") call $a))',
        '(module $bar (func $a) (@custom "name" "test"))',
        '(module (@name "♥") (memory (@name "mem") 1) (global (@name "glob") i32 (i32.const 1)))',
        '(module (@custom "a") (@custom "b") (@custom "a" "\\02"))',
        '(module (type $a (struct (field $f i32) (field (@name "x") i32))))',
        '(module (type $sig (func (param $a i32))) (func (type $sig) (local $v i32)))',
        '(module (tag $a (param $p i32)))',
        '(module (func (param i32 i32) (param (@name "p") f32) (local (@name "t") i32)))',
        '(module (func $f (param $p i32) (param $x f32) (local $a f32) local.get $p drop))',
        '(module (import "foo" "bar" (func $f (param $p i32))))',
        '(module (func $foo block $l (@name "fred") end))',
        '(module (func (block $l (@name "hello")) (loop (@name "bob"))))',
        '(module (func $foo (if $x (block $y (result i32) i32.const 0) (then))))',
        '(module (func $f (type 100) (local $x i32)))',
        '(module (@future (nested (@custom "not emitted"))) (func))',
        '(module (@custom "c" (before abc)))',
        '(module (@custom))',
        '(module (@name))',
        '(module (@custom "λ" 7))',
        '(module (@custom "c" (before)))',
        '(module (@custom "c" (bogus tag)))',
        '(module (@custom "c" (before last)))',
        '(module (@custom "c" (after type) abc))',
        '(module (@custom "\\ff"))',
        '(module (@name "a") (@name "b"))',
        '(module (func (param (@name "p") i32 i32)))',
        '(module (func (param $p i32 i32)))',
        '(module (func (local $a)))',
        '(module (func (local $x i32) (local $x i32)))',
        '(module (comment))',
        '(module quote "(memory 0 (pagesize 3))")',
        '(module (func)) (module)',
        '(module\n  (func)\n',
        '(module\n  (import "m" (item "abc")\n ))',
        '(module $f) ;; comment\n)',
        '',
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust checkout at 2fe6f48")
    parser.add_argument("--target", type=Path, default=Path("build/wtime-conformance"))
    args = parser.parse_args()
    root = args.reference.resolve() / "tools/wtime-conformance"
    target = args.target.resolve(strict=True)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        oracle = annotations(root, target, tmp)
        wat = tmp / "input.wat"
        wasm = tmp / "output.wasm"

        def encode(encoder):
            wasm.unlink(missing_ok=True)
            result = subprocess.run([encoder, "encode", wat, "-o", wasm], capture_output=True, timeout=10)
            return result.returncode, result.stdout, result.stderr, wasm.read_bytes() if wasm.exists() else None

        passed = failed = 0
        for source in inputs(root):
            wat.write_text(source)
            expected = encode(oracle)
            actual = encode(target)
            if actual != expected:
                raise AssertionError(f"{source!r}\nRust {expected}\nGoose {actual}")
            if expected[0]:
                failed += 1
            else:
                passed += 1
        print(f"Matched {passed} encoded modules and {failed} rejections, including output files and diagnostics")


if __name__ == "__main__":
    main()

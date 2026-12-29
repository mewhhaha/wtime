#!/usr/bin/env python3
"""Verify WAT acceptance, rejection and exact binary encodings."""

import argparse
import json
import gzip
from hashlib import sha256
from pathlib import Path
import subprocess
import tempfile


FIXTURE = Path(__file__).resolve().parents[1] / "tests/fixtures/conformance/encodings.json.gz"


def inputs():
    # Compare the *encoder* outcome. Some malformed binaries (including
    # duplicate starts) must be emitted for the decoder to reject later.
    cases = Path(__file__).resolve().parents[1] / "tests/fixtures/conformance/encoder-cases.txt"
    yield from cases.read_text().splitlines()
    # Offsets include the locals vector and any folded condition operands.
    # The function index also includes imports.
    yield r'''(module (import "m" "f" (func))
        (func (local i64 i64 i32)
          (@metadata.code.branch_hint "\01") (if (i32.const 1) (then nop))
          block i32.const 0 (@metadata.code.branch_hint "\00") br_if 0 end)
        (func nop)
        (func i32.const 1 (@metadata.code.branch_hint "\01") if end))'''
    hint = r'(@metadata.code.branch_hint "\00")'
    yield f"(module (func {hint}))"
    yield f"(module (func {hint} {hint} nop))"
    yield r'(module (func (@metadata.code.branch_hint "\02") nop))'
    yield r'(module (func (@metadata.code.branch_hint) nop))'
    yield r'(module (func (@metadata.code.branch_hint "\00" "b") nop))'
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


def check_data_names(target, wat, wasm):
    # A string starting with '$' is still arbitrary bytes, even when
    # repeated or when a later data segment has the same identifier.
    wat.write_text(r'(module (data "$\ff") (data "\24\ff"))')
    subprocess.run([target, "encode", wat, "-o", wasm], check=True)
    # Two passive segments, with no synthesized name section.
    assert wasm.read_bytes() == bytes.fromhex("0061736d01000000 0b09 02 010224ff 010224ff")

    wat.write_text('''(module (memory 1) (data "$x") (data $x "A")
      (func (export "run") (result i32)
        (memory.init $x (i32.const 0) (i32.const 0) (i32.const 1))
        (i32.load8_u (i32.const 0))))''')
    subprocess.run([target, "encode", wat, "-o", wasm], check=True)
    named = wasm.read_bytes()
    wat.write_text(wat.read_text().replace("memory.init $x", "memory.init 1"))
    subprocess.run([target, "encode", wat, "-o", wasm], check=True)
    assert wasm.read_bytes() == named

    wat.write_text('(module (data $x "a") (data $x "b"))')
    result = subprocess.run([target, "encode", wat, "-o", wasm], capture_output=True)
    assert result.returncode and b"duplicate data identifier" in result.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", type=Path, default=Path("build/wtime-conformance"))
    args = parser.parse_args()
    recorded = json.loads(gzip.decompress(FIXTURE.read_bytes()))
    generated = iter(inputs())
    with tempfile.TemporaryDirectory() as directory:
        wat = Path(directory) / "input.wat"
        wasm = wat.with_suffix(".wasm")
        check_data_names(args.target, wat, wasm)
        for key, source, status, stdout, stderr, digest in recorded:
            wat.write_text(next(generated) if source is None else source)
            wasm.unlink(missing_ok=True)
            result = subprocess.run([args.target, "encode", wat, "-o", wasm], capture_output=True, timeout=10)
            actual = (result.returncode, result.stdout.decode(), result.stderr.decode().replace(directory, "<tmp>"),
                      sha256(wasm.read_bytes()).hexdigest() if wasm.exists() else None)
            assert actual == (status, stdout, stderr, digest), (key, actual)
    assert next(generated, None) is None and len(recorded) == 436
    print(f"Matched {len(recorded)} WAT encodings and rejections")


if __name__ == "__main__":
    main()

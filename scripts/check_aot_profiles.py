#!/usr/bin/env python3
"""Train each x64 compiler and consume its profile with both compilers."""

import argparse
from hashlib import sha256
from pathlib import Path
import struct
import subprocess
import tempfile


PROGRAM = """(module
  (type $t (func (param i32) (result i32)))
  (import "env" "bench_input" (func $input (result i64)))
  (import "goose" "print_i64" (func $print (param i64)))
  (table 5 funcref)
  (elem (i32.const 0) $a $b $c $wrong)
  (func $a (type $t) local.get 0 i32.const 1 i32.add)
  (func $b (type $t) local.get 0 i32.const 2 i32.add)
  (func $c (type $t) local.get 0 i32.const 3 i32.add)
  (func $wrong (result i32) i32.const 1)
  (func (export "_start") (local $slot i32) (local $i i32) (local $sum i32)
    call $input i32.wrap_i64 local.set $slot
    (loop $again
      local.get $sum local.get $slot call_indirect (type $t) local.set $sum
      local.get $i i32.const 1 i32.add local.tee $i i32.const 200 i32.lt_u br_if $again)
    local.get $sum i64.extend_i32_u call $print))"""


def invoke(exe: Path, slot: int) -> None:
    result = subprocess.run([exe], input=f"{slot}\n".encode(), capture_output=True, timeout=5)
    if 0 <= slot <= 2:
        assert (result.returncode, result.stdout, result.stderr) == (
            0, str((slot + 1) * 200).encode(), b""), (exe.name, slot, result)
    else:
        message = b"indirect call type mismatch" if slot in (3, 4) else b"table out of bounds"
        assert (result.returncode, result.stdout, result.stderr) == (
            1, b"", b"Trap: " + message + b"\n"), (exe.name, slot, result)


def compare(tmp: Path, build: Path, oracle: Path) -> None:
    wat = tmp / "dispatch.wat"
    wasm = tmp / "dispatch.wasm"
    wat.write_text(PROGRAM)
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    inputs = wasm.read_bytes()
    compilers = {"rust": oracle, "goose": build / "wtime-aot"}
    for size in (0, 262144):
        # A custom section crosses a leaf boundary without changing execution.
        module = inputs if size == 0 else inputs + b"\x00\x80\x80\x10\x00" + bytes(size - 1)
        wasm.write_bytes(module)
        leaves = b"".join(sha256(module[i:i + 262144]).digest() for i in range(0, len(module), 262144))
        digest = sha256(b"WTIME-MERKLE256K-1" + struct.pack("<Q", len(module)) + leaves).digest()
        for trainer, compiler in compilers.items():
            profile = tmp / f"{trainer}-{size}.wtpgo"
            train = tmp / f"train-{trainer}"
            subprocess.run([compiler, wasm, "--backend", "x64", "--pgo-gen", profile, "-o", train], check=True)
            invoke(train, 1)
            data = profile.read_bytes()
            assert data[:8] == b"WTPGO2\0\0" and data[16:24] == digest[:8]
            assert struct.unpack_from("<II", data, 8) == (5, 1)
            counts = struct.unpack_from("<5Q", data, 40)
            assert counts == (0, 200, 0, 0, 1), (trainer, counts)
            site = struct.unpack_from("<QQII", data, 80)
            assert site == (200, 200, 3, 1), (trainer, site)
            for consumer, driver in compilers.items():
                exe = tmp / f"{trainer}-{consumer}"
                subprocess.run([driver, wasm, "--backend", "x64", "--pgo-use", profile, "-o", exe], check=True)
                for slot in (1, 0, 2, 3, 4, 5, -1):
                    invoke(exe, slot)
            for invalid in (data[:-1], data[:16] + bytes(8) + data[24:]):
                bad = tmp / "bad.wtpgo"
                bad.write_bytes(invalid)
                result = subprocess.run([compilers["goose"], wasm, "--pgo-use", bad, "-o", tmp / "bad"],
                                        capture_output=True, timeout=5)
                assert result.returncode == 2, result
    print("Matched 4 training profiles and 56 cross-compiler runs including alternate targets and traps")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True, help="Rust wtime-aot binary")
    parser.add_argument("--build", type=Path, default=Path("build"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        compare(Path(tmp), args.build, args.oracle)

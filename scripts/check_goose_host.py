#!/usr/bin/env python3
"""Replay direct Goose host invocations against a default-feature Rust wtime-goose."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def large_module():
    # Match the instruction pressure of the memory64 Goose compiler without
    # shipping it. The second function is decoded but never executed.
    def leb(n):
        return bytes([n]) if n < 128 else bytes([128 | (n & 127)]) + leb(n >> 7)

    def sized(data):
        return leb(len(data)) + data

    header = (b"\x00asm\x01\x00\x00\x00"
              b"\x01\x04\x01\x60\x00\x00"  # () -> ()
              b"\x03\x03\x02\x00\x00"
              b"\x07\x0a\x01\x06_start\x00\x00")
    bodies = sized(b"\x00\x0b") + sized(b"\x00" + b"\x01" * 2_400_000 + b"\x0b")
    return header + b"\x0a" + sized(b"\x02" + bodies)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--build", type=Path, default=Path("build"))
    args = parser.parse_args()
    programs = {
        "ok": '(func (export "_start"))',
        "absent": '',
        "nonfunc": '(memory (export "_start") 1)',
        "emscripten": '(func (export "__set_stack_limits")) (func (export "_start"))',
        "trap": '(func (export "_start") unreachable)',
        "params": '(func (export "_start") (param i32))',
        "unknown": '(import "other" "print" (func)) (func (export "_start"))',
        "unknown_env": '(import "env" "unused" (func)) (func (export "_start"))',
        "exit": '(import "goose" "exit" (func $exit (param i32))) (func (export "_start") i32.const 77 call $exit)',
        "argc": '''(import "env" "gs_os_arg_count" (func $argc (result i64)))
          (import "goose" "print_i64" (func $print (param i64)))
          (func (export "_start") call $argc call $print)''',
        "memory": '(memory (export "memory") 2) (func (export "_start") i32.const 1 memory.grow drop)',
        "unavailable": '''(import "goose" "write" (func $w (param i32 i32)))
          (memory 1) (func (export "_start") i32.const 0 i32.const 1 call $w)''',
        "abort": '''(import "goose" "abort" (func $abort (param i32 i32 i32)))
          (memory (export "memory") 1) (data (i32.const 0) "oops")
          (func (export "_start") i32.const 0 i32.const 4 i32.const 42 call $abort)''',
        "invalid": '(func (export "_start") i32.const 1)',
    }
    # Native candidates must retain the decoded engine's output ordering,
    # even when an exact Wasm trap backtrace requires interpreting again.
    for name, end in {
        "print-trap": "unreachable",
        "grow-write": "i32.const 1 memory.grow drop i32.const 65536 i32.const 90 i32.store8 "
                      "i32.const 65536 i32.const 1 call $write",
        "grow-oob": "i32.const 1 memory.grow drop i32.const 131072 i32.load drop",
        "print-exit": "i32.const 77 call $exit unreachable",
        "host-error": "i32.const 65536 i32.const 1 call $write",
    }.items():
        programs[name] = f"""
          (import "goose" "write" (func $write (param i32 i32)))
          (import "goose" "exit" (func $exit (param i32)))
          (memory (export "memory") 1 2)
          (data (i32.const 0) "abc")
          (func (export "_start") (local $i i32)
            (loop $l
              local.get $i i32.const 1 call $write
              local.get $i i32.const 1 i32.add local.tee $i
              i32.const 3 i32.lt_u br_if $l)
            {end})"""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        for key, body in programs.items():
            wat = tmp / f"{key}.wat"
            wat.write_text(f"(module {body})")
            subprocess.run([args.build / "wtime-conformance", "encode", wat, "-o", tmp / key], check=True)
        (tmp / "malformed").write_bytes(b"bad")
        (tmp / "large").write_bytes(large_module())
        cases = [[], ["--help"], ["-h"], ["--tier"], ["--timing-json"], ["--bad"], ["missing"],
                 ["ok", "extra"], ["--", "ok"], ["argc", "--", "first", "second"]]
        for tier in ("compact", "decoded", "register", "register-eager", "register-adaptive=1",
                     "register-adaptive=", "register-adaptive=18446744073709551616", "bogus"):
            cases.append(["--tier", tier, "ok"])
        for key in (*programs, "malformed"):
            cases.append(["--timing-json", "timing", key])
        cases.append(["large"])
        def run(exe: Path, argv: list[str]):
            report = tmp / "timing"
            report.unlink(missing_ok=True)
            env = os.environ.copy()
            if "memory" in argv:
                env["WTIME_GOOSE_MEMORY"] = "1"
            out = subprocess.run([exe.resolve(), *argv], cwd=tmp, input=b"", capture_output=True, timeout=10, env=env)
            timing = None
            if report.exists():
                timing = json.loads(report.read_bytes())
                for field in ("compile_instantiate_ns", "compile_ns", "start_function_ns", "engine_total_ns"):
                    if field in timing:
                        assert isinstance(timing[field], int) and timing[field] >= 0
                total = timing.get("engine_total_ns")
                if total is not None:
                    assert timing["compile_instantiate_ns"] + timing["start_function_ns"] == total
                timing = {k: type(v).__name__ if k.endswith("_ns") else v for k, v in timing.items()}
            return out.returncode, out.stdout, out.stderr, timing
        passed = 0
        for argv in cases:
            expected, actual = [run(exe, argv) for exe in (args.oracle, args.build / "wtime-goose")]
            if argv == ["large"] and expected != (0, b"", b"", None):
                raise RuntimeError(f"Rust rejected large module: {expected}")
            if expected != actual:
                print(argv, expected[:3], actual[:3], "timing differs" if expected[3] != actual[3] else "")
            else:
                passed += 1
        print(f"Matched {passed}/{len(cases)} direct Goose host cases")
        if passed != len(cases):
            raise SystemExit(1)


if __name__ == "__main__":
    main()

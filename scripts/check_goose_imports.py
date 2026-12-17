#!/usr/bin/env python3
"""Compare the Rust and Goose direct hosts with identical guest modules and input."""

import argparse
import os
from pathlib import Path
import random
import struct
import subprocess
from itertools import chain
import tempfile


def guest(imports, body, data="", reserve=""):
    return f"""(module {imports}
      (import "goose" "write" (func $write (param i32 i32)))
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $nl))
      (memory (export "memory") 1 4)
      {data} {reserve}
      (func (export "_start") {body}))"""


def buffers():
    for width in (32, 64):
        word = f"i{width}"
        reserve = f"""(global $size (mut i32) (i32.const 0))
            (func (export "goose.reserve") (param {word} {word}) (result {word})
              local.get 1 {'i32.wrap_i64' if width == 64 else ''} global.set $size
              i32.const 2 memory.grow drop
              {word}.const 65536)"""
        for name, value in (("arg", 1), ("arg", 0), ("arg", -1), ("getenv", "WTIME_TEST_VALUE"),
                            ("getenv", "WTIME_TEST_NONE"), ("read_file", ".//sample/./"),
                            ("read_file", "absent.txt"), ("read_file", "large")):
            if name == "arg":
                data, signature, pointer, output, status = "", word, f"{word}.const {value}", "", ""
            else:
                data = f'(data (i32.const 200) "{value}")'
                signature = "i64 i64" if width == 64 else "i64"
                pointer = f"i64.const 200 i64.const {len(value)}" if width == 64 else f"i64.const {len(value) * 2**32 + 200}"
                output, status = f"(result {word})", ("i64.extend_i32_s " if width == 32 else "") + "call $print call $nl"
            imp = f'(import "env" "gs_os_{name}" (func $get (param {signature} {word}) {output}))'
            code = f"{pointer} {word}.const 0 call $get {status} i32.const 65536 global.get $size call $write"
            yield f"{width}-{name}-{value}", guest(imp, code, data, reserve), b"", ["--", "hello guest"]
    for callback in ("", "(func (export \"goose.reserve\"))",
                     '(func (export "goose.reserve") (param i32 i32) (result i32) i32.const 65535)'):
        yield "reserve-error", guest('(import "env" "gs_os_arg" (func $get (param i32 i32)))',
                                     "i32.const 0 i32.const 0 call $get", reserve=callback), b"", []
    for distance in (None, 2, 0, 20, -1):
        extra = "" if distance is None else "i32 i64"
        pair = "" if distance is None else f"i32.const {distance} i64.const 512"
        fn = "any" if distance is None else "pair"
        imp = f'(import "env" "gs_find_{fn}" (func $find (param i64 i64 i64 {extra}) (result i64)))'
        code = f"i64.const 0 i64.const 12 i64.const 256 {pair} call $find call $print"
        data = r'''(data (i32.const 0) "hello world!")
                   (data (i32.const 375) "\01") (data (i32.const 626) "\01")'''
        yield f"find-{distance}", guest(imp, code, data), b"", []


def files():
    for wide in (False, True):
        pair = "i64 i64" if wide else "i64"

        def span(ptr, size):
            if wide:
                return f"i64.const {ptr} i64.const {size}"
            return f"i64.const {ptr + (size << 32)}"

        data = r'(data (i32.const 0) "out\00x") (data (i32.const 24) "a\00bXYZ")'
        for name in ("write_file", "append_file"):
            imp = f'(import "env" "gs_os_{name}" (func $save (param {pair} {pair}) (result i64)))'
            code = " ".join(f"{span(0, 3)} {span(p, 3)} call $save call $print" for p in (24, 27))
            yield f"{name}-{wide}", guest(imp, code, data), b"", []
            for n, ptr in ((5, 24), (3, 65535), (5, 65535)):
                code = f"{span(0, n)} {span(ptr, 3)} call $save call $print"
                yield f"invalid-{name}-{wide}-{n}-{ptr}", guest(imp, code, data), b"", []
        for name in ("file_exists", "is_dir"):
            imp = f'(import "env" "gs_os_{name}" (func $stat (param {pair}) (result i64)))'
            data = r'(data (i32.const 0) "sample\00.")'
            code = " ".join(f"{span(p, n)} call $stat call $print" for p, n in ((0, 6), (0, 7), (7, 1), (0, 3)))
            yield f"{name}-{wide}", guest(imp, code, data), b"", []


def other_imports():
    for name in ("gs_os_resource_dir", "system", "gs_os_time_ns", "gs_os_clock_ns", "bench_clock"):
        imp = f'(import "env" "{name}" (func $f (result i64)))'
        positive = "i64.const 0 i64.gt_s i64.extend_i32_u" if name.endswith(("_ns", "clock")) else ""
        yield name, guest(imp, f"call $f {positive} call $print"), b"", []
    for name in ("gs_os_flush_stdout", "bench_sink", "emscripten_notify_memory_growth"):
        imp = f'(import "env" "{name}" (func $f (param i32)))'
        yield name, guest(imp, "i32.const 5 call $f i64.const 1 call $print"), b"", []
    for ty, convert in (("i32", "i64.extend_i32_s"), ("i64", ""), ("f32", "i32.reinterpret_f32 i64.extend_i32_u"),
                        ("f64", "i64.reinterpret_f64")):
        imp = f'(import "env" "bench_barrier" (func $f (param {ty}) (result {ty})))'
        yield f"barrier-{ty}", guest(imp, f"{ty}.const -2 call $f {convert} call $print"), b"", []
    imp = '(import "env" "gs_os_write_stdout" (func $f (param i64)))'
    yield "stdout", guest(imp, "i64.const 12884901888 call $f", r'(data (i32.const 0) "a\ffb")'), b"", []
    for ty in ("i32", "i64"):
        imp = f'(import "goose" "print_i64" (func $f (param {ty})))'
        yield f"duplicate-{ty}", guest(imp, f"{ty}.const -1 call $f i64.const 2 call $print"), b"", []


def numeric():
    # Input and display cases from tools/wtime-goose/src/{pytext,float}.rs.
    for token in (b"12", b"+1_0", b"-9223372036854775808", b"\xa0+5\x85", b"0"*30+b"7",
                  b"9223372036854775808", b"1__0", b"\x1f12", b"a'b", b"a'b\"c", b"\xe9", b"9"*4301,
                  b"", b"-9223372036854775809", b"-0", b"  \t\r\n\v\f-2_000", b"a"*320):
        imp = '(import "env" "bench_input" (func $input (result i64)))'
        yield "int-" + repr(token[:20]), guest(imp, "call $input call $print"), token, []
    for token in (b"1_0.5", b"-Infinity", b"1e1_0", b".5", b"5.", b"+NaN", b"1_.5", b".",
                  b"1e", b"0x1p3", b"infi", b"", b"1e_3", b"1.5f", b"-.0", b"1e500",
                  b"1.23456789012345678", b"5e-324", b"\xa0.2\x85", b"\x88", b"x"*300):
        imp = '(import "env" "bench_input_f64" (func $input (result f64)))'
        yield "float-" + repr(token[:20]), guest(imp, "call $input i64.reinterpret_f64 call $print"), token, []
    for width, specific in (
        (32, [16777216., 1e10, 1e15, 1e-5, 3.4028235e38, 1.1754944e-38, 1e-45, 0.3, 9.999999e-5]),
        (64, [123.456, 1e-4, 1e-5, 1.5e-7, 1e14, 1e15, 123456789012345680., 1234567890123456.,
              1e100, 5e-324, 1.7976931348623157e308, 2.2250738585072014e-308, 0.30000000000000004,
              2.**-25, 12345678901234.5625, 597659464700.90625, 9007199254740993.*4]),
    ):
        imp = f'''(import "goose" "print_f{width}" (func $float (param f{width})))
          (import "goose" "format_f{width}" (func $fmt (param i32 f{width}) (result i32)))'''
        values = [0., -0., float("nan"), float("inf"), -float("inf"), 1., -1.5, 0.1, -2.5] + specific
        def bits(value):
            return int.from_bytes(struct.pack("<f" if width == 32 else "<d", value), "little", signed=True)
        rng = random.Random(width)
        patterns = [bits(x) for x in values] + [rng.randrange(-(1 << (width-1)), 1 << (width-1)) for _ in range(128)]
        code = []
        for n in patterns:
            v = f"i{width}.const {n} f{width}.reinterpret_i{width}"
            code.append(f"{v} call $float call $nl i32.const 16 i32.const 16 {v} call $fmt call $write call $nl")
        yield f"print-{width}", guest(imp, " ".join(code)), b"", []
        yield f"short-{width}", guest(imp, f"i32.const 65505 f{width}.const 1 call $fmt drop"), b"", []


def direct_wasi():
    def wasi(name, args, result="(result i32)"):
        return f'(import "wasi_snapshot_preview1" "{name}" (func ${name} (param {args}) {result}))'

    output = "i64.extend_i32_u call $print call $nl"
    for name in ("args_sizes_get", "args_get", "environ_sizes_get", "environ_get"):
        imp = wasi(name, "i64 i64")
        code = f"i64.const 0 i64.const 8 call ${name} {output} i32.const 0 i32.const 16 call $write"
        data = '(data (i32.const 0) "abcdefghijklmnop")'
        yield name, guest(imp, code, data), b"", ["--", "xyz"]
    for name in ("fd_close", "fd_seek"):
        imp = wasi(name, "i32")
        code = " ".join(f"i32.const {fd} call ${name} {output}" for fd in (-1, 0, 1, 2, 3))
        yield name, guest(imp, code), b"", []
    imp = wasi("clock_time_get", "i32 i64 i64")
    for clock in (0, 1, 2):
        code = f"""i32.const {clock} i64.const 1 i64.const 0 call $clock_time_get {output}
          i32.const 0 i64.load i64.const 0 i64.gt_s {output}"""
        yield f"clock-{clock}", guest(imp, code), b"", []
    imp = wasi("proc_exit", "i32", "")
    yield "exit", guest(imp, "i32.const 43 call $proc_exit unreachable"), b"", []
    for name in ("fd_read", "fd_write"):
        imp = wasi(name, "i32 i64 i64 i64")
        for fd in (0, 1, 2, 3):
            code = f"""i32.const 0 i64.const 64 i64.store i32.const 8 i64.const 3 i64.store
              i32.const 16 i64.const 72 i64.store i32.const 24 i64.const 5 i64.store
              i32.const {fd} i64.const 0 i64.const 2 i64.const 32 call ${name} {output}
              i32.const 32 i64.load call $print call $nl
              i32.const 64 i32.const 16 call $write"""
            data = '(data (i32.const 64) "abcdefghijklmnop")'
            yield f"{name}-{fd}", guest(imp, code, data), b"12345", []
    imp = wasi("fd_read", "i32 i64 i64 i64") + '(import "env" "bench_input" (func $num (result i64)))'
    code = """call $num call $print call $nl
      i32.const 0 i64.const 16 i64.store i32.const 8 i64.const 3 i64.store
      i32.const 0 i64.const 0 i64.const 1 i64.const 32 call $fd_read drop
      i32.const 16 i32.const 3 call $write call $num call $print"""
    yield "independent-cursors", guest(imp, code), b"12 42", []


def callbacks():
    for name, signature, code in [
        ("print_i64", "", ""),
        ("print_i64", "(param f32)", "f32.const 1"),
        ("print_f64", "(param i32)", "i32.const 1"),
        ("print_bool", "(param f64)", "f64.const -0.5"),
        ("print_u64", "(param i32)", "i32.const -1"),
        ("newline", "(result i32)", ""),
    ]:
        module = f'''(module (import "goose" "{name}" (func $call {signature}))
          (func (export "_start") {code} call $call {"drop" if "result" in signature else ""}))'''
        yield name, module, b"", []
    for name in ("gs_os_arg_count", "bench_input"):
        for result in ("", "(result i32)", "(result f32)"):
            imp = f'(import "env" "{name}" (func $get {result}))'
            code = "call $get" + (" drop" if result else "")
            yield name + result, guest(imp, code), b"1", []
    imp = '(import "env" "gs_os_write_stderr" (func $err (param i64)))'
    yield "stderr", guest(imp, "i64.const 12884901888 call $err", r'(data (i32.const 0) "a\ffb")'), b"", []
    imp = '(import "env" "gs_os_arg" (func $get (param i32 i32)))'
    reserve = """(func (export "goose.reserve") (param i32 i32) (result i32)
      local.get 0 i32.eqz if i32.const 1 i32.const 128 call $get end
      local.get 0)"""
    yield "nested-arg", guest(imp, "i32.const 0 i32.const 0 call $get i32.const 0 i32.const 9 call $write i32.const 128 i32.const 6 call $write", reserve=reserve), b"", ["--", "nested"]


def replay():
    # A guest may append, read the result, append again and then trap.
    # A second read would observe different bytes, a second write would
    # corrupt the file. Check both the guest trace and final contents.
    for width in (32, 64):
        word = f"i{width}"
        memory = "i64 1 65537" if width == 64 else "1 2"
        dest = 2**32 if width == 64 else 65536
        for mode, end in (("normal", ""), ("trap", "unreachable"),
                          ("exit", "i32.const 45 call $exit call $save")):
            module = f'''(module
              (import "env" "gs_os_append_file" (func $append (param i64 i64 i64 i64) (result i64)))
              (import "env" "gs_os_read_file" (func $read (param i64 i64 {word}) (result i64)))
              (import "goose" "print_i64" (func $print (param i64)))
              (import "goose" "exit" (func $exit (param i32)))
              (memory (export "memory") {memory})
              (data ({word}.const 0) "out!")
              (func $save
                i64.const 0 i64.const 3 i64.const 3 i64.const 1 call $append drop)
              (func (export "goose.reserve") (param {word} {word}) (result {word})
                {word}.const {dest // 65536} memory.grow drop
                {word}.const {dest})
              (func (export "_start")
                (loop call $save)
                i64.const 0 i64.const 3 {word}.const 0 call $read drop
                call $save
                {word}.const {dest} i64.load8_u call $print
                {word}.const {dest + 1} i64.load8_u call $print
                {end}))'''
            yield f"reserve-{width}-{mode}", module, b"", []


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--build", type=Path, default=Path("build"))
    options = parser.parse_args()
    hosts = [options.oracle.resolve(), (options.build / "wtime-goose").resolve()]
    env = dict(os.environ, WTIME_TEST_VALUE="value with spaces")
    env.pop("WTIME_TEST_NONE", None)
    matched = total = 0
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        (tmp / "sample").write_bytes(b"sample\x00content")
        (tmp / "large").write_bytes(bytes(range(256)) * 300)
        wat = tmp / "test.wat"
        wasm = tmp / "test.wasm"
        for label, module, stdin, args in chain(buffers(), files(), other_imports(), numeric(), direct_wasi(), callbacks(), replay()):
            total += 1
            wat.write_text(module)
            subprocess.run([options.build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
            def outcome(host):
                output = tmp / "out"
                output.unlink(missing_ok=True)
                proc = subprocess.run([host, wasm.name, *args], input=stdin, env=env, cwd=tmp,
                                      capture_output=True, timeout=10)
                return proc.returncode, proc.stdout, proc.stderr, output.read_bytes() if output.exists() else None

            rust, goose = map(outcome, hosts)
            if label.startswith("reserve-") and label != "reserve-error":
                assert rust[1] == b"330" and rust[3] == b"!!", (label,rust)
            if rust == goose and rust[0] >= 0:
                matched += 1
                continue

            def summary(result):
                rc, out, err, file = result
                return rc, len(out), out[:50], err[:150], file
            print(label, summary(rust), summary(goose))
    print(f"Matched {matched}/{total} direct import cases")
    if matched != total:
        raise SystemExit(1)


if __name__ == "__main__":
    main()

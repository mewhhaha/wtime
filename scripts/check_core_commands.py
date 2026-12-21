"""Compare Preview 1 source commands and native images, including metered traps."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from check_run_limits import execute

ROOT = Path(__file__).resolve().parents[1]
TABLE = "(type $ty (func (result i32))) (table 1 funcref) (elem (i32.const 0) $read)"
LEAF = "(func $read (type $ty) i32.const 42)"
CALL = '(func $test (type $ty) i32.const 0 call_indirect (type $ty)) (func (export "_start") call $test drop)'
WIDE = "(func (param " + "i32 " * 65 + "))"
THROW = '(tag $e) (func (export "_start") throw $e)'
EXIT = '(import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))'
START = '(func (export "_start"))'
INIT = b"wtime-run: failed to instantiate core module: "
RUN = b"wtime-run: WASI Preview 1 execution failed: "


def inputs():
    yield "recursive", TABLE + "(func $read (type $ty) i32.const 0 call_indirect (type $ty))" + CALL, RUN + b"out of fuel"
    yield "load", TABLE + "(memory 1) (func $read (type $ty) i32.const 65536 i32.load8_u)" + CALL, RUN + b"out of bounds memory access"
    yield "wrong", TABLE + "(func $read (result i64) i64.const 42)" + CALL, RUN + b"indirect call type mismatch"
    yield "selector", TABLE + LEAF + CALL.replace("const 0", "const 1"), RUN + b"out of bounds table access"
    yield "clear", TABLE + LEAF + CALL.replace("call $test", "i32.const 0 ref.null func table.set call $test"), RUN + b"indirect call type mismatch"
    yield "override", TABLE + LEAF + "(elem (i32.const 0) $other) (func $other (type $ty) unreachable)" + CALL, RUN + b"unreachable"
    yield "null-ref", '(type $ty (func)) (func (export "_start") ref.null $ty call_ref $ty)', RUN + b"indirect call type mismatch"
    yield "divide", '(func (export "_start") i32.const 5 i32.const 0 i32.div_s drop)', RUN + b"integer divide by zero"
    yield "throw", THROW, RUN + b"uncaught wasm exception"
    yield "init-throw", "(tag $e) (func $s throw $e) (start $s)" + START, INIT + b"uncaught wasm exception"
    yield "init-trap", "(func $s unreachable) (start $s)" + START, INIT + b"unreachable"
    yield "data", '(memory 1) (data (i32.const 65536) "x")' + START, INIT + b"out of bounds memory access"
    yield "unknown", '(import "lib" "f" (func))' + START, INIT + b"unknown import `lib::f`"
    yield "signature", EXIT.replace("(param i32)", "") + START, INIT + b"incompatible function import #0 (`wasi_snapshot_preview1::proc_exit`)"
    yield "missing", "(func)", RUN + b"WASI module does not export function '_start'"
    yield "arity", '(func (export "_start") (param i32))', RUN + b"typed function arity mismatch"


def memory_copy_cases():
    # Snapshot the source before writing, including for overlapping copies.
    a = bytes(range(128))
    b = bytes(reversed(a))

    def data(memory, value, offset=0):
        escaped = "".join(f"\\{byte:02x}" for byte in value)
        return f'(data (memory ${memory}) (i64.const {offset}) "{escaped}")'

    initial = "(memory $a i64 1 1) (memory $b i64 1 1)" + data("a", a) + data("b", b)
    for target, dst, src, length in [
        ("a", 0, 7, 65), ("a", 7, 0, 65), ("a", 32, 0, 32), ("a", 65, 0, 63),
        ("a", 4, 4, 60), ("b", 0, 0, 128), ("a", 65536, 65536, 0),
        ("a", 65536, 65536, 1), ("a", 65537, 65537, 0), ("a", 0, 65535, 2),
        ("a", -1, 0, 1),
    ]:
        name = f"copy-{target}-{dst}-{src}-{length}"
        op = f"(memory.copy ${target} $a (i64.const {dst}) (i64.const {src}) (i64.const {length}))"
        segments = initial
        body = '(func (export "_start") (local $i i64)' + op
        if min(src, dst) < 0 or max(src, dst) + length > 65536:
            yield name, segments + body + ")", RUN + b"out of bounds memory access"
            continue

        expected = {"a": bytearray(a), "b": bytearray(b)}
        expected[target][dst:dst + length] = a[src:src + length]
        # Check both memories, including the bytes outside the destination.
        body += "(loop $check"
        for memory, value in expected.items():
            segments += data(memory, value, 256)
            body += f"""(if (i32.ne (i32.load8_u ${memory} (local.get $i))
                                    (i32.load8_u ${memory} offset=256 (local.get $i)))
                          (then unreachable))"""
        body += """(local.set $i (i64.add (local.get $i) (i64.const 1)))
                   (br_if $check (i64.lt_u (local.get $i) (i64.const 128)))))"""
        yield name, segments + body, b""


def stable(result):
    code, stdout, stderr = result
    return code, stdout, re.sub(rb" \(0x[1-9a-f][0-9a-f]*\)\n\Z", b" (exception)\n", stderr)


def compare(args, directory):
    tools = [args.runner]
    image = directory / "program.cwasm"

    def encode(name, source):
        wat = directory / f"{name}.wat"
        path = wat.with_suffix(".wasm")
        wat.write_text(f"(module {source})")
        subprocess.run([args.encoder, "encode", wat, "-o", path], check=True)
        return path

    def compile_image(tool, path):
        image.unlink(missing_ok=True)
        return subprocess.run([tool, "compile", "--fuel", path, "-o", image],
                              capture_output=True, timeout=15)

    count = 0
    for name, source, expected in inputs():
        path = encode(name, source)
        raw = []
        for producer in tools:
            result = execute(producer, path, "--fuel", "25")
            rc, out, err = stable(result)
            if name in ("throw", "init-throw"):
                assert err == expected + b" (exception)\n", (name, producer, err)
            else:
                assert err.splitlines()[0] == expected, (name, producer, err)
            assert (rc, out) == (1, b""), (name, producer, result)
            raw.append((rc, out, err))
            compile_image(producer, path).check_returncode()
            for host in tools:
                native = execute(host, image, "--allow-precompiled", "--fuel", "25")
                assert stable(native) == raw[-1], (name, producer, host, result, native)
        # Across compilers the physical addresses can differ. The frame
        # count, function index, name and offset into _start must agree.
        traces = [re.sub(rb"module\[1\]\+0x[0-9a-f]+", b"module[1]+PC", r[2]) for r in raw]
        assert traces[0] == traces[-1], (name, raw)
        count += 1
    print(f"{count} source and precompiled cases agreed per producer, including return PCs")

    for name, source, error in memory_copy_cases():
        path = encode(name, source)
        compile_image(args.runner, path).check_returncode()
        for module, flags in [(path, []), (image, ["--allow-precompiled"])]:
            rc, out, err = execute(args.runner, module, *flags, "--fuel", "10000")
            assert (rc, out) == (int(bool(error)), b""), (name, module, rc, out, err)
            assert err.partition(b"\n")[0] == error, (name, module, err)
    print("Memory64 copies preserved both memories and trapped at invalid bounds")

    # Use the default (unmetered) Store loop and read WASI writes at both
    # ends of a newly grown page, including after a rejected second growth.
    path = encode("bounded-wasi", EXIT + """
        (import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32)))
        (memory (export "memory") 1 2)
        (func $sum (result i32) (local $i i32) (local $acc i32)
          (loop $next
            (local.set $acc (i32.add (local.get $acc) (local.get $i)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $next (i32.lt_u (local.get $i) (i32.const 101))))
          (local.get $acc))
        (func (export "_start")
          (if (i32.ne (memory.grow (i32.const 1)) (i32.const 1)) (then unreachable))
          (if (i32.ne (memory.grow (i32.const 1)) (i32.const -1)) (then unreachable))
          (if (call $args (i32.const 131068) (i32.const 65536)) (then unreachable))
          (if (i32.ne (i32.load (i32.const 131068)) (i32.const 1)) (then unreachable))
          (if (i32.eqz (i32.load (i32.const 65536))) (then unreachable))
          (if (i32.ne (call $sum) (i32.const 5050)) (then unreachable))
          (call $exit (i32.const 29)))""")
    subprocess.run([args.runner, "compile", path, "-o", image], check=True, timeout=15)
    for module, flags in [(path, []), (image, ["--allow-precompiled"])]:
        result = execute(args.runner, module, *flags)
        assert result == (29, b"", b""), (module, result)
    print("WASI writes after memory growth and unmetered counted loops passed")

    malformed = directory / "truncated.wasm"
    malformed.write_bytes(b"\0asm\1\0\0\0\1\1\3")
    invalid = encode("invalid", '(func (export "_start") i32.const 5)')
    for path, error in (
        (malformed, "invalid wasm: Decode: vector count exceeds remaining bytes at byte 11"),
        (invalid, "invalid wasm: Validation: extra operands at end at byte 37"),
        (encode("over", "(memory 1)" * 66 + START), "x64: memory count (66) exceeds cap 65"),
    ):
        expected = f"wtime-run: failed to compile `{path}`: wtime-aot x64 compile failed: {error}\n".encode()
        for tool in tools:
            for flags in ([], ["--spectre"], ["--cache-dir", str(directory / "cache")]):
                got = execute(tool, path, *flags)
                assert got == (1, b"", expected), (tool, flags, got)
            failure = compile_image(tool, path)
            assert (failure.returncode, failure.stdout, failure.stderr) == (1, b"", expected), failure
            assert not image.exists()
    print("Three module errors matched on raw, Spectre, cache and compile paths")
    command = EXIT + WIDE + '(func (export "_start") i32.const 42 call $exit)'
    for name, source, code, error in (
        ("wide-exit", command, 42, b""),
        ("wide-throw", WIDE + THROW, 1, RUN + b"uncaught wasm exception"),
        ("wide-suspend", WIDE + THROW.replace("throw", "suspend"), 1, RUN + b"unhandled exception"),
    ):
        path = encode(name, source)
        for tool in tools:
            rc, out, err = execute(tool, path)
            assert (rc, out) == (code, b""), (tool, name, rc, out)
            assert (err.startswith(error) if error else not err), (tool, name, err)
    print("Wide-signature commands preserved exit, exception and suspension status")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--encoder", type=Path, default=ROOT / "build/wtime-conformance")
    with tempfile.TemporaryDirectory() as work:
        compare(parser.parse_args(), Path(work))

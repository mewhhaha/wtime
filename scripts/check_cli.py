"""Compare CLI status and both output streams with the Rust v0.15.0 binaries."""
import argparse
import os
from pathlib import Path
import platform
import random
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
NUMBERS = ["-7", "1.5", "-0", "0.1", "1e-14", "-1e+21", "NaN", "inf", "Infinity",
           "+0", "+000.5", "2.2250738585072014e-308", "3.4028235e38", "-9223372036854775808",
           "9223372036854775807", "2147483648", "a", "", "1e500", "nan:0x1234"]
INTEGERS = ["-7", "-0", "-9223372036854775808", "9223372036854775807", "2147483648", "1.5", "x", ""]


def encode(oracle, path, source):
    wat = path.with_suffix(".wat")
    wat.write_text(source)
    subprocess.run([oracle / "wtime-conformance", "encode", wat, "-o", path], check=True)


def cases(oracle, tmp):
    module = tmp / "values.wasm"
    memory = ROOT / "examples/memory64-table64.wasm"
    types = ("i32", "i64", "f32", "f64")
    encode(oracle, module, "(module " + "".join(
        f'(func (export "{t}") (param {t}) (result {t}) local.get 0)' for t in types
    ) + """(func (export "v") (result v128) v128.const i64x2 33 4)
      (func (export "n") (result funcref) ref.null func)
      (func (export "un") unreachable))""")
    yield from [
        ["--version"], ["--help"], ["check", tmp / "missing.wasm"], ["check", memory],
        ["--profile", "mvp", "check", memory], ["--fuel", "1", "run", memory, "memory_roundtrip"],
        ["run", module, "i32"], ["run", module, "i32", "i64:1"], ["run", module, "nonexistent"],
        ["run", module, "un"], ["run", module, "v"], ["run", module, "n"], ["exports", module],
        ["run", module, "i32", "ref:0"],
    ]
    # The default and explicit stable-core differ in the Rust executable.
    suspended = ROOT / "tests/fixtures/continuations/unhandled.wasm"
    for profile in ([], ["--profile", "stable-core"], ["--profile", "all-phase3-core"]):
        yield [*profile, "check", suspended]
        yield [*profile, "run", suspended, "run"]
    for name in ("generator", "nested", "throw", "switch"):
        yield ["run", ROOT / "tests/fixtures/continuations" / f"{name}.wasm", "run"]
    boundary = tmp / "boundary.wasm"
    encode(oracle, boundary, (ROOT / "tests/fixtures/continuations/boundary.wat").read_text())
    yield ["run", boundary, "new"]
    outcomes = tmp / "outcomes.wasm"
    encode(oracle, outcomes, """(module
      (type $s (struct))
      (tag $a)
      (tag $b (param i32 i64 f32 f64 v128 funcref))
      (func (export "ex") (throw $a))
      (func (export "sus") (suspend $b (i32.const -1) (i64.const -1) (f32.const 1.5)
            (f64.const -0) (v128.const i64x2 33 4) (ref.null func)))
      (func (export "ref") (result funcref) (ref.func 0))
      (func (export "i31") (result i31ref) (ref.i31 (i32.const -1)))
      (func (export "gc") (result (ref $s) (ref null $s)) (struct.new $s) (ref.null $s))
      (func (export "caught") (result exnref) (block $b (result exnref)
        (try_table (catch_all_ref $b) (throw $a)) unreachable)))""")
    for name in ("ex", "sus", "ref", "i31", "gc", "caught"):
        yield ["run", outcomes, name]
    start = tmp / "start.wasm"
    encode(oracle, start, '(module (func $init (nop)) (start $init) (func (export "f") (result i32) (i32.const 77)))')
    for fuel in range(1, 5):
        yield ["--fuel", str(fuel), "run", start, "f"]
    encode(oracle, start, '(module (tag $a) (func $init (suspend $a)) (start $init) (func (export "f")))')
    yield ["run", start, "f"]
    encode(oracle, start, '(module (func $init unreachable) (start $init) (func (export "f")))')
    yield ["run", start, "f"]
    # Original cli_smoke.py fixtures and the invalid-header path.
    for stem in ("add", "trap", "import"):
        fixture = tmp / f"{stem}.wasm"
        encode(oracle, fixture, (ROOT / "tests/fixtures/cli" / f"{stem}.wat").read_text())
        yield ["run", fixture, "run"]
    invalid = tmp / "invalid.wasm"
    for data in (b"bad", b"\0asm\x09\0\0\0"):
        invalid.write_bytes(data)
        yield ["run", invalid, "run"]

    # t158 verifies that a hint is visible without changing execution.
    plain = bytes.fromhex("0061736d01000000 0105016000017f 03020100 07050101660000 0a0e010c004101047f41070541090b0b")
    name = b"metadata.code.branch_hint"
    payload = bytes([len(name)]) + name + bytes([1, 0, 1, 3, 1, 1])
    hinted = plain[:26] + bytes([0, len(payload)]) + payload + plain[26:]
    for data in (plain, hinted):
        target = tmp / "hint.wasm"
        target.write_bytes(data)
        yield ["run", target, "f"]
        yield ["hints", target]
    unlinked = tmp / "unlinked.wasm"
    encode(oracle, unlinked, '(module (import "m" "i" (func)) (func (export "f") unreachable) (start 1))')
    yield ["exports", unlinked]
    limit = tmp / "oversized.wasm"
    with limit.open("wb") as stream:
        stream.truncate(16 * 1024 * 1024 + 1)
    yield ["--profile", "untrusted-worker", "check", limit]
    for kind in types:
        for value in (NUMBERS if kind.startswith("f") else INTEGERS):
            yield ["run", module, kind, f"{kind}:{value}"]
    trap = tmp / "trap.wasm"
    encode(oracle, trap, """(module $numbers
      (func $broken (param i32) (result i32) local.get 0 i32.const 0 i32.div_u)
      (func $second (param i32) (result i32) local.get 0 call $broken)
      (func $first (export "start") (result i32) i32.const 20 call $second)
      (func (export "tail") (result i32) i32.const 12 return_call $second))""")
    yield ["run", trap, "start"]
    yield ["run", trap, "tail"]
    yield ["--fuel", "100", "run", trap, "start"]
    for flags in (["--fuel", "1", "--profile", "untrusted-worker"],
                  ["--profile", "untrusted-worker", "--fuel", "1"]):
        yield [*flags, "run", module, "i32", "42"]

    # Test output independently of argument parsing, including subnormals,
    # NaN payloads, and ties between two shortest decimal representations.
    samples = tmp / "samples.wasm"
    rng = random.Random(4)
    functions = []
    for width in (32, 64):
        for i in range(50):
            results = f"f{width} " * 64
            values = "".join(f"(f{width}.reinterpret_i{width} (i{width}.const {rng.getrandbits(width)}))"
                             for _ in range(64))
            functions.append(f'(func (export "f{width}_{i}") (result {results}) {values})')
    encode(oracle, samples, "(module " + "".join(functions) + ")")
    for width in (32, 64):
        for i in range(50):
            yield ["run", samples, f"f{width}_{i}"]


def check_io(oracle, build, tmp):
    """Compare OS-level failures with identical file and pipe descriptors."""
    module = tmp / "io.wasm"
    module.write_bytes(b"\0asm\1\0\0\0")
    loop = tmp / "loop"
    loop.symlink_to(loop)
    sparse = tmp / "sparse.wasm"
    with sparse.open("wb") as stream:
        stream.truncate(1 << 30)
    worker = ["--profile", "untrusted-worker", "check"]
    count = 0

    def compare(args, status, *, data=None, output=subprocess.PIPE):
        nonlocal count
        results = [subprocess.run([root / "wtime-cli", *args], input=data, stdout=output,
                                  stderr=subprocess.PIPE, timeout=30) for root in (oracle, build)]
        rust, goose = [(r.returncode, r.stdout, r.stderr) for r in results]
        if rust[0] != status or rust != goose:
            raise AssertionError(f"{args} expected status {status}, Rust {rust}, Goose {goose}")
        count += 1

    compare(["check", tmp], 1)
    compare(["check", module / "child"], 1)
    compare(["check", loop], 1)
    compare(["check", tmp / ".." / tmp.name / module.name], 0)
    compare(["check", sparse], 5)
    compare([*worker, sparse], 5)
    compare(["check", "/dev/stdin"], 0, data=module.read_bytes())
    compare([*worker, "/dev/stdin"], 5, data=bytes((16 << 20) + 1))
    read_fd, write_fd = os.pipe()
    os.close(read_fd)
    with os.fdopen(write_fd, "wb") as broken, open("/dev/full", "wb") as full:
        for args in (["--help"], ["--version"], ["check", module],
                     ["exports", tmp / "values.wasm"], ["run", tmp / "values.wasm", "i32", "1"]):
            compare(args, 0, output=broken)
            compare(args, 1, output=full)
    print(f"Matched {count} Linux file, bounded input and stdout checks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("oracle", type=Path, help="directory with Rust wtime-cli and wtime-conformance")
    parser.add_argument("--build", type=Path, default=ROOT / "build")
    opts = parser.parse_args()
    failed = 0
    with tempfile.TemporaryDirectory() as directory:
        for count, args in enumerate(cases(opts.oracle, Path(directory)), start=1):
            rust, goose = [subprocess.run([d / "wtime-cli", *args], capture_output=True, timeout=15)
                           for d in (opts.oracle, opts.build)]
            if len(args) > 1 and args[1] == Path(directory) / "samples.wasm":
                if rust.returncode or len(rust.stdout.splitlines()) != 64:
                    raise RuntimeError(f"Rust sample did not return 64 results for {args}")
            for key in ("returncode", "stdout", "stderr"):
                if getattr(rust, key) != getattr(goose, key):
                    print(f"{args} {key} mismatch")
                    for result in (rust, goose):
                        print(str(getattr(result, key))[:500])
                    failed += 1
                    break
        if sys.platform == "linux" and platform.machine() == "x86_64":
            check_io(opts.oracle, opts.build, Path(directory))
        else:
            print("Skipped 18 I/O comparisons requiring the Linux x64 CLI host")
    print(f"Matched {count - failed}/{count} CLI cases")
    return int(failed != 0)


if __name__ == "__main__":
    raise SystemExit(main())

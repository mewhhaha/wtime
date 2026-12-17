"""Compare CLI status and both output streams with the Rust v0.15.0 binaries."""
import argparse
import os
from pathlib import Path
import platform
import random
import subprocess
import sys
import tempfile

from release_versions import version_line

ROOT = Path(__file__).resolve().parents[1]
NUMBERS = ["-7", "1.5", "-0", "0.1", "1e-14", "-1e+21", "NaN", "inf", "Infinity",
           "+0", "+000.5", "2.2250738585072014e-308", "3.4028235e38", "-9223372036854775808",
           "9223372036854775807", "2147483648", "a", "", "1e500", "nan:0x1234"]
INTEGERS = ["-7", "-0", "-9223372036854775808", "9223372036854775807", "2147483648", "1.5", "x", ""]


def encode(oracle, path, source):
    wat = path.with_suffix(".wat")
    wat.write_text(source)
    subprocess.run([oracle / "wtime-conformance", "encode", wat, "-o", path], check=True)


def execution_edges(oracle, tmp):
    # Reinterpret the result before display. Printing the float would hide
    # changes to the sign, quiet bit and payload of a NaN.
    module = tmp / "bits.wasm"
    functions = []
    for width in (32, 64):
        scalar = f"f{width}"
        vector = f"{scalar}x{128 // width}"
        integer = f"i{width}"
        other = 96 - width
        for flavor, value in (("quiet", "-nan:0x412345" if width == 32 else "-nan:0x8123456789abc"),
                              ("signaling", "nan:0x12345")):
            results, ops = [], []
            x = f"({scalar}.const {value})"
            y = f"({scalar}.const 2)"
            for op in ("abs", "neg", "ceil", "floor", "trunc", "nearest", "sqrt",
                       "add", "sub", "mul", "div", "min", "max"):
                binary = op in ("add", "sub", "mul", "div", "min", "max")
                for a, b in ([(x, y), (y, x)] if binary else [(x, None)]):
                    scalar_op = f"({scalar}.{op} {a} {b or ''})"
                    va = f"({vector}.splat {a})"
                    vb = f"({vector}.splat {b})" if b else ""
                    vector_op = f"({vector}.extract_lane 0 ({vector}.{op} {va} {vb}))"
                    for expr in (scalar_op, vector_op):
                        ops.append(f"({integer}.reinterpret_{scalar} {expr})")
                        results.append(integer)
            conv = "promote" if width == 32 else "demote"
            ops.append(f"(i{other}.reinterpret_f{other} (f{other}.{conv}_{scalar} {x}))")
            results.append(f"i{other}")
            vc = "f64x2.promote_low_f32x4" if width == 32 else "f32x4.demote_f64x2_zero"
            ops.append(f"(i{other}x{128 // other}.extract_lane 0 ({vc} ({vector}.splat {x})))")
            results.append(f"i{other}")
            functions.append(f'(func (export "bits{width}-{flavor}") (result {" ".join(results)}) {" ".join(ops)})')
    encode(oracle, module, "(module " + "".join(functions) + ")")
    for width in (32, 64):
        for flavor in ("quiet", "signaling"):
            yield ["run", module, f"bits{width}-{flavor}"]

    # Distinguish addition overflow, alignment, range and sharing checks.
    for shared in (False, True):
        module = tmp / ("shared.wasm" if shared else "private.wasm")
        bodies = []
        accesses = {
            "load": "i32.load",
            "atomic": "i32.atomic.load",
            "wait": "i32.const 0 i64.const 0 memory.atomic.wait32",
            "notify": "i32.const 0 memory.atomic.notify",
        }
        addresses = {"unaligned": (1, 0), "end": (65536, 0), "both": (65537, 0),
                     "overflow": (-1, 1), "extent": (-4, 0)}
        for name, insn in accesses.items():
            for label, (addr, offset) in addresses.items():
                bodies.append(f'(func (export "{name}-{label}") (result i32) i64.const {addr} {insn} offset={offset})')
        encode(oracle, module, f'(module (memory i64 1 1 {"shared" if shared else ""}) {" ".join(bodies)})')
        for name in accesses:
            for label in addresses:
                yield ["--profile", "all-phase3-core", "run", module, f"{name}-{label}"]

    module = tmp / "ranges.wasm"
    ranges = {
        "init-src": "i32.const 0 i32.const 1 i32.const 1 memory.init 0",
        "init-dst": "i32.const 65536 i32.const 0 i32.const 1 memory.init 0",
        "copy": "i32.const 1 i32.const 65535 i32.const 2 memory.copy",
        "fill": "i32.const 65537 i32.const 0 i32.const 0 memory.fill",
        "load": "i32.const 65521 v128.load drop",
        "store": "i32.const 65521 i32.const 0 i32x4.splat v128.store",
    }
    bodies = "".join(f'(func (export "{name}") {insn})' for name, insn in ranges.items())
    encode(oracle, module, f'(module (memory 1) (data "x") {bodies})')
    for name in ranges:
        yield ["run", module, name]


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
    branches = tmp / "if-end.wasm"
    encode(oracle, branches, """(module
      (func (export "empty") i32.const 0 if nop end)
      (func (export "skip") i32.const 1 if nop else nop end))""")
    for name, cost in (("empty", 4), ("skip", 6)):
        for fuel in (cost - 1, cost):
            yield ["--fuel", str(fuel), "run", branches, name]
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

    yield from execution_edges(oracle, tmp)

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


def path_cases(tmp):
    # Exercise both wide file paths and the command-line parser, including
    # a non-BMP character and an argument containing an embedded quote.
    module = tmp / "goose żółw 🪿.wasm"
    module.write_bytes((ROOT / "examples/memory64-table64.wasm").read_bytes())
    yield ["run", module, "memory_roundtrip"]
    yield ["run", module, 'no "such" export']
    yield ["check", tmp / "missing parent" / "none.wasm"]
    yield ["check", tmp]
    yield ["exports", os.path.relpath(module)]


def cli_command(executable, args, wine):
    if not wine:
        return [executable, *args]
    # The encoder runs natively on Linux. Only the two CLI processes
    # consume Windows paths, using Wine's default mapping for /.
    return ["wine", executable, *[
        "Z:" + str(arg).replace("/", "\\") if isinstance(arg, Path) and arg.is_absolute() else arg
        for arg in args
    ]]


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
    parser.add_argument("--wine-oracle", type=Path,
                        help="run both Windows executables under Wine, using the native encoder")
    opts = parser.parse_args()
    windows = os.name == "nt" or opts.wine_oracle is not None
    cli = "wtime-cli.exe" if windows else "wtime-cli"
    binaries = (opts.wine_oracle or opts.oracle / cli, opts.build / cli)
    failed = 0
    # Windows CI may have a system temp directory on another drive.
    with tempfile.TemporaryDirectory(dir=ROOT if windows else None) as directory:
        def comparisons():
            yield from cases(opts.oracle, Path(directory))
            if windows or sys.platform == "darwin":
                yield from path_cases(Path(directory))

        for count, args in enumerate(comparisons(), start=1):
            rust, goose = [subprocess.run(cli_command(binary, args, opts.wine_oracle),
                                          capture_output=True, timeout=30) for binary in binaries]
            if count == 1 and (rust.returncode or not rust.stdout.startswith(b"wtime-cli ")):
                raise RuntimeError(f"Rust CLI could not start: {rust.stderr!r}")
            if args == ["--version"]:
                rust.stdout = version_line("wtime-cli", rust.stdout)
            if len(args) > 1 and args[1] == Path(directory) / "samples.wasm":
                if rust.returncode or len(rust.stdout.splitlines()) != 64:
                    raise RuntimeError(f"Rust sample did not return 64 results for {args}")
            if len(args) > 1 and args[1] == Path(directory) / "bits.wasm":
                if rust.returncode or len(rust.stdout.splitlines()) != 40:
                    raise RuntimeError(f"Rust bit comparison did not return 40 results for {args}")
            for key in ("returncode", "stdout", "stderr"):
                if getattr(rust, key) != getattr(goose, key):
                    print(f"{args} {key} mismatch")
                    for result in (rust, goose):
                        print(str(getattr(result, key))[:500])
                    failed += 1
                    break
        if not windows and sys.platform == "linux" and platform.machine().lower() in {"x86_64", "aarch64", "arm64"}:
            check_io(opts.oracle, opts.build, Path(directory))
        else:
            print("Skipped 18 I/O comparisons requiring the Linux x64 CLI host")
    print(f"Matched {count - failed}/{count} CLI cases")
    return int(failed != 0)


if __name__ == "__main__":
    raise SystemExit(main())

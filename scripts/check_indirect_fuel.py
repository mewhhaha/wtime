"""Measure Store fuel boundaries for constant expressions and indirect calls."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from check_run_limits import execute

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "tests/fixtures/precompiled/arith.wasm"


def leb(n):
    data = bytearray()
    while n >= 128:
        data.append((n & 127) | 128)
        n >>= 7
    return bytes(data) + bytes([n])


def command(core):
    """Replace only the command module, keeping the provider and canonical lift."""
    data = FIXTURE.read_bytes()
    pos = 8
    seen = 0
    while pos < len(data):
        kind = data[pos]
        start = pos + 1
        length = shift = 0
        while True:
            byte = data[start]
            start += 1
            length |= (byte & 127) << shift
            shift += 7
            if byte < 128:
                break
        if kind == 1:
            seen += 1
            if seen == 2:
                return data[:pos + 1] + leb(len(core)) + core + data[start + length:]
        pos = start + length
    raise ValueError("missing command module")


def programs():
    declaration = '(type $ty (func (result i32)))'
    imports = '(import "lib" "base" (global $base i32))'
    private = '(global $at i32 (i32.add (i32.const 5) (i32.const 1)))'
    load = '(i32.load8_u (i32.const 10))'
    indirect = '(call_indirect (type $ty) (i32.const 4))'
    check = f'(i32.ne {indirect} (i32.const 42))'
    computed = '(i32.add (global.get $base) (i32.const 1))'
    compare = f'(i32.ne (global.get $at) {computed})'
    first = '(i32.ne (global.get $base) (i32.const 5))'
    second = '(i32.ne (global.get $at) (i32.const 6))'
    memory = r'(memory 1 1) (data (i32.mul (i32.const 5) (i32.const 2)) "\2a")'
    table = '(table 5 funcref) (elem (i32.sub (i32.const 5) (i32.const 1)) $read)'
    leaf = f'(func $read (type $ty) {load})'
    for name, expr in (
        ("zero", "(i32.const 0)"), ("private", second), ("import", first),
        ("add", f"(i32.ne {computed} (i32.const 6))"), ("comparison", compare),
        ("call", check), ("direct", "(i32.ne (call $read) (i32.const 42))"),
        ("load", f"(i32.ne {load} (i32.const 42))"),
        ("identity", f"(i32.or {first} {second})"), ("combined", f"(i32.or {compare} {check})"),
    ):
        yield "command-" + name, True, (
            f'{declaration} {imports} {private} {memory} {table} {leaf} '
            f'(func (export "run") (result i32) {expr})')
    for name, change in (
        ("export", '(export "table" (table 0))'),
        ("write", "(func (table.set (i32.const 0) (ref.null func)))"),
        ("duplicate", ""), ("literal", ""), ("return-import", ""),
    ):
        slots = table
        body = leaf
        expr = check
        if name == "duplicate":
            slots = table.replace("table 5", "table 6").replace("$read)", "$read $read)")
        if name == "literal":
            body = leaf.replace(load, "(i32.const 42)")
        if name == "return-import":
            body = leaf.replace(load, "(global.get $base)")
            expr = check.replace("42", "5")
        yield "command-" + name, True, (
            f'{declaration} {imports} {private} {memory} {slots} {body} {change} '
            f'(func (export "run") (result i32) {expr})')
    for scope, change in (("private", ""), ("export", '(export "table" (table 0))'),
                          ("write", "(func (table.set (i32.const 0) (ref.null func)))")):
        for kind, body in (("literal", leaf.replace(load, "(i32.const 42)")), ("load", leaf)):
            for use, suffix in (("branch", "if unreachable end"), ("discard", "drop")):
                yield f"core-{scope}-{kind}-{use}", False, (
                    f'{declaration} {memory} {table} {body} {change} (func $test (type $ty) {check}) '
                    f'(func (export "_start") call $test {suffix})')


def minimum(runner, path):
    for fuel in range(32):
        result = execute(runner, path, "--fuel", str(fuel))
        if result == (0, b"", b""):
            return fuel
        if result[:2] != (1, b"") or b"out of fuel" not in result[2]:
            raise RuntimeError(f"{runner} {path.name} at {fuel} units: {result!r}")
    raise RuntimeError(f"{path.name} failed at 31 units")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--encoder", type=Path, default=ROOT / "build/wtime-conformance")
    args = parser.parse_args()
    passed = count = 0
    with tempfile.TemporaryDirectory() as work:
        for name, component, code in programs():
            wat = Path(work) / f"{name}.wat"
            wasm = wat.with_suffix(".wasm")
            wat.write_text(f"(module {code})")
            subprocess.run([args.encoder, "encode", wat, "-o", wasm], check=True)
            if component:
                wasm.write_bytes(command(wasm.read_bytes()))
            reference = minimum(args.oracle, wasm)
            actual = minimum(args.runner, wasm)
            print(f"{name} Rust {reference} Goose {actual}")
            count += 1
            passed += actual == reference
    print(f"{passed}/{count} matched fuel thresholds")
    return int(passed != count)


if __name__ == "__main__":
    raise SystemExit(main())

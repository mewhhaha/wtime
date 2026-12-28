#!/usr/bin/env python3
"""Compare calls through tables in x64 libraries with the C backend: many functions of a type, few, large signatures and traps."""
import argparse
import ctypes
from pathlib import Path
import tempfile

from aot_library import call_export, compile_numeric

# Parameters and results of each type, and how many functions in the table have it.
TYPES = [
    (["i32"], ["i64"], 40),
    (["i64", "i32"], ["i64"], 3),
    ([], ["i32"], 1),
    (["i32", "i64", "f64", "i32", "i64", "f32", "i64", "i32", "i64"], ["i64"], 8),
    (["i64", "i32", "i64"], ["i64", "i32", "f64", "i64", "i32", "i64", "i64", "f32", "i32", "i64", "i64"], 7),
    (["v128", "i64"], ["i64"], 6),
    # Seven that are far from each other, with the many others in between.
    (["f64"], ["i64"], 7),
    (["i32", "i32"], ["i32"], 150),
    # Nine that are too far from each other for a list of jumps.
    (["i64"], ["i64"], 9),
]


def to_i64(kind, value):
    return {"i32": f"(i64.extend_i32_u {value})", "i64": value, "f32": f"(i64.extend_i32_u (i32.reinterpret_f32 {value}))",
            "f64": f"(i64.reinterpret_f64 {value})", "v128": f"(i64x2.extract_lane 1 {value})"}[kind]


def from_i64(kind, value):
    return {"i32": f"(i32.wrap_i64 {value})", "i64": value, "f32": f"(f32.convert_i32_s (i32.wrap_i64 {value}))",
            "f64": f"(f64.convert_i64_s {value})", "v128": f"(i64x2.splat {value})"}[kind]


def module(first):
    """The Wasm text, the exports and the size of the table. Each export takes a place in the table, which is the first or
    the second one of the module."""
    types, functions, table, exports = [], [], [], []
    order = [t for t, (_, _, count) in enumerate(TYPES) for _ in range(count)]
    # Functions of different types take turns, so that the numbers of one type have gaps.
    order = [t for start in range(5) for t in order[start::5]]
    for t, (params, results, _) in enumerate(TYPES):
        types.append(f"(type $t{t} (func (param {' '.join(params)}) (result {' '.join(results)})))")
    for n, t in enumerate(order):
        params, results, _ = TYPES[t]
        body = f"(i64.const {n * 77 + 5})"
        for k, kind in enumerate(params):
            body = f"(i64.add (i64.mul {body} (i64.const {2 * k + 31})) {to_i64(kind, f'(local.get {k})')})"
        # Some functions change memory, so callers must read it again.
        store = f"(i64.store (i32.const 8) (i64.add (i64.load (i32.const 8)) (i64.const {n + 1})))" if n % 3 == 0 else ""
        values = " ".join(from_i64(kind, f"(i64.shr_u (local.get $h) (i64.const {k}))") for k, kind in enumerate(results))
        functions.append(f"(func $f{n} (type $t{t}) (local $h i64) {store} (local.set $h {body}) {values})")
        table.append(f"$f{n}")
        if n % 7 == 6:
            table.append(None)
    for t, (params, results, _) in enumerate(TYPES):
        # Enough values live across the call that some are in registers and some are not.
        keep = " ".join(f"(local.set $k{k} (i64.mul (i64.extend_i32_u (local.get $x)) (i64.const {k * 9 + 3})))" for k in range(12))
        arguments = " ".join(from_i64(kind, f"(local.get $k{k})") for k, kind in enumerate(params))
        call = f"(i64.load (i32.const 8)) (local.set $h) {arguments} (call_indirect (type $t{t}) (local.get $x))"
        take = " ".join(f"(local.set $r{k})" for k in reversed(range(len(results))))
        mix = lambda value: f"(local.set $h (i64.add (i64.mul (local.get $h) (i64.const 1000003)) {value}))"
        use = " ".join(mix(to_i64(kind, f"(local.get $r{k})")) for k, kind in enumerate(results))
        use += mix("(i64.load (i32.const 8))") + " ".join(mix(f"(local.get $k{k})") for k in range(12))
        kept = " ".join(f"(local $k{k} i64)" for k in range(12))
        got = " ".join(f"(local $r{k} {kind})" for k, kind in enumerate(results))
        exports.append(f"once{t}")
        functions.append(f'(func (export "once{t}") (param $x i32) (result i64) (local $h i64) {kept} {got} {keep} {call} {take} {use} (local.get $h))')
        # Again in a loop, with the same place each time.
        exports.append(f"often{t}")
        functions.append(f"""(func (export "often{t}") (param $x i32) (result i64) (local $h i64) (local $n i32) {kept} {got} {keep}
  (loop $again {call} {take} {use} (local.set $n (i32.add (local.get $n) (i32.const 1))) (br_if $again (i32.lt_u (local.get $n) (i32.const 5))))
  (local.get $h))""")
    size = len(table) + 2
    entries = " ".join("(ref.null func)" if f is None else f"(ref.func {f})" for f in table)
    # With a table in front of it, the entries do not start at the first place.
    front = "" if first else "(table 3 funcref)"
    text = f"""(module {' '.join(types)} (memory (export "memory") 1 1) {front} (table $t {size} funcref)
  (elem (table $t) (i32.const 0) funcref {entries}) {chr(10).join(functions).replace('(call_indirect ', '(call_indirect $t ')})"""
    return text, exports, size


def results(api, exports, size):
    out = []
    for name in exports:
        trap = ctypes.c_uint8()
        ctx = api.wtime_aot_new(None, None, 0, ctypes.byref(trap))
        assert ctx, trap.value
        out.append([call_export(api, ctx, name.encode(), x) for x in [*range(size + 2), 1 << 30, (1 << 32) - 1]])
        api.wtime_aot_drop(ctx)
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=Path("build/wtime-aot"), type=Path)
    args = parser.parse_args()
    for first in (False, True):
        source, exports, size = module(first)
        with tempfile.TemporaryDirectory() as folder:
            tmp = Path(folder)
            expected = results(compile_numeric(args.aot, tmp, "reference", source, "c", ["--c-opt", "O1"]), exports, size)
            assert all(any(status == 0 for status, _ in values) and any(status != 0 for status, _ in values) for values in expected)
            for n, flags in enumerate((["--guard-pages"], ["--guard-pages", "--target-cpu", "x86-64-v2"], [])):
                actual = results(compile_numeric(args.aot, tmp, f"x64-{n}", source, "x64", flags), exports, size)
                bad = [name for name, e, a in zip(exports, expected, actual) if e != a]
                if bad:
                    raise SystemExit(f"{' '.join(flags) or 'no options'}, table {'first' if first else 'second'}: "
                                     f"{' '.join(bad)} differ from the C backend")
    print(f"calls through a table match the C backend for {len(TYPES)} types and {size + 4} places")


if __name__ == "__main__":
    main()

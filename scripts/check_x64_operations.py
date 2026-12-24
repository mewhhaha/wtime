#!/usr/bin/env python3
"""Compare every scalar and vector operation of x64 libraries with the C backend, on many operands."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes
import os
from pathlib import Path
import struct
import tempfile

from aot_library import call_export, compile_numeric
from check_x64_vectors import BINARY, FLOAT_BINARY, FLOAT_UNARY, UNARY

SCALAR_FLOAT_UNARY = FLOAT_UNARY
SCALAR_FLOAT_BINARY = "add sub mul div min max copysign".split()
INTEGER_COMPARE = "eq ne lt_s lt_u gt_s gt_u le_s le_u ge_s ge_u".split()
FLOAT_COMPARE = "eq ne lt gt le ge".split()
KINDS = ["i32", "i64", "f32", "f64", "v128"]
EXACT = {"abs", "neg", "copysign", "pmin", "pmax"}  # these keep the bits of a NaN


def operations():
    """The name of each operation, its operands, its result, and whether a NaN of the result has no fixed bits."""
    ops = []
    for t in ("i32", "i64"):
        for o in "add sub mul and or xor shl shr_s shr_u rotl rotr".split():
            ops.append((f"{t}.{o}", [t, t], t, False))
        for o in ("div_s", "div_u", "rem_s", "rem_u"):
            ops.append((f"{t}.{o}", [t, t], t, False))
        for o in INTEGER_COMPARE:
            ops.append((f"{t}.{o}", [t, t], "i32", False))
        for o in ["clz", "ctz", "popcnt", "extend8_s", "extend16_s"] + (["extend32_s"] if t == "i64" else []):
            ops.append((f"{t}.{o}", [t], t, False))
        ops.append((f"{t}.eqz", [t], "i32", False))
        for f in ("f32", "f64"):
            for s in "su":
                ops.append((f"{t}.trunc_{f}_{s}", [f], t, False))
                ops.append((f"{t}.trunc_sat_{f}_{s}", [f], t, False))
                ops.append((f"{f}.convert_{t}_{s}", [t], f, False))
    for f in ("f32", "f64"):
        for o in SCALAR_FLOAT_UNARY:
            ops.append((f"{f}.{o}", [f], f, o not in EXACT))
        for o in SCALAR_FLOAT_BINARY:
            ops.append((f"{f}.{o}", [f, f], f, o not in EXACT))
        for o in FLOAT_COMPARE:
            ops.append((f"{f}.{o}", [f, f], "i32", False))
    ops += [("i32.wrap_i64", ["i64"], "i32", False), ("i64.extend_i32_s", ["i32"], "i64", False), ("i64.extend_i32_u", ["i32"], "i64", False),
            ("f32.demote_f64", ["f64"], "f32", True), ("f64.promote_f32", ["f32"], "f64", True),
            ("i32.reinterpret_f32", ["f32"], "i32", False), ("i64.reinterpret_f64", ["f64"], "i64", False),
            ("f32.reinterpret_i32", ["i32"], "f32", False), ("f64.reinterpret_i64", ["i64"], "f64", False)]
    ops += [("select", [t, t, "i32"], t, False) for t in KINDS]
    vectors = set(BINARY)
    for shape in ("i8x16", "i16x8", "i32x4"):
        vectors.update(f"{shape}.{o}" for o in INTEGER_COMPARE)
    vectors.update(f"i64x2.{o}" for o in ("eq", "ne", "lt_s", "gt_s", "le_s", "ge_s"))
    vectors.update(f"{f}.{o}" for f in ("f32x4", "f64x2") for o in FLOAT_COMPARE)
    widen = [("i16x8", "i8x16"), ("i32x4", "i16x8"), ("i64x2", "i32x4")]
    vectors.update(f"{w}.extmul_{h}_{n}_{s}" for w, n in widen for h in ("low", "high") for s in "su")
    ops += [(o, ["v128", "v128"], "v128", False) for o in sorted(vectors)]
    unary = set(UNARY) | {f"{w}.extend_{h}_{n}_{s}" for w, n in widen for h in ("low", "high") for s in "su"}
    unary |= {f"{w}.extadd_pairwise_{n}_{s}" for w, n in widen[:2] for s in "su"}
    unary |= {f"f32x4.convert_i32x4_{s}" for s in "su"} | {f"f64x2.convert_low_i32x4_{s}" for s in "su"} | {f"i32x4.trunc_sat_f64x2_{s}_zero" for s in "su"}
    ops += [(o, ["v128"], "v128", False) for o in sorted(unary)]
    ops += [("f32x4.demote_f64x2_zero", ["v128"], "v128", "f32x4"), ("f64x2.promote_low_f32x4", ["v128"], "v128", "f64x2")]
    for f in ("f32x4", "f64x2"):
        ops += [(f"{f}.{o}", ["v128"], "v128", o not in EXACT and f) for o in FLOAT_UNARY]
        ops += [(f"{f}.{o}", ["v128", "v128"], "v128", o not in EXACT and f) for o in FLOAT_BINARY]
    ops.append(("v128.bitselect", ["v128", "v128", "v128"], "v128", False))
    ops.append(("v128.any_true", ["v128"], "i32", False))
    for shape, element, lanes in (("i8x16", "i32", 16), ("i16x8", "i32", 8), ("i32x4", "i32", 4), ("i64x2", "i64", 2), ("f32x4", "f32", 4), ("f64x2", "f64", 2)):
        ops.append((f"{shape}.splat", [element], "v128", False))
        for lane in range(lanes):
            ops.append((f"{shape}.replace_lane {lane}", ["v128", element], "v128", False))
            for sign in ("_s", "_u") if lanes > 4 else ("",):
                ops.append((f"{shape}.extract_lane{sign} {lane}", ["v128"], element, False))
        if shape[0] == "i":
            ops += [(f"{shape}.{o}", ["v128"], "i32", False) for o in ("all_true", "bitmask")]
            ops += [(f"{shape}.{o}", ["v128", "i32"], "v128", False) for o in ("shl", "shr_s", "shr_u")]
    for lanes in shuffles():
        ops.append((f"i8x16.shuffle {' '.join(map(str, lanes))}", ["v128", "v128"], "v128", False))
    return ops


def shuffles():
    """The patterns that have an instruction of their own, and some that do not."""
    def wide(size, picks):
        return [size * p + k for p in picks for k in range(size)]
    out = [list(range(16)), list(range(16, 32)), list(range(15, -1, -1)), [0] * 16, [17] * 16, [5, 19, 7, 31, 2, 2, 16, 9, 30, 0, 11, 24, 1, 8, 28, 13]]
    out += [[k + shift for k in range(16)] for shift in (1, 2, 4, 7, 8, 12, 15)]
    out += [[(k + shift) % 32 for k in range(16)] for shift in (17, 20, 24, 28, 31)]
    out += [[(k + 4) % 16 for k in range(16)], [k if k % 2 else k + 16 for k in range(16)], [k if k & 4 else k + 16 for k in range(16)]]
    for size in (1, 2, 4, 8):
        half = 8 // size
        out.append(wide(size, [p for k in range(half) for p in (k, k + 2 * half)]))
        out.append(wide(size, [p for k in range(half) for p in (k + half, k + 3 * half)]))
        out.append(wide(size, [p for k in range(half) for p in (k + 2 * half, k)]))
        out.append(wide(size, range(0, 4 * half, 2)))
        out.append(wide(size, range(1, 4 * half, 2)))
    out += [wide(4, p) for p in ([0, 0, 0, 0], [3, 2, 1, 0], [0, 2, 5, 7], [6, 4, 3, 1], [0, 5, 2, 7], [2, 3, 6, 7], [7, 7, 7, 7])]
    out += [wide(2, p) for p in ([0, 0, 0, 0, 0, 0, 0, 0], [3, 2, 1, 0, 4, 5, 6, 7], [0, 1, 2, 3, 7, 6, 5, 4], [0, 9, 2, 11, 4, 13, 6, 15], [1, 0, 3, 2, 5, 4, 7, 6])]
    return out


def table():
    """Operands of 16 bytes that are interesting to some kind of lane."""
    f32 = [0.0, -0.0, 1.0, -1.5, 0.5, 2.5, 3.5, -2.5, float("inf"), float("-inf"), 2147483648.0, -2147483648.0, 4294967296.0, 4294967040.0,
           2147483520.0, 1e10, -3e20, 0.1, -0.9, 1e-45, 9.2233720368547758e18, 18446742974197923840.0, 8388609.0, -8388607.5]
    f64 = [0.0, -0.0, 0.5, -0.999, 1.5, 2.5, float("inf"), float("-inf"), 2147483647.5, 2147483648.0, -2147483648.9, -2147483649.0, 4294967295.9,
           4294967296.0, 9223372036854774784.0, 9223372036854775808.0, 18446744073709549568.0, 18446744073709551616.0, 1e300, -1e-300]
    out = [struct.pack("<4f", *f32[k:k + 4]) for k in range(0, len(f32), 4)]
    out += [struct.pack("<4f", *(f32[(k * 5 + j * 7) % len(f32)] for j in range(4))) for k in range(6)]
    out += [struct.pack("<2d", *f64[k:k + 2]) for k in range(0, len(f64), 2)]
    out += [struct.pack("<2d", f64[k + 1], f64[k]) for k in range(0, len(f64), 2)]
    out += [struct.pack("<4I", 0x7FC00000, 0xFFC00001, 0x7F800001, 0x3F800000), struct.pack("<2Q", 0x7FF8000000000000, 0xFFF0000000000001)]
    out += [struct.pack("<4I", 0, 1, 2, 0xFFFFFFFF), struct.pack("<4I", 0x80000000, 0x7FFFFFFF, 31, 32), struct.pack("<4I", 0xFFFFFFFF, 0, 0x80000000, 7)]
    out += [struct.pack("<2Q", 2**63, 2**64 - 1), struct.pack("<2Q", 2**63 - 1, 1), struct.pack("<2Q", 63, 64), struct.pack("<2Q", 2**32, 2**31)]
    out += [bytes([0, 127, 128, 255, 1, 254, 129, 126] * 2), bytes(range(16)), bytes(range(8, 24)), b"\xff" * 16, bytes(16), b"\x80" * 16]
    out += [struct.pack("<8H", 0, 0x7FFF, 0x8000, 0xFFFF, 1, 255, 256, 0x8001), struct.pack("<2Q", 0x9E3779B97F4A7C15, 0xC2B2AE3D27D4EB4F)]
    return out


CONSTANTS = {
    "i32": ["0", "1", "-1", "8", "33", "0x80000000", "0xFF", "3", "7", "10", "-2", "-8", "-7", "641", "1000000007", "0x7FFFFFFF", "0x80000001", "-2147483647", "0xFFFFFFFE"],
    "i64": ["0", "1", "-1", "16", "65", "0x8000000000000000", "0xFFFFFFFF", "7", "-2", "-8", "0x4000000000000000", "0x80000000"],
    "f32": ["0", "-0", "1", "2147483648", "nan"], "f64": ["0", "-0", "1", "9223372036854775808", "nan"],
    "v128": ["i64x2 0 0", "i64x2 -1 -1", "i64x2 0 0x8000000000000000", "i64x2 -1 0", "i16x8 1 1 1 1 1 1 1 1", "i32x4 0x3F800000 0x3F800000 0x3F800000 0x3F800000", "i8x16 0 9 2 11 4 128 6 255 8 1 10 3 12 5 14 7"],
}
MIX = {
    "i32": "(i64.extend_i32_u {})", "i64": "{}", "f32": "(i64.extend_i32_u (i32.reinterpret_f32 {}))", "f64": "(i64.reinterpret_f64 {})",
}


def mix(kind, value):
    if kind != "v128":
        return f"(call $mix {MIX[kind].format(value)})"
    return f"(local.set $r {value}) (call $mix (i64x2.extract_lane 0 (local.get $r))) (call $mix (i64x2.extract_lane 1 (local.get $r)))"


def clean(kind, nan, value):
    """The bits of a computed NaN may differ, so replace it."""
    if not nan:
        return value
    if kind == "v128":
        return f"(call $clean_{nan} {value})"
    return f"(call $clean_{kind} {value})"


def functions(ops):
    """(name, may trap, text): one loop over all operands for each shape of each operation."""
    out = []
    count = len(table())
    for n, (op, operands, result, nan) in enumerate(ops):
        traps = "div_" in op or "rem_" in op or ".trunc_f" in op
        letters = "abc"[:len(operands)]
        load = lambda k: f"({operands[k]}.load offset={1024 + 16 * (3 * k)} (local.get ${'pqp'[k]}))"
        bodies = []
        gets = [f"(local.get ${x})" for x in letters]
        apply = lambda values: clean(result, nan, f"({op} {' '.join(values)})")
        bodies.append(mix(result, apply(gets)))
        bodies.append(mix(result, apply(gets)) + " ".join(mix(k, v) for k, v in zip(operands, gets)))
        bodies.append(mix(result, apply([load(k) for k in range(len(operands))])))
        for k, kind in enumerate(operands):
            for c in CONSTANTS[kind]:
                values = list(gets)
                values[k] = f"({kind}.const {c})"
                bodies.append(mix(result, apply(values)) + (mix(operands[k - 1], gets[k - 1]) if len(operands) > 1 else ""))
        if op == "i8x16.min_u" or op == "i16x8.min_u" or op == "i32x4.min_u":  # the size of a number, or nearly
            for c in ("0 0", "0 -1", "-1 0"):
                bodies.append(mix(result, apply([gets[0], f"({op.split('.')[0]}.sub (v128.const i64x2 {c}) {gets[0]})"])))
        if op == "v128.bitselect":
            bodies.append(mix(result, apply([gets[0], gets[1], gets[0]])))
            bodies.append(mix(result, apply([gets[0], gets[1], gets[1]])))
        if len(operands) > 1 and operands[0] == operands[1]:
            bodies.append(mix(result, apply([gets[0], gets[0], *gets[2:]])))
            bodies.append(f"(local.set $a {apply(gets)}) {mix(result, apply(gets))}" if result == operands[0] else f"(local.set $a {gets[1]}) {mix(result, apply(gets))}")
        if result == "i32":
            bodies.append(f"(if {apply(gets)} (then (call $mix (i64.const 5))) (else (call $mix (i64.const 6))))")
            bodies.append(f"(if (i32.eqz {apply(gets)}) (then (call $mix (i64.const 5))))")
            bodies.append(mix("i64", f"(select (i64.const 3) (local.get $h) {apply(gets)})"))
            bodies.append(mix("v128", f"(select (v128.load (local.get $p)) (v128.load (local.get $q)) {apply(gets)})"))
            bodies.append(f"(if (i32.and {apply(gets)} (i32.lt_u (local.get $p) (local.get $q))) (then (call $mix (i64.const 5))))")
            bodies.append(f"(if (i32.or {apply(gets)} (i32.lt_u (local.get $p) (local.get $q))) (then (call $mix (i64.const 5))))")
        for shape, body in enumerate(bodies):
            sets = " ".join(f"(local.set ${x} {load(k)})" for k, x in enumerate(letters))
            local = " ".join(f"(local ${x} {t})" for x, t in zip(letters, operands))
            body = body.replace("(call $mix ", "(local.set $h (call $mix (local.get $h) ")
            # Close the added parenthesis of each call.
            body = close(body)
            name = f"f{n}_{shape}"
            head = f'(func (export "{name}") (param $x i32) (result i64) {local} (local $p i32) (local $q i32) (local $h i64) (local $r v128)'
            if traps:
                text = f"""{head}
    (local.set $p (i32.mul (i32.div_u (local.get $x) (i32.const {count})) (i32.const 16)))
    (local.set $q (i32.mul (i32.rem_u (local.get $x) (i32.const {count})) (i32.const 16)))
    {sets} {body} (local.get $h))"""
            else:
                text = f"""{head}
    (loop $outer (local.set $q (i32.const 0))
      (loop $inner
        {sets} {body}
        (br_if $inner (i32.lt_u (local.tee $q (i32.add (local.get $q) (i32.const 16))) (i32.const {16 * count}))))
      (br_if $outer (i32.lt_u (local.tee $p (i32.add (local.get $p) (i32.const 16))) (i32.const {16 * count}))))
    (local.get $h))"""
            out.append((name, traps, len(operands) > 1, f"{op}, shape {shape}: {' '.join(body.split())}", text))
    return out


def close(body):
    marker, out, k = "(local.set $h (call $mix (local.get $h) ", [], 0
    while (at := body.find(marker, k)) >= 0:
        out.append(body[k:at])
        end, depth = at + len(marker), 2
        while depth > 1:  # up to the parenthesis that ended the call
            depth += {"(": 1, ")": -1}.get(body[end], 0)
            end += 1
        out.append(body[at:end] + ")")
        k = end
    return "".join(out) + body[k:]


def module(texts):
    rows = table()
    data = b"".join(rows) * 2  # operands are also read past the last row
    clean_scalar = "".join(f"""(func $clean_{t} (param {t}) (result {t})
    (if (result {t}) ({t}.eq (local.get 0) (local.get 0)) (then (local.get 0)) (else ({t}.const 7))))""" for t in ("f32", "f64"))
    clean_vector = "".join(f"""(func $clean_{t} (param v128) (result v128)
    (v128.and (local.get 0) ({t}.eq (local.get 0) (local.get 0))))""" for t in ("f32x4", "f64x2"))
    text = "".join(f"\\{b:02x}" for b in data)
    return f"""(module (memory (export "memory") 1 1) (data (i32.const 0) "{text}") (data (i32.const 1024) "{text}")
  (func $mix (param i64) (param i64) (result i64) (i64.add (i64.xor (i64.mul (local.get 0) (i64.const 0x9E3779B97F4A7C15))
    (i64.shr_u (local.get 0) (i64.const 29))) (local.get 1)))
  {clean_scalar} {clean_vector}
  {chr(10).join(texts)})"""


def results(api, group):
    trap = ctypes.c_uint8()
    ctx = api.wtime_aot_new(None, None, 0, ctypes.byref(trap))
    assert ctx, trap.value
    out = []
    count = len(table())
    for name, traps, binary, _, _ in group:
        inputs = [0] if not traps else range(0, count * count, 1 if binary else count)
        out.append([call_export(api, ctx, name.encode(), x) for x in inputs])
    api.wtime_aot_drop(ctx)
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=Path("build/wtime-aot"), type=Path)
    parser.add_argument("--only", help="check only operations with this text in their name")
    parser.add_argument("--jobs", default=os.cpu_count(), type=int)
    parser.add_argument("--target-cpu", action="append", help="check only these processors")
    args = parser.parse_args()
    flags = set(Path("/proc/cpuinfo").read_text().split("flags", 1)[1].split("\n", 1)[0].split())
    targets = ["x86-64-v2"]
    if {"avx2", "bmi1", "bmi2", "fma", "movbe"} <= flags:
        targets.append("x86-64-v3")
        if {"avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"} <= flags:
            targets.append("x86-64-v4")
    targets = args.target_cpu or targets
    ops = [op for op in operations() if not args.only or args.only in op[0]]
    made = functions(ops)
    groups = [made[k:k + 150] for k in range(0, len(made), 150)]

    def check(group):
        bad = []
        source = module([text for *_, text in group])
        with tempfile.TemporaryDirectory() as folder:
            tmp = Path(folder)
            expected = results(compile_numeric(args.aot, tmp, "reference", source, "c", ["--c-opt", "O1"]), group)
            for cpu in targets:
                actual = results(compile_numeric(args.aot, tmp, cpu, source, "x64", ["--target-cpu", cpu, "--guard-pages"]), group)
                bad += [f"{cpu}: {f[3]}" for f, e, a in zip(group, expected, actual) if e != a]
        return bad

    with ThreadPoolExecutor(args.jobs) as pool:
        bad = [line for part in pool.map(check, groups) for line in part]
    for line in bad[:40]:
        print(line)
    if bad:
        raise SystemExit(f"{len(bad)} of {len(made) * len(targets)} functions differ from the C backend")
    print(f"{len(ops)} operations in {len(made)} functions match the C backend on {', '.join(targets)}")


if __name__ == "__main__":
    main()

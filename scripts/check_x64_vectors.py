"""Compare random vector programs from the x64 backend with the C backend."""
import argparse
import ctypes
from pathlib import Path
import random
import subprocess
import tempfile

from aot_library import call_export, compile_numeric

BINARY = """v128.and v128.or v128.xor v128.andnot i8x16.swizzle
i8x16.add i8x16.sub i8x16.add_sat_s i8x16.add_sat_u i8x16.sub_sat_s i8x16.sub_sat_u i8x16.min_s i8x16.min_u
i8x16.max_s i8x16.max_u i8x16.avgr_u i8x16.eq i8x16.ne i8x16.lt_s i8x16.lt_u i8x16.gt_s i8x16.gt_u i8x16.le_s
i8x16.le_u i8x16.ge_s i8x16.ge_u i8x16.narrow_i16x8_s i8x16.narrow_i16x8_u
i16x8.add i16x8.sub i16x8.mul i16x8.add_sat_s i16x8.add_sat_u i16x8.sub_sat_s i16x8.sub_sat_u i16x8.min_s
i16x8.min_u i16x8.max_s i16x8.max_u i16x8.avgr_u i16x8.q15mulr_sat_s i16x8.eq i16x8.ne i16x8.lt_s i16x8.gt_u
i16x8.le_u i16x8.ge_s i16x8.narrow_i32x4_s i16x8.narrow_i32x4_u i16x8.extmul_low_i8x16_s i16x8.extmul_high_i8x16_u
i32x4.add i32x4.sub i32x4.mul i32x4.min_s i32x4.min_u i32x4.max_s i32x4.max_u i32x4.dot_i16x8_s i32x4.eq
i32x4.ne i32x4.lt_s i32x4.gt_u i32x4.le_u i32x4.ge_s i32x4.extmul_low_i16x8_u i32x4.extmul_high_i16x8_s
i64x2.add i64x2.sub i64x2.mul i64x2.eq i64x2.ne i64x2.lt_s i64x2.ge_s i64x2.extmul_low_i32x4_u i64x2.extmul_high_i32x4_s
f32x4.eq f32x4.ne f32x4.lt f32x4.ge f64x2.eq f64x2.gt f64x2.le""".split()
UNARY = """v128.not i8x16.abs i8x16.neg i8x16.popcnt i16x8.abs i16x8.neg i32x4.abs i32x4.neg i64x2.abs i64x2.neg
i16x8.extend_low_i8x16_s i16x8.extend_high_i8x16_u i32x4.extend_low_i16x8_u i32x4.extend_high_i16x8_s
i64x2.extend_low_i32x4_s i64x2.extend_high_i32x4_u i16x8.extadd_pairwise_i8x16_u i32x4.extadd_pairwise_i16x8_s
i32x4.trunc_sat_f32x4_s i32x4.trunc_sat_f32x4_u i32x4.trunc_sat_f64x2_s_zero""".split()
FLOAT_BINARY = "add sub mul div min max pmin pmax".split()
FLOAT_UNARY = "abs neg sqrt ceil floor trunc nearest".split()
LANES = {8: 16, 16: 8, 32: 4, 64: 2}
LOADS = ["v128.load"] + [f"v128.load{n}_splat" for n in LANES] + ["v128.load32_zero", "v128.load64_zero"] + [
    f"v128.load{shape}_{sign}" for shape in ("8x8", "16x4", "32x2") for sign in "su"]
WIDTH = {"v128.load": 16, "v128.load8_splat": 1, "v128.load16_splat": 2, "v128.load32_splat": 4, "v128.load32_zero": 4}


class Program:
    def __init__(self, seed, wide, traps):
        self.random = random.Random(seed)
        self.wide = wide
        self.traps = traps
        self.index = "i64" if wide else "i32"

    def pick(self, *items):
        return self.random.choice(items)

    def address(self, width):
        r = self.random
        offset = r.randrange(4) * r.randrange(64)
        # Without masking, some runs reach the last page's end and must trap there.
        mask = 0x1FFFF if self.traps and r.random() < .02 else 0x3FFF
        base = self.pick("(local.get $p)", f"(i32.mul (local.get $i) (i32.const {width}))",
                         f"(i32.add (local.get $p) (i32.const {r.randrange(256)}))")
        base = f"(i32.and {base} (i32.const {mask}))"
        if self.wide:
            base = f"(i64.extend_i32_u {base})"
        return f"offset={offset} {base}" if offset else base

    def constant(self):
        r = self.random
        form = r.randrange(5)
        if form == 0:
            return "(v128.const i64x2 0 0)"
        if form == 1:
            return "(v128.const i8x16 " + " ".join(str(r.randrange(32)) for _ in range(16)) + ")"
        if form == 2:
            return "(v128.const f32x4 " + " ".join([str(r.randrange(-40, 40) / 8)] * 4) + ")"
        if form == 3:
            return "(v128.const i16x8 " + " ".join([str(r.randrange(65536))] * 8) + ")"
        return "(v128.const i32x4 " + " ".join(str(r.getrandbits(32)) for _ in range(4)) + ")"

    def leaf(self):
        r = self.random
        if r.random() < .7:
            return f"(local.get $v{r.randrange(14)})"
        return self.constant()

    def block(self, depth):
        """A vector that a block, an if or a select returns."""
        r = self.random
        form = r.randrange(3)
        test = f"(i32.and {self.scalar(0)} (i32.const {1 << r.randrange(8)}))"
        if form == 0:
            return f"(select {self.vector(depth)} {self.vector(depth)} {test})"
        if form == 1:
            return f"(if (result v128) {test} (then {self.vector(depth)}) (else {self.vector(depth)}))"
        return f"(block (result v128) (drop (br_if 0 {self.vector(depth)} {test})) {self.vector(depth)})"

    def scalar(self, depth):
        """An i32 or i64 taken from a vector or a local."""
        r = self.random
        form = r.randrange(5)
        if form == 0:
            return "(local.get $p)"
        if form == 1:
            return f"(i32x4.extract_lane {r.randrange(4)} {self.vector(depth)})"
        if form == 2:
            return f"(i16x8.extract_lane_{self.pick('s', 'u')} {r.randrange(8)} {self.vector(depth)})"
        if form == 3:
            return f"({self.pick('i8x16', 'i16x8', 'i32x4', 'i64x2')}.{self.pick('all_true', 'bitmask')} {self.vector(depth)})"
        return f"(v128.any_true {self.vector(depth)})"

    def floats(self, shape, depth):
        r = self.random
        form = r.random()
        if depth == 0 or form < .2:
            return self.leaf()
        if form < .3:
            source = self.vector(depth - 1)
            return f"(f32x4.convert_i32x4_{self.pick('s', 'u')} {source})" if shape == "f32x4" else f"(f64x2.convert_low_i32x4_{self.pick('s', 'u')} {source})"
        if form < .4:
            return f"({shape}.{r.choice(FLOAT_UNARY)} {self.floats(shape, depth - 1)})"
        a = self.floats(shape, depth - 1)
        b = a if r.random() < .15 else self.floats(shape, depth - 1)
        return f"({shape}.{r.choice(FLOAT_BINARY)} {a} {b})"

    def vector(self, depth):
        r = self.random
        form = r.random()
        if depth == 0 or form < .12:
            return self.leaf()
        depth -= 1
        if form < .16:
            return self.block(depth)
        if form < .45:
            a = self.vector(depth)
            b = a if r.random() < .15 else self.vector(depth)
            return f"({r.choice(BINARY)} {a} {b})"
        if form < .53:
            return f"({r.choice(UNARY)} {self.vector(depth)})"
        if form < .62:
            shape = self.pick("f32x4", "f64x2")
            # The bits of a NaN may differ, so replace it by zero.
            return f"(call ${shape} {self.floats(shape, depth + 1)})"
        if form < .70:
            count = f"(i32.const {r.randrange(70)})" if r.random() < .8 else "(local.get $p)"
            return f"({self.pick('i8x16', 'i16x8', 'i32x4', 'i64x2')}.{self.pick('shl', 'shr_s', 'shr_u')} {self.vector(depth)} {count})"
        if form < .75:
            lanes = " ".join(str(r.randrange(32)) for _ in range(16))
            return f"(i8x16.shuffle {lanes} {self.vector(depth)} {self.vector(depth)})"
        if form < .79:
            return f"(v128.bitselect {self.vector(depth)} {self.vector(depth)} {self.vector(depth)})"
        if form < .83:
            return f"(i32x4.{self.pick('splat', f'replace_lane {r.randrange(4)} {self.vector(depth)}')} {self.scalar(depth)})"
        if form < .91:
            name = r.choice(LOADS)
            return f"({name} {self.address(WIDTH.get(name, 8))})"
        if form < .97:
            bits = r.choice(list(LANES))
            return f"(v128.load{bits}_lane {self.lane(bits, 'load')} {self.vector(depth)})"
        # The integer forms that become lane loads.
        if r.random() < .5:
            load = f"(i64.load {self.address(8)})"
            return f"(i64x2.replace_lane {self.pick(0, 1)} (i64x2.splat {load}) (i64.const 0))"
        return (f"(i64x2.replace_lane {r.randrange(2)} {self.constant()} (i64.load (local.get $q)))")

    def lane(self, bits, kind):
        address = self.address(bits // 8)
        lane = str(self.random.randrange(LANES[bits]))
        if address.startswith("offset="):
            offset, base = address.split(" ", 1)
            return f"{offset} {lane} {base}"
        return f"{lane} {address}"

    def statement(self):
        r = self.random
        form = r.random()
        target = f"$v{r.randrange(14)}"
        if form < .05:
            return f"(drop {self.pick(self.vector(2), self.scalar(2), self.block(2))})"
        if form < .10:
            # Nothing reads $dead. The sum lies below it on the stack.
            return (f"(local.set $p (i32.add (local.get $p) (block (result i32) (i32.xor (local.get $i) (i32.const 5))"
                    f" (local.set $dead {self.block(1)}) (i32.add {self.scalar(1)}))))")
        if form < .15:
            op = r.choice("add sub mul min max".split())
            value = self.pick("(f64.convert_i32_u (local.get $i))", f"(f64.promote_f32 (f32.convert_i32_s {self.scalar(1)}))",
                              f"(f64.const {r.randrange(-9, 9)}.5)")
            return f"(local.set $f (f64.{op} (local.get $f) {value}))"
        if form < .18:
            return f"(local.set {target} (call $f64x2 (f64x2.splat (local.get $f))))"
        if form < .62:
            return f"(local.set {target} {self.vector(3)})"
        if form < .70:
            return f"(local.set $v{r.randrange(14)} (local.tee {target} {self.vector(2)}))"
        if form < .78:
            return f"(v128.store {self.address(16)} {self.vector(2)})"
        if form < .86:
            bits = r.choice(list(LANES))
            return f"(v128.store{bits}_lane {self.lane(bits, 'store')} {self.vector(2)})"
        if form < .92:
            shape, store = self.pick(("i32x4", "i32.store"), ("i64x2", "i64.store"), ("f32x4", "f32.store"), ("f64x2", "f64.store"))
            lane = r.randrange(int(shape[-1]))
            return f"({store} {self.address(8)} ({shape}.extract_lane {lane} {self.vector(2)}))"
        if form < .96:
            return f"(local.set $p (i32.add (local.get $p) {self.scalar(1)}))"
        return f"(if {self.scalar(1)} (then {self.statement()}) (else {self.statement()}))"

    def function(self, name):
        r = self.random
        body = "\n      ".join(self.statement() for _ in range(r.randrange(4, 24)))
        start = "\n    ".join(f"(local.set $v{i} (v128.load offset={i * 16 + 8} ({self.index}.const 0)))" for i in range(14))
        end = "\n    ".join(f"(v128.store offset={i * 16 + 32768} ({self.index}.const 0) (local.get $v{i}))" for i in range(14))
        return f"""(func (export "{name}") (param $p i32) (local $i i32) (local $q {self.index}) (local $f f64) (local $dead v128)
    (local {" ".join(f"$v{i} v128) (local" for i in range(13))} $v13 v128)
    (local.set $q ({self.index}.const {r.randrange(4096)}))
    {start}
    (loop $again
      {body}
      (br_if $again (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const {r.randrange(1, 40)}))))
    {end})"""

    def module(self, functions, large):
        kind = "i64 " if self.wide else ""
        # Libraries over 64 KiB with at least 16 functions are compiled in parallel.
        padding = f'(data ({self.index}.const 0) "{"x" * 40000}")' * 2 + "(func)" * 16 if large else ""
        return f"""(module (memory (export "memory") {kind}1 1)
  (func $f32x4 (param v128) (result v128)
    (v128.and (local.get 0) (f32x4.eq (local.get 0) (local.get 0))))
  (func $f64x2 (param v128) (result v128)
    (v128.and (local.get 0) (f64x2.eq (local.get 0) (local.get 0))))
  (func (export "fill") (param $x i32) (local $i {self.index})
    (loop $again
      (local.set $x (i32.xor (local.get $x) (i32.shl (local.get $x) (i32.const 13))))
      (local.set $x (i32.xor (local.get $x) (i32.shr_u (local.get $x) (i32.const 17))))
      (local.set $x (i32.xor (local.get $x) (i32.shl (local.get $x) (i32.const 5))))
      (i32.store (local.get $i) (local.get $x))
      (br_if $again ({self.index}.lt_u (local.tee $i ({self.index}.add (local.get $i) ({self.index}.const 4))) ({self.index}.const 65536)))))
  (func (export "hash") (param i32) (result i64) (local $i {self.index}) (local $h i64)
    (loop $again
      (local.set $h (i64.add (i64.xor (i64.mul (local.get $h) (i64.const 0x9E3779B97F4A7C15))
        (i64.shr_u (local.get $h) (i64.const 29))) (i64.load (local.get $i))))
      (br_if $again ({self.index}.lt_u (local.tee $i ({self.index}.add (local.get $i) ({self.index}.const 8))) ({self.index}.const 65536))))
    (local.get $h))
  """ + "\n  ".join(self.function(f"f{i}") for i in range(functions)) + padding + ")"


def results(api, functions, seed):
    """Every trap and the memory after every call."""
    trap = ctypes.c_uint8()
    ctx = api.wtime_aot_new(None, None, 0, ctypes.byref(trap))
    assert ctx, trap.value
    out = []
    for run in range(3):
        value = seed * 7919 + run * 104729 + 1
        assert not call_export(api, ctx, b"fill", value)[0]
        for i in range(functions):
            status, code = call_export(api, ctx, b"f%d" % i, value * (i + 3) & 0xFFFFFFFF)
            out.append((i, status and code, call_export(api, ctx, b"hash", 0)[1]))
    api.wtime_aot_drop(ctx)
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=Path("build/wtime-aot"), type=Path)
    parser.add_argument("--seed", default=0, type=int)
    parser.add_argument("--modules", default=12, type=int)
    parser.add_argument("--functions", default=12, type=int)
    args = parser.parse_args()
    flags = set(Path("/proc/cpuinfo").read_text().split("flags", 1)[1].split("\n", 1)[0].split())
    targets = ["x86-64-v2"]
    if {"avx2", "bmi1", "bmi2", "fma", "movbe"} <= flags:
        targets.append("x86-64-v3")
        if {"avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"} <= flags:
            targets.append("x86-64-v4")
    variants = [["--target-cpu", cpu, *extra] for cpu in targets for extra in ([], ["--guard-pages"])]
    variants.append(["--target-cpu", targets[-1], "--baseline"])
    variants.append(["--target-cpu", targets[-1], "--spectre-mitigations"])
    traps = 0
    for seed in range(args.seed, args.seed + args.modules):
        wide = seed % 3 == 2
        source = Program(seed, wide, True).module(args.functions, seed % 4 == 1)
        with tempfile.TemporaryDirectory() as folder:
            tmp = Path(folder)
            expected = results(compile_numeric(args.aot, tmp, "reference", source), args.functions, seed)
            traps += sum(1 for _, trap, _ in expected if trap)
            for n, variant in enumerate(variants):
                if wide and "--guard-pages" in variant:
                    continue
                api = compile_numeric(args.aot, tmp, f"x64-{n}", source, "x64", variant)
                actual = results(api, args.functions, seed)
                bad = [(a, b) for a, b in zip(expected, actual) if a != b]
                assert not bad, f"seed {seed}, {' '.join(variant)}: expected and got {bad[0]}"
    assert traps, "no program left its memory"
    print(f"{args.modules * args.functions} random vector programs match the C backend on {', '.join(targets)} ({traps} traps)")


if __name__ == "__main__":
    main()

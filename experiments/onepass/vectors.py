"""Random programs whose v128 values are made, changed and taken apart in every way that onepass knows."""

LANES = {"i32x4": (4, "i32"), "i64x2": (2, "i64"), "f32x4": (4, "f32"), "f64x2": (2, "f64")}
INTS = ["i32x4." + op for op in "add sub mul eq ne lt_s lt_u gt_s gt_u le_s le_u ge_s ge_u".split()]
BITS = ["v128." + op for op in ("and", "or", "xor", "andnot")]
SPECIAL = [0, 1, 2, 31, 32, 0x7FFFFFFF, 0x80000000, 0x80000001, 0xFFFFFFFF, 0x3F800000]


class Function:
    def __init__(self, rng):
        self.rng = rng

    def scalar(self, kind, depth):
        rng, pick = self.rng, self.rng.random()
        if kind in ("f32", "f64"):
            whole = "i" + kind[1:]
            shape = "f32x4" if kind == "f32" else "f64x2"
            if pick < 0.5:
                return f"({kind}.reinterpret_{whole} {self.scalar(whole, depth - 1)})"
            return f"({shape}.extract_lane {rng.randrange(LANES[shape][0])} {self.vector(depth - 1)})"
        if depth <= 0 or pick < 0.2:
            value = rng.choice(SPECIAL) if rng.random() < 0.6 else rng.getrandbits(32)
            return rng.choice([f"({kind}.const {value})", f"(local.get ${kind})", f"(global.get ${kind})"])
        if pick < 0.6:
            shape = "i32x4" if kind == "i32" else "i64x2"
            return f"({shape}.extract_lane {rng.randrange(LANES[shape][0])} {self.vector(depth - 1)})"
        if pick < 0.7:
            other = "f" + kind[1:]
            return f"({kind}.reinterpret_{other} {self.scalar(other, depth - 1)})"
        if pick < 0.8 and kind == "i32":
            return f"(v128.any_true {self.vector(depth - 1)})"
        op = rng.choice(["add", "xor", "mul", "shr_u"])
        return f"({kind}.{op} {self.scalar(kind, depth - 1)} {self.scalar(kind, depth - 1)})"

    def vector(self, depth):
        rng, pick = self.rng, self.rng.random()
        if depth <= 0 or pick < 0.12:
            if rng.random() < 0.3:
                return "(v128.const i32x4 " + " ".join(str(rng.choice(SPECIAL + [rng.getrandbits(32)])) for _ in range(4)) + ")"
            if rng.random() < 0.3:
                return f"(v128.load offset={rng.randrange(8) * 4} (i64.const {rng.randrange(4) * 8}))"
            return f"(local.get $v{rng.randrange(4)})"
        a = self.vector(depth - 1)
        if pick < 0.45:
            return f"({rng.choice(INTS)} {a} {self.vector(depth - 1)})"
        if pick < 0.57:
            return f"({rng.choice(BITS)} {a} {self.vector(depth - 1)})"
        if pick < 0.62:
            return f"(v128.not {a})"
        if pick < 0.69:
            return f"(v128.bitselect {a} {self.vector(depth - 1)} {self.vector(depth - 1)})"
        if pick < 0.79:
            return f"(i32x4.{rng.choice(['shl', 'shr_s', 'shr_u'])} {a} {self.scalar('i32', depth - 1)})"
        if pick < 0.86:
            # Numbers from 1e-19 to 2, so that no result is a NaN, whose bits may differ.
            fit = lambda v: f"(v128.or (v128.and {v} (v128.const i32x4 {' '.join(['0x1fffffff'] * 4)})) (v128.const i32x4 {' '.join(['0x20000000'] * 4)}))"
            return f"(f32x4.{rng.choice(['add', 'sub', 'mul', 'div'])} {fit(a)} {fit(self.vector(depth - 1))})"
        shape = rng.choice(list(LANES))
        count, kind = LANES[shape]
        if pick < 0.95:
            return f"({shape}.replace_lane {rng.randrange(count)} {a} {self.scalar(kind, depth - 1)})"
        return f"({shape}.splat {self.scalar(kind, depth - 1)})"

    def statements(self, count, depth):
        rng, parts = self.rng, []
        for _ in range(count):
            pick = rng.random()
            if pick < 0.55:
                parts.append(f"(local.set $v{rng.randrange(4)} {self.vector(4)})")
            elif pick < 0.7:
                kind = rng.choice(["i32", "i64"])
                parts.append(f"({rng.choice(['local', 'global'])}.set ${kind} {self.scalar(kind, 3)})")
            elif pick < 0.8:
                parts.append(f"(v128.store offset={rng.randrange(8) * 4} (i64.const {rng.randrange(4) * 8}) {self.vector(3)})")
            elif depth > 0:
                parts.append(f"(if {self.scalar('i32', 2)} (then {self.statements(3, depth - 1)}) (else {self.statements(2, depth - 1)}))")
        return " ".join(parts)


def module(rng, count):
    functions, start = [], []
    for i in range(count):
        f = Function(rng)
        show = " ".join(f"(call $show (i64x2.extract_lane {lane} (local.get $v{v})))" for v in range(4) for lane in range(2))
        functions.append(f"""(func $f{i} (param $i32 i32) (param $i64 i64) (local $n i32) (local $v0 v128) (local $v1 v128) (local $v2 v128) (local $v3 v128)
          {f.statements(4, 1)} (loop $again {f.statements(6, 2)}
          (br_if $again (i32.lt_u (local.tee $n (i32.add (local.get $n) (i32.const 1))) (i32.const 3)))) {show})""")
        for _ in range(2):
            start.append(f"(call $f{i} (i32.const {rng.choice(SPECIAL)}) (i64.const {rng.getrandbits(64)}))")
    return f"""(module (import "goose" "print_i64" (func $print (param i64))) (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1) (global $i32 (mut i32) (i32.const 7)) (global $i64 (mut i64) (i64.const -5))
      (func $show (param i64) (call $print (local.get 0)) (call $line))
      {' '.join(functions)}
      (func (export "_start") {' '.join(start)}))"""

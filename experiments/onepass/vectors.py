"""Random programs whose v128 values are made, changed and taken apart in every way that onepass knows."""

LANES = {"i32x4": (4, "i32"), "i64x2": (2, "i64"), "f32x4": (4, "f32"), "f64x2": (2, "f64")}
SMALL = {"i8x16": (16, "i32"), "i16x8": (8, "i32")}
COMPARE = "eq ne lt_s lt_u gt_s gt_u le_s le_u ge_s ge_u"
CLAMP = " min_s min_u max_s max_u"
PRODUCTS = " extmul_low_{0}_s extmul_high_{0}_s extmul_low_{0}_u extmul_high_{0}_u"
SATURATE = " add_sat_s add_sat_u sub_sat_s sub_sat_u avgr_u"


def each(shape, names):
    return [f"{shape}.{name}" for name in names.split()]


INTS = (each("i32x4", "add sub mul " + COMPARE) * 2
        + each("i32x4", CLAMP + " dot_i16x8_s" + PRODUCTS.format("i16x8"))
        + each("i8x16", "add sub swizzle narrow_i16x8_s narrow_i16x8_u " + COMPARE + CLAMP + SATURATE)
        + each("i16x8", "add sub mul q15mulr_sat_s narrow_i32x4_s narrow_i32x4_u " + COMPARE + CLAMP + SATURATE + PRODUCTS.format("i8x16"))
        + each("i64x2", "add sub mul eq ne lt_s gt_s le_s ge_s" + PRODUCTS.format("i32x4"))
        + each("f32x4", "eq ne lt gt le ge") + each("f64x2", "eq ne lt gt le ge"))
WIDER = " extend_low_{0}_s extend_high_{0}_s extend_low_{0}_u extend_high_{0}_u"
UNARY = (["v128.not"] + each("i8x16", "abs neg popcnt") + each("i16x8", "abs neg extadd_pairwise_i8x16_s extadd_pairwise_i8x16_u" + WIDER.format("i8x16"))
         + each("i32x4", "abs neg trunc_sat_f32x4_s trunc_sat_f32x4_u trunc_sat_f64x2_s_zero trunc_sat_f64x2_u_zero extadd_pairwise_i16x8_s extadd_pairwise_i16x8_u"
                + WIDER.format("i16x8"))
         + each("i64x2", "abs neg" + WIDER.format("i32x4"))
         + each("f32x4", "abs neg convert_i32x4_s convert_i32x4_u") + each("f64x2", "abs neg convert_low_i32x4_s convert_low_i32x4_u"))
LOADS = ["v128.load8x8_s", "v128.load8x8_u", "v128.load16x4_s", "v128.load16x4_u", "v128.load32x2_s", "v128.load32x2_u", "v128.load8_splat",
         "v128.load16_splat", "v128.load32_splat", "v128.load64_splat", "v128.load32_zero", "v128.load64_zero"]
BITS = ["v128." + op for op in ("and", "or", "xor", "andnot")]
SPECIAL = [0, 1, 2, 31, 32, 0x7FFFFFFF, 0x80000000, 0x80000001, 0xFFFFFFFF, 0x3F800000]


class Function:
    def __init__(self, rng):
        self.rng = rng
        self.count = rng.choice([4, 4, 18])  # more than there are registers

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
        if pick < 0.75 and kind == "i32":
            shape = rng.choice(list(SMALL))
            return f"({shape}.extract_lane_{rng.choice('su')} {rng.randrange(SMALL[shape][0])} {self.vector(depth - 1)})"
        if pick < 0.85 and kind == "i32":
            shape = rng.choice(["i8x16", "i16x8", "i32x4", "i64x2"])
            return f"({rng.choice(['v128.any_true', shape + '.all_true', shape + '.bitmask'])} {self.vector(depth - 1)})"
        op = rng.choice(["add", "xor", "mul", "shr_u"])
        return f"({kind}.{op} {self.scalar(kind, depth - 1)} {self.scalar(kind, depth - 1)})"

    def vector(self, depth):
        rng, pick = self.rng, self.rng.random()
        if depth <= 0 or pick < 0.12:
            if rng.random() < 0.3:
                return "(v128.const i32x4 " + " ".join(str(rng.choice(SPECIAL + [rng.getrandbits(32)])) for _ in range(4)) + ")"
            if rng.random() < 0.3:
                return f"(v128.load offset={rng.randrange(8) * 4} (i64.const {rng.randrange(4) * 8}))"
            if rng.random() < 0.2:
                return f"({rng.choice(LOADS)} offset={rng.randrange(32)} (i64.const {rng.randrange(4) * 8}))"
            return "(global.get $v128)" if rng.random() < 0.1 else f"(local.get $v{rng.randrange(self.count)})"
        a = self.vector(depth - 1)
        if pick < 0.18:
            b = self.vector(depth - 1)
            form = rng.randrange(3)
            if form == 0:
                return f"(call $mix {a} {self.scalar('i32', depth - 1)} {b})"
            return f"(select {a} {b} {self.scalar('i32', 1)})" if form == 1 else f"(if (result v128) {self.scalar('i32', 1)} (then {a}) (else {b}))"
        if pick < 0.45:
            return f"({rng.choice(INTS)} {a} {self.vector(depth - 1)})"
        if pick < 0.57:
            return f"({rng.choice(BITS)} {a} {self.vector(depth - 1)})"
        if pick < 0.62:
            return f"({rng.choice(UNARY)} {a})"
        if pick < 0.65:
            first = rng.randrange(17)
            order = [rng.randrange(32) for _ in range(16)] if rng.random() < 0.6 else [(first + i) % 32 for i in range(16)]
            return f"(i8x16.shuffle {' '.join(map(str, order))} {a} {self.vector(depth - 1)})"
        if pick < 0.69:
            return f"(v128.bitselect {a} {self.vector(depth - 1)} {self.vector(depth - 1)})"
        if pick < 0.79:
            return f"({rng.choice(['i8x16', 'i16x8', 'i32x4', 'i64x2'])}.{rng.choice(['shl', 'shr_s', 'shr_u'])} {a} {self.scalar('i32', depth - 1)})"
        if pick < 0.86:
            # Numbers from 1e-19 to 2, so that no result is a NaN, whose bits may differ.
            fit = lambda v: f"(v128.or (v128.and {v} (v128.const i32x4 {' '.join(['0x1fffffff'] * 4)})) (v128.const i32x4 {' '.join(['0x20000000'] * 4)}))"
            shape = rng.choice(["f32x4", "f64x2"])
            if rng.random() < 0.3:
                return f"({rng.choice([shape + '.sqrt', shape + '.ceil', shape + '.floor', shape + '.trunc', shape + '.nearest', 'f64x2.promote_low_f32x4'])} {fit(a)})"
            return f"({shape}.{rng.choice(['add', 'sub', 'mul', 'div', 'min', 'max', 'pmin', 'pmax'])} {fit(a)} {fit(self.vector(depth - 1))})"
        if pick < 0.88:
            bits = rng.choice([8, 16, 32, 64])
            return f"(v128.load{bits}_lane offset={rng.randrange(32)} {rng.randrange(128 // bits)} (i64.const {rng.randrange(4) * 8}) {a})"
        shapes = LANES if rng.random() < 0.7 else SMALL
        shape = rng.choice(list(shapes))
        count, kind = shapes[shape]
        if pick < 0.95:
            return f"({shape}.replace_lane {rng.randrange(count)} {a} {self.scalar(kind, depth - 1)})"
        return f"({shape}.splat {self.scalar(kind, depth - 1)})"

    def statements(self, count, depth):
        rng, parts = self.rng, []
        for _ in range(count):
            pick = rng.random()
            if pick < 0.55:
                parts.append(f"({rng.choice(['local.set $v' + str(rng.randrange(self.count))] * 9 + ['global.set $v128'])} {self.vector(4)})")
            elif pick < 0.7:
                kind = rng.choice(["i32", "i64"])
                parts.append(f"({rng.choice(['local', 'global'])}.set ${kind} {self.scalar(kind, 3)})")
            elif pick < 0.8:
                bits = rng.choice([8, 16, 32, 64])
                if rng.random() < 0.4:
                    parts.append(f"(v128.store{bits}_lane offset={rng.randrange(32)} {rng.randrange(128 // bits)} (i64.const {rng.randrange(4) * 8}) {self.vector(3)})")
                    continue
                parts.append(f"(v128.store offset={rng.randrange(8) * 4} (i64.const {rng.randrange(4) * 8}) {self.vector(3)})")
            elif depth > 0:
                parts.append(f"(if {self.scalar('i32', 2)} (then {self.statements(3, depth - 1)}) (else {self.statements(2, depth - 1)}))")
        return " ".join(parts)


def module(rng, count):
    functions, start = [], []
    for i in range(count):
        f = Function(rng)
        show = " ".join(f"(call $show (i64x2.extract_lane {lane} (local.get $v{v})))" for v in range(f.count) for lane in range(2))
        functions.append(f"""(func $f{i} (param $i32 i32) (param $i64 i64) (local $n i32) {' '.join(f"(local $v{v} v128)" for v in range(f.count))}
          {f.statements(4, 1)} (loop $again {f.statements(6, 2)}
          (br_if $again (i32.lt_u (local.tee $n (i32.add (local.get $n) (i32.const 1))) (i32.const 3)))) {show})""")
        for _ in range(2):
            start.append(f"(call $f{i} (i32.const {rng.choice(SPECIAL)}) (i64.const {rng.getrandbits(64)}))")
    return f"""(module (import "goose" "print_i64" (func $print (param i64))) (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1) (global $i32 (mut i32) (i32.const 7)) (global $i64 (mut i64) (i64.const -5))
      (global $v128 (mut v128) (v128.const i32x4 1 2 3 4))
      (func $mix (param v128 i32 v128) (result v128)
        (global.set $i32 (i32.add (global.get $i32) (i32.const 1)))
        (i32x4.add (i32x4.mul (local.get 0) (i32x4.splat (local.get 1))) (local.get 2)))
      (func $show (param i64) (call $print (local.get 0)) (call $line))
      {' '.join(functions)}
      (func (export "_start") {' '.join(start)}))"""

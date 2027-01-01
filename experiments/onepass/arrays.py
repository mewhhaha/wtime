"""Random programs with loops over arrays, whose steps mix 32 and 64 bits and whose bounds can be anything."""

SIZES = {1: ("i32.load8_u", "i32.store8"), 2: ("i32.load16_u", "i32.store16"), 4: ("i32.load", "i32.store"), 8: ("i64.load", "i64.store")}
WIDE_LOADS = {1: "i64.load8_u", 2: "i64.load16_u", 4: "i64.load32_u", 8: "i64.load"}


class Loop:
    def __init__(self, rng):
        self.rng = rng
        self.size = rng.choice([1, 2, 4, 8, 8, 8])
        self.count = rng.choice(["i64", "i64", "i32"])

    def index(self):
        i = "(local.get $i)" if self.count == "i64" else f"(i64.extend_i32_{self.rng.choice('us')} (local.get $j))"
        shift = {1: 0, 2: 1, 4: 2, 8: 3}[self.size]
        return f"(i64.shl {i} (i64.const {shift}))" if shift else i

    def address(self, base):
        return f"(i64.add (local.get ${base}) {self.index()})"

    def value(self, kind, depth):
        rng, pick = self.rng, self.rng.random()
        if depth <= 0 or pick < 0.25:
            if rng.random() < 0.25:
                return rng.choice([f"({kind}.const {rng.choice([0, 1, 5, -1, 255, 0x7fffffff, -0x80000000])})", f"(local.get ${'x' if kind == 'i32' else 'y'})"])
            offset = rng.choice([0, 0, 0, 1024, self.size])
            if kind == "i32" and self.size < 8:
                return f"({SIZES[self.size][0]} offset={offset} {self.address(rng.choice('ab'))})"
            load = f"({WIDE_LOADS[self.size]} offset={offset} {self.address(rng.choice('ab'))})"
            return load if kind == "i64" else f"(i32.wrap_i64 {load})"
        if pick < 0.45:
            other = self.value("i64" if kind == "i32" else "i32", depth - 1)
            return f"(i32.wrap_i64 {other})" if kind == "i32" else f"(i64.extend_i32_{rng.choice('us')} {other})"
        if pick < 0.65:
            op = rng.choice(["shl", "shr_u", "shr_s", "rotl", "rotr"])
            return f"({kind}.{op} {self.value(kind, depth - 1)} ({kind}.const {rng.randrange(64 if kind == 'i64' else 32)}))"
        op = rng.choice(["add", "sub", "xor", "and", "or", "add", "mul"])
        return f"({kind}.{op} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"

    def extra(self):
        # Something whose value isn't used, but that can trap or be seen.
        rng = self.rng
        i = "(local.get $i)" if self.count == "i64" else "(i64.extend_i32_s (local.get $j))"
        return rng.choice([
            f"(drop ({WIDE_LOADS[self.size]} offset={rng.choice([0, 1024, 40000, 64000])} {self.address(rng.choice('ab'))}))",
            f"(drop (i64.div_{rng.choice('su')} (i64.const 9) (i64.sub (i64.const {rng.choice([-5, 30, 99, 400])}) {i})))",
            "(call $tick)"])

    def text(self, name):
        rng = self.rng
        sign = rng.choice("ssu")
        i, limit, one = ("(local.get $i)", "(local.get $n)", "i64") if self.count == "i64" else ("(local.get $j)", "(i32.wrap_i64 (local.get $n))", "i32")
        stop = f"({one}.ge_{sign} {i} {limit})"
        more = "" if rng.random() < 0.7 else f"(br_if $end ({one}.ge_{rng.choice('su')} {i} ({one}.const {rng.choice([-1, 7, 60, 300])})))"
        kind = "i64" if self.size == 8 else "i32"
        body = f"({SIZES[self.size][1]} {self.address('d')} {self.value(kind, rng.randrange(1, 5))})"
        if rng.random() < 0.2:
            body = rng.choice([self.extra() + body, body + self.extra()])
        return f"""(func {name} (param $d i64) (param $a i64) (param $b i64) (param $n i64) (param $i i64) (param $x i32) (param $y i64) (local $j i32)
          (local.set $j (i32.wrap_i64 (local.get $i)))
          (block $end (loop $again (br_if $end {stop}) {more} {body}
            (local.set ${'i' if self.count == 'i64' else 'j'} ({one}.add {i} ({one}.const 1))) (br $again))))"""


def module(rng, count):
    functions, start = [], []
    for f in range(count):
        loop = Loop(rng)
        functions.append(loop.text(f"$f{f}"))
        for _ in range(4):
            d, a, b = (rng.randrange(4) * 8192 + rng.choice([0, 0, 0, 8, 64]) for _ in range(3))
            n = rng.choice([0, 1, 3, 31, 33, 100, 257, -1, -9, -0x80000000])
            first = rng.choice([0, 0, 0, 1, 5, -3 if n < 0 else 2])
            # Without signs a negative bound is a large one, which ends in a trap.
            if "_u (local" in functions[-1].split("(br_if")[1]:
                n, first = abs(n) % 300, abs(first)
            start.append(f"(call $f{f} (i64.const {d}) (i64.const {a}) (i64.const {b}) (i64.const {n}) (i64.const {first}) (i32.const {rng.choice([0, 7, -1])}) (i64.const {rng.choice([1, -5, 1 << 40])})) (call $show)")
    return f"""(module (import "goose" "print_i64" (func $print (param i64))) (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1) (global $ticks (mut i64) (i64.const 0))
      (func $tick (global.set $ticks (i64.add (global.get $ticks) (i64.const 1))))
      (func $fill (local $k i64) (local $r i64) (local.set $r (i64.const {rng.getrandbits(62)}))
        (loop $again (local.set $r (i64.add (i64.mul (local.get $r) (i64.const 6364136223846793005)) (i64.const 1442695040888963407)))
          (i64.store (local.get $k) (i64.xor (local.get $r) (i64.shr_u (local.get $r) (i64.const 29))))
          (br_if $again (i64.lt_u (local.tee $k (i64.add (local.get $k) (i64.const 8))) (i64.const 65536)))))
      (func $show (local $k i64) (local $h i64)
        (loop $again (local.set $h (i64.add (i64.rotl (local.get $h) (i64.const 7)) (i64.mul (i64.load (local.get $k)) (i64.const 0x9E3779B97F4A7C15))))
          (br_if $again (i64.lt_u (local.tee $k (i64.add (local.get $k) (i64.const 8))) (i64.const 65536))))
        (call $print (i64.add (local.get $h) (global.get $ticks))) (call $line))
      {' '.join(functions)}
      (func (export "_start") (call $fill) {' '.join(start)}))"""

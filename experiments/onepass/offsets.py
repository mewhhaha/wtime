"""Random functions with many addresses that are another one plus a constant,
more than there are registers, used across calls, branches and loops."""


class Maker:
    def __init__(self, rng, index, count):
        self.rng, self.index, self.count = rng, index, count
        self.pointers = rng.randrange(3, 30)
        self.numbers = rng.randrange(1, 12)
        self.counters = 0

    def pointer(self):
        return f"(local.get $p{self.rng.randrange(self.pointers)})"

    def step(self):
        rng = self.rng
        if rng.random() < 0.002:
            return rng.choice([1 << 31, 1 << 40, -(1 << 33)])
        return rng.choice([8, 16, 24, 40, 72, 104, 200, -8, -48, 1, rng.randrange(-300, 600)])

    def address(self):
        rng = self.rng
        roll = rng.random()
        if roll < 0.45:
            return self.pointer()
        if roll < 0.8:
            return f"(i64.add {self.pointer()} (i64.const {self.step()}))"
        if roll < 0.9:
            return f"(select {self.pointer()} {self.pointer()} {self.condition()})"
        return f"(i64.add {self.pointer()} (i64.shl (i64.and {self.number(0)} (i64.const 15)) (i64.const 3)))"

    def number(self, depth=2):
        rng = self.rng
        roll = rng.random()
        if depth == 0 or roll < 0.25:
            return f"(local.get $n{rng.randrange(self.numbers)})"
        if roll < 0.55:
            kind = rng.choice(["i64.load", "i64.load32_u", "i64.load16_s", "i64.load8_u"])
            return f"({kind} offset={rng.choice([0, 8, 100])} {self.address()})"
        if roll < 0.75:
            return self.address()
        op = rng.choice(["add", "sub", "mul", "xor", "and", "or", "shl", "shr_u", "rotl"])
        return f"(i64.{op} {self.number(depth - 1)} {self.number(depth - 1)})"

    def condition(self):
        rng = self.rng
        if rng.random() < 0.2:
            return f"(i32.wrap_i64 {self.number(1)})"
        return f"(i64.{rng.choice(['eq', 'ne', 'lt_s', 'lt_u', 'gt_u', 'ge_s', 'le_u'])} {self.address()} {self.address()})"

    def statement(self, depth):
        rng = self.rng
        roll = rng.random()
        if roll < 0.34:
            return f"(local.set $p{rng.randrange(self.pointers)} (i64.add {self.pointer()} (i64.const {self.step()})))"
        if roll < 0.38:
            return f"(local.set $p{rng.randrange(self.pointers)} {self.address()})"
        if roll < 0.5:
            return f"(local.set $n{rng.randrange(self.numbers)} {self.number()})"
        if roll < 0.66:
            return f"({rng.choice(['i64.store', 'i64.store32', 'i64.store8'])} offset={rng.choice([0, 8, 100])} {self.address()} {self.number()})"
        if roll < 0.7:
            size = rng.choice([1, 8, 12, 16, 24, 40, 64, 65, 200])
            return f"(memory.copy {self.address()} {self.address()} (i64.const {size}))"
        if roll < 0.73:
            return f"(memory.fill {self.address()} (i32.const {rng.choice([0, 7])}) (i64.const {rng.choice([1, 16, 40, 100])}))"
        if roll < 0.8 and self.index + 1 < self.count:
            to = rng.randrange(self.index + 1, self.count)
            return f"(local.set $n{rng.randrange(self.numbers)} (call $f{to} {self.address()} {self.address()} {self.number()}))"
        if roll < 0.9 and depth > 0:
            other = f"(else {self.body(depth - 1)})" if rng.random() < 0.6 else ""
            return f"(if {self.condition()} (then {self.body(depth - 1)}) {other})"
        if depth > 0:
            i = self.counters
            self.counters += 1
            leave = f"(br_if $out{i} {self.condition()})" if rng.random() < 0.5 else ""
            return f"""(local.set $i{i} (i64.const {rng.randrange(1, 5)}))
              (block $out{i} (loop $again{i} {self.body(depth - 1)} {leave} {self.body(depth - 1)}
              (br_if $again{i} (i64.ne (local.tee $i{i} (i64.sub (local.get $i{i}) (i64.const 1))) (i64.const 0)))))"""
        return f"(call $show {self.number()})"

    def body(self, depth):
        return " ".join(self.statement(depth) for _ in range(self.rng.randrange(1, 7)))

    def function(self):
        start = " ".join(f"(local.set $p{i} (i64.add (local.get {self.rng.randrange(2)}) (i64.const {self.rng.randrange(0, 900, 4)})))" for i in range(self.pointers))
        start += " ".join(f" (local.set $n{i} (i64.add (local.get 2) (i64.const {i})))" for i in range(self.numbers))
        body = " ".join(self.body(3) for _ in range(self.rng.randrange(1, 5)))
        end = "(local.get $n0)"
        for i in range(self.pointers):
            if self.rng.random() < 0.7:
                end = f"(i64.add (i64.mul {end} (i64.const 31)) (local.get $p{i}))"
        names = [f"$p{i}" for i in range(self.pointers)] + [f"$n{i}" for i in range(self.numbers)] + [f"$i{i}" for i in range(self.counters)]
        return f"(func $f{self.index} (param i64 i64 i64) (result i64) {' '.join(f'(local {n} i64)' for n in names)} {start} {body} {end})"


def module(rng, count):
    count = min(count, 6)
    functions = [Maker(rng, i, count).function() for i in range(count)]
    start = " ".join(f"(call $show (call $f{i} (i64.const {rng.randrange(8192, 20000, 8)}) (i64.const {rng.randrange(20000, 40000)}) (i64.const {rng.randrange(100)})))"
                     for i in reversed(range(count)))
    return f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1)
      (func $show (param i64) (call $print (local.get 0)) (call $line))
      {' '.join(functions)}
      (func (export "_start") {start}))"""

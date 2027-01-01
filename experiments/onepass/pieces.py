"""Random functions that put numbers together from bytes, with tests and
writes in between and at the end of the memory, choose between two values, and
walk over records of odd sizes."""


class Maker:
    def __init__(self, rng, index):
        self.rng, self.index, self.counters = rng, index, 0

    def number(self, depth=2):
        rng = self.rng
        roll = rng.random()
        if depth == 0 or roll < 0.4:
            return f"(local.get $n{rng.randrange(6)})"
        if roll < 0.5:
            return f"(i64.const {rng.choice([0, 1, 2, 8, 255, -1, rng.randrange(1 << 40)])})"
        if roll < 0.6:
            return f"(i64.load{rng.choice(['8_u', '8_s', '16_u', '32_u', ''])} offset={rng.randrange(20)} (local.get $p))"
        op = rng.choice(["add", "sub", "mul", "xor", "and", "or", "shl", "shr_u"])
        return f"(i64.{op} {self.number(depth - 1)} {self.number(depth - 1)})"

    def condition(self):
        rng = self.rng
        test = f"(i64.{rng.choice(['eq', 'ne', 'lt_s', 'lt_u', 'gt_u', 'ge_s', 'le_u'])} {self.number(1)} {self.number(1)})"
        if rng.random() < 0.2:
            return f"(i32.{rng.choice(['and', 'or'])} {test} {self.condition()})"
        return test

    def joined(self):
        """Loads of parts of a number, in any order, then the number."""
        rng = self.rng
        ty = rng.choice(["i32", "i64"])
        size = rng.choice([2, 2, 4] if ty == "i32" else [2, 4, 4, 8])
        part = rng.choice([1, 1, 1, 2] if size > 2 else [1])
        swapped = rng.random() < 0.6
        at = rng.randrange(8)
        address = rng.choice(["(local.get $p)", "(i64.add (local.get $p) (local.get $i))"])
        places = list(range(0, size, part))
        rng.shuffle(places) if rng.random() < 0.3 else None
        before, terms = [], []
        for k in places:
            if rng.random() < 0.5:
                before.append(f"(if (i64.{rng.choice(['ge_u', 'ge_s', 'gt_u'])} (i64.add (local.get $i) (i64.const {k})) (local.get $len)) (then {rng.choice(['', '(call $print (i64.const 7)) (call $line)'])} {rng.choice(['(unreachable)', '(unreachable)', '(return (i64.const 5))'])}))")
            if rng.random() < 0.06:
                before.append(f"(i64.store8 offset={rng.randrange(8)} (local.get {rng.choice(['$p', '$q'])}) {self.number(1)})")
            load = f"({ty}.load{part * 8}_u offset={at + k} {address})"
            shift = (size - part - k if swapped else k) * 8
            if rng.random() < 0.03:
                shift = rng.randrange(size) * 8
            if part == 2 and swapped and rng.random() < 0.8:
                # The two bytes change places first.
                before.append(f"(local.set $t{ty} {load})")
                load = f"({ty}.or ({ty}.shl ({ty}.and (local.get $t{ty}) ({ty}.const 255)) ({ty}.const 8)) ({ty}.shr_u (local.get $t{ty}) ({ty}.const 8)))"
            name = f"$b{ty}{k}"
            if rng.random() < 0.7:
                before.append(f"(local.set {name} {load})")
                load = f"(local.get {name})"
                if rng.random() < 0.05:
                    before.append(f"(local.set $n{rng.randrange(6)} {load if ty == 'i64' else f'(i64.extend_i32_u {load})'})")
            terms.append(load if shift == 0 else f"({ty}.shl {load} ({ty}.const {shift}))")
        if rng.random() < 0.04:
            terms.pop()
        while len(terms) > 1:
            i = rng.choice([0, 0, rng.randrange(len(terms) - 1)])
            terms[i:i + 2] = [f"({ty}.or {terms[i]} {terms[i + 1]})"]
        value = terms[0]
        if ty == "i32":
            value = f"(i64.extend_i32_{'su'[rng.randrange(2)]} {value})"
        elif size == 2 and rng.random() < 0.5:
            value = f"(i64.extend16_s {value})"
        return " ".join(before) + f" (local.set $n{rng.randrange(6)} {value})"

    def choice(self):
        rng = self.rng
        to = rng.randrange(6)
        small = lambda: rng.choice([self.number(0), self.number(1), f"(i64.const {rng.randrange(9)})", f"(i64.add (local.get $n{to}) (i64.const {rng.randrange(1, 9)}))"])
        other = rng.random()
        if other < 0.3:
            return f"(if {self.condition()} (then (local.set $n{to} {small()})))"
        if other < 0.7:
            return f"(if {self.condition()} (then (local.set $n{to} {small()})) (else (local.set $n{to} {small()})))"
        if other < 0.8:
            return f"(local.set $n{to} (if (result i64) {self.condition()} (then {small()}) (else {small()})))"
        return f"(if {self.condition()} (then (local.set $n{to} {small()}) (local.set $n{rng.randrange(6)} {small()})))"

    def walk(self, depth):
        rng = self.rng
        i = self.counters
        self.counters += 1
        size = rng.choice([3, 5, 7, 12, 17, 24, 40, -17, 16, 32, 64])
        times = f"(i64.shl (local.get $c{i}) (i64.const {size.bit_length() - 1}))" if size in (16, 32, 64) else f"(i64.mul (local.get $c{i}) (i64.const {size}))"
        address = f"(i64.add {rng.choice(['(local.get $p)', '(local.get $q)', '(i64.const 30000)'])} {times})"
        if rng.random() < 0.3:
            address = f"(i64.add {address} (i64.const {rng.randrange(-20, 60)}))"
        step = rng.choice([1, 1, 2, 3, -1])
        count = rng.randrange(1, 40)
        uses = []
        for _ in range(rng.randrange(1, 4)):
            uses.append(rng.choice([
                f"(local.set $n{rng.randrange(6)} (i64.add (local.get $n{rng.randrange(6)}) (i64.load offset={rng.randrange(24)} {address})))",
                f"(i64.store{rng.choice(['', '8', '32'])} offset={rng.randrange(24)} {address} {self.number(1)})",
                f"(local.set $n{rng.randrange(6)} {address})"]))
        uses.insert(rng.randrange(len(uses) + 1), self.body(depth - 1, 2))
        if rng.random() < 0.3:
            uses[0] = f"(if {self.condition()} (then {uses[0]}))"
        go = f"(i64.ne (local.tee $c{i} (i64.add (local.get $c{i}) (i64.const {step}))) (i64.const {count * step}))"
        early = ""
        if rng.random() < 0.3:
            early = f"(if {self.condition()} (then (br_if $again{i} {go}) (br $out{i})))"
        after = f"(local.set $n{rng.randrange(6)} (i64.xor (local.get $n{rng.randrange(6)}) (i64.mul (local.get $c{i}) (i64.const {size}))))" if rng.random() < 0.4 else ""
        return f"(local.set $c{i} (i64.const 0)) (block $out{i} (loop $again{i} {' '.join(uses[:2])} {early} {' '.join(uses[2:])} (br_if $again{i} {go}))) {after}"

    def body(self, depth, most=5):
        rng = self.rng
        parts = []
        for _ in range(rng.randrange(1, most + 1)):
            roll = rng.random()
            if roll < 0.35:
                parts.append(self.joined())
            elif roll < 0.65:
                parts.append(self.choice())
            elif roll < 0.8 and depth > 0:
                parts.append(self.walk(depth))
            elif roll < 0.9:
                parts.append(f"(local.set $n{rng.randrange(6)} {self.number()})")
            else:
                parts.append(f"(local.set $i (i64.and {self.number(1)} (i64.const 15)))")
        return " ".join(parts)

    def function(self):
        body = self.body(2, 9)
        names = [f"$b{t}{k} {t}" for t in ("i32", "i64") for k in range(8)] + ["$ti32 i32", "$ti64 i64", "$i i64"]
        names += [f"$n{k} i64" for k in range(6)] + [f"$c{k} i64" for k in range(self.counters)]
        start = " ".join(f"(local.set $n{k} (i64.mul (i64.add (local.get $len) (i64.const {k})) (i64.const {self.rng.choice([1, 3, -5, 1 << 33])})))" for k in range(6))
        end = "(local.get $i)"
        for k in range(6):
            end = f"(i64.add (i64.mul {end} (i64.const 31)) (local.get $n{k}))"
        return f"(func $f{self.index} (param $p i64) (param $q i64) (param $len i64) (result i64) {' '.join(f'(local {n})' for n in names)} {start} {body} {end})"


def module(rng, count):
    functions = [Maker(rng, i).function() for i in range(count)]
    calls = []
    for n in range(3 * count):
        p = rng.choice([rng.randrange(9000, 20000), 65536 - rng.randrange(40)])
        calls.append(f"""(if (i64.le_u (local.get $first) (i64.const {n}))
          (then (call $print (i64.const {1000000000 + n})) (call $line)
            (call $print (call $f{n % count} (i64.const {p}) (i64.const {p + rng.randrange(-20, 20)}) (i64.const {rng.randrange(20)}))) (call $line)
            (call $print (call $state)) (call $line)))""")
    data = "".join(f"\\{rng.randrange(256):02x}" for _ in range(600))
    return f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (import "env" "gs_os_arg_count" (func $arguments (result i64)))
      (memory (export "memory") i64 1 1)
      (data (i64.const 9000) "{data}") (data (i64.const 65400) "{data[:136 * 3]}")
      (func $state (result i64) (local $at i64) (local $h i64) (local.set $at (i64.const 8192))
        (loop $next
          (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
          (br_if $next (i64.lt_u (local.tee $at (i64.add (local.get $at) (i64.const 8))) (i64.const 65536))))
        (local.get $h))
      {' '.join(functions)}
      (func (export "_start") (local $first i64) (local.set $first (i64.sub (call $arguments) (i64.const 1))) {' '.join(calls)}))"""

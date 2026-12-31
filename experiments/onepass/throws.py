"""Random functions that throw and catch exceptions, from calls and by themselves,
in loops and out of them, that end with calls, and that copy passive data."""
TAGS = [["i64"], [], ["i32", "f64", "i64"], ["i64", "i64"]]
LOCALS = ["i64", "i64", "i64", "i32", "i32", "f64", "f64"]


class Function:
    def __init__(self, rng, index, count, tags, params):
        self.rng, self.index, self.count, self.tags = rng, index, count, tags
        self.kinds = params + LOCALS
        self.labels = 0
        self.size = 0

    def value(self, kind, depth=2):
        rng = self.rng
        if depth == 0 or rng.random() < 0.4:
            have = [i for i, k in enumerate(self.kinds) if k == kind]
            pick = rng.random()
            if pick < 0.65:
                return f"(local.get {rng.choice(have)})"
            if pick < 0.75 and kind == "i64":
                return f"(global.get $g{rng.randrange(2)})"
            if pick < 0.79 and kind == "i64":
                return f"(i64.trunc_sat_f64_s {self.value('f64', 1)})"
            if pick < 0.85 and kind != "f64":
                return f"({kind}.load offset={rng.randrange(8) * 8} (i64.const {rng.randrange(4) * 64}))"
            return f"({kind}.const {rng.choice([0, 1, 2, 3, 7, 100, rng.randrange(1 << 16)])})"
        if kind == "f64":
            return f"(f64.{rng.choice(['add', 'sub', 'min', 'max'])} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
        if kind == "i32" and rng.random() < 0.4:
            return self.test()
        op = rng.choice(["add", "sub", "mul", "xor", "and", "or"])
        return f"({kind}.{op} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"

    def test(self):
        rng = self.rng
        kind = rng.choice(["i64", "i32"])
        one = f"({kind}.{rng.choice(['eq', 'ne', 'lt_s', 'gt_u', 'le_s'])} ({kind}.and {self.value(kind, 1)} ({kind}.const {rng.choice([1, 3, 7])})) ({kind}.const {rng.randrange(4)}))"
        if rng.random() < 0.3:
            # What `&&` and `||` become.
            if rng.random() < 0.5:
                return f"(if (result i32) {one} (then {self.test()}) (else (i32.const 0)))"
            return f"(if (result i32) {one} (then (i32.const 1)) (else {self.test()}))"
        return one

    def throw(self):
        tag = self.rng.randrange(self.tags)
        return f"(throw $e{tag} {' '.join(self.value(kind, 1) for kind in TAGS[tag])})"

    def call(self, last):
        rng = self.rng
        to = rng.randrange(self.index + 1, self.count)
        args = " ".join(self.value(kind, 1) for kind in self.signatures[to])
        kind = "return_call" if last else "call"
        if rng.random() < 0.3:
            return f"({kind}_indirect (type $t{to}) {args} (i32.const {to}))"
        return f"({kind} $f{to} {args})"

    def store(self, kind):
        return f"(local.set {self.rng.choice([i for i, k in enumerate(self.kinds) if k == kind])}"

    def label(self):
        self.labels += 1
        return f"$l{self.labels}"

    def attempt(self, depth):
        """A try_table with its labels around it, which take what an exception carries."""
        rng = self.rng
        out = self.label()
        catches, opens, closes = [], [], []
        picks = rng.sample(range(self.tags), rng.randrange(0, self.tags + 1))
        if rng.random() < 0.5:
            picks.append(None)
        for tag in picks:
            kinds = TAGS[tag] if tag is not None else []
            name = self.label()
            catches.append(f"(catch $e{tag} {name})" if tag is not None else f"(catch_all {name})")
            opens.append(f"(block {name} (result {' '.join(kinds)})" if kinds else f"(block {name}")
            closes.append(") " + " ".join(self.store(kind) + ")" for kind in reversed(kinds)) + self.body(depth - 1, 2) + f" (br {out})")
        result = rng.random() < 0.3
        inside = self.body(depth - 1, 4) + (self.value("i64") if result else "")
        code = f"(try_table {'(result i64)' if result else ''} {' '.join(catches)} {inside})" + (" (local.set 0)" if result else "")
        return f"(block {out} {' '.join(reversed(opens))} {code} (br {out}) {' '.join(closes)})"

    def body(self, depth, most):
        rng = self.rng
        parts = []
        for _ in range(rng.randrange(1, most + 1)):
            self.size += 1
            pick = rng.random()
            nested = depth > 0 and self.size < 60
            if pick < 0.25 and self.index + 1 < self.count:
                parts.append(self.store("i64") + " " + self.call(False) + ")")
            elif pick < 0.32:
                parts.append(f"(if {self.test()} (then {self.throw()}))")
            elif pick < 0.36 and self.index + 1 < self.count:
                parts.append(f"(if {self.test()} (then {self.call(True)}))")
            elif pick < 0.55 and nested:
                parts.append(self.attempt(depth))
            elif pick < 0.65 and nested:
                parts.append(f"(if {self.test()} (then {self.body(depth - 1, 3)}) (else {self.body(depth - 1, 3)}))")
            elif pick < 0.75 and nested and depth not in self.loops:
                # Each depth has a counter of its own.
                self.loops.add(depth)
                name, k = self.label(), len(self.kinds) + depth
                parts.append(f"(local.set {k} (i32.const {rng.randrange(1, 5)})) (loop {name} {self.body(depth - 1, 4)} "
                             f"(br_if {name} (local.tee {k} (i32.sub (local.get {k}) (i32.const 1)))))")
                self.loops.discard(depth)
            elif pick < 0.8:
                parts.append(f"(global.set $g{rng.randrange(2)} {self.value('i64')})")
            elif pick < 0.86:
                kind = rng.choice(["i32", "i64"])
                parts.append(f"({kind}.store offset={rng.randrange(8) * 8} (i64.const {rng.randrange(4) * 64}) {self.value(kind)})")
            elif pick < 0.88:
                n = rng.choice([1, 5, 8, 24, 40, 70, 150])
                at = rng.randrange(0, 200 - n)
                parts.append(f"(memory.init $d{rng.randrange(2)} (i64.const {rng.randrange(64)}) (i32.const {at}) (i32.const {n}))")
            elif pick < 0.89:
                parts.append(f"(if (i64.eq {self.value('i64', 1)} (i64.const {rng.randrange(100)})) (then (return {self.value('i64')})))")
            else:
                kind = rng.choice(["i64", "i64", "i32", "f64"])
                parts.append(self.store(kind) + " " + self.value(kind) + ")")
        return " ".join(parts)


def module(rng, count):
    tags = rng.choice([1, 1, 2, 4])
    signatures = [["i64"] + [rng.choice(["i64", "i32", "f64"]) for _ in range(rng.choice([0, 1, 3, 10]))] for _ in range(count)]
    functions, start = [], []
    for i, params in enumerate(signatures):
        f = Function(rng, i, count, tags, params)
        f.signatures, f.loops = signatures, set()
        body = f.body(4, 8)
        functions.append(f"(func $f{i} (type $t{i}) (local {' '.join(LOCALS)} i32 i32 i32 i32 i32) {body} {f.value('i64')})")
        for _ in range(3):
            args = " ".join(f"({kind}.const {rng.choice([0, 1, 2, 5, 9, 1000])})" for kind in params)
            start.append(f"(block $no (try_table (catch_all $no) (call $show (call $f{i} {args})))) (call $show (global.get $g0)) (call $show (global.get $g1))")
    # The last one can end the program.
    start.append(f"(drop (call $f0 {' '.join(f'({kind}.const 3)' for kind in signatures[0])}))")
    texts = ["".join(chr(rng.randrange(97, 123)) for _ in range(200)) for _ in range(2)]
    return f"""(module {' '.join(f"(type $t{i} (func (param {' '.join(p)}) (result i64)))" for i, p in enumerate(signatures))}
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1)
      {' '.join(f"(tag $e{i} (param {' '.join(kinds)}))" for i, kinds in enumerate(TAGS[:tags]))}
      (global $g0 (mut i64) (i64.const 5)) (global $g1 (mut i64) (i64.const 0))
      (table {count} funcref) (elem (i32.const 0) func {' '.join(f'$f{i}' for i in range(count))})
      (data $d0 "{texts[0]}") (data $d1 "{texts[1]}")
      (func $show (param i64) (call $print (local.get 0)) (call $line))
      {' '.join(functions)}
      (func (export "_start") {' '.join(start)}))"""

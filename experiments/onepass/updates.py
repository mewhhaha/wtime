"""Random functions that change memory in place, copy small blocks and join many paths."""

import loops


class Function:
    def __init__(self, rng, name):
        self.rng, self.name = rng, name
        self.locals = ["i64", "i64", "i32", "i64", "i64", "i32", "i32", "i64"]

    def value(self, kind, depth):
        rng = self.rng
        pick = rng.random()
        if depth == 0 or pick < 0.2:
            if rng.random() < 0.7:
                return f"(local.get {rng.choice([k for k, x in enumerate(self.locals) if x == kind])})"
            return f"({kind}.const {rng.choice([0, 1, 2, 7, 64, 1000, -1, 0x7fffffff, rng.getrandbits(31)])})"
        if pick < 0.3:
            return f"(i32.wrap_i64 {self.value('i64', depth - 1)})" if kind == "i32" else f"(i64.extend_i32_{rng.choice('su')} {self.value('i32', depth - 1)})"
        if pick < 0.5:
            return self.load(kind, self.place())
        if pick < 0.65:
            return f"(if (result {kind}) {self.test()} (then {self.value(kind, depth - 1)}) (else {self.value(kind, depth - 1)}))"
        if pick < 0.75:
            return self.narrow(kind, self.value(kind, depth - 1) if rng.random() < 0.4 else self.load(kind, self.place()))
        op = rng.choice(["add", "add", "sub", "xor", "and", "or", "mul", "rotl", "shr_u"])
        return f"({kind}.{op} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"

    # The sign extension of x, or two bytes of memory in the other order.
    def narrow(self, kind, x):
        rng = self.rng
        bits = 64 if kind == "i64" else 32
        pick = rng.random()
        if pick < 0.4:
            return f"({kind}.extend{rng.choice([8, 16] + [32] * (bits // 64))}_s {x})"
        if pick < 0.7:
            n = rng.choice([8, 16, 24, 32, 48, 56]) % bits
            return f"({kind}.shr_s ({kind}.shl {x} ({kind}.const {n})) ({kind}.const {n}))"
        place = self.place()
        x = f"({kind}.load16_u {place[0]} {place[1]})"
        x = f"({kind}.or ({kind}.shl ({kind}.and {x} ({kind}.const 255)) ({kind}.const 8)) ({kind}.shr_u {x} ({kind}.const 8)))"
        return x if pick < 0.85 else f"({kind}.shr_s ({kind}.shl {x} ({kind}.const {bits - 16})) ({kind}.const {bits - 16}))"

    def test(self):
        kind = self.rng.choice(["i64", "i32"])
        return f"({kind}.{self.rng.choice(['eq', 'lt_s', 'lt_u', 'ge_s', 'gt_u'])} {self.value(kind, 0)} {self.value(kind, 0)})"

    # Few places, so that they often meet.
    def place(self):
        rng = self.rng
        base = f"(i64.and (local.get {rng.choice([0, 1])}) (i64.const {rng.choice([24, 248, 4088])}))"
        if rng.random() < 0.3:
            base = f"(i64.add {base} (i64.shl (i64.and (local.get 3) (i64.const 7)) (i64.const {rng.choice([0, 2, 3])})))"
        return f"offset={rng.choice([0, 4, 8, 8, 16, 512])}", base

    def load(self, kind, place):
        rng = self.rng
        size = rng.choice(["load"] * 6 + ["load8_u", "load16_s", "load8_s", "load16_u"])
        return f"({kind}.{size} {place[0]} {place[1]})"

    def update(self):
        rng = self.rng
        kind = rng.choice(["i64", "i32"])
        place = self.place()
        op = rng.choice(["add", "add", "sub", "xor", "and", "or", "mul"])
        old = f"({kind}.load {place[0]} {place[1]})"
        other = self.value(kind, rng.choice([0, 0, 1, 2]))
        new = f"({kind}.{op} {old} {other})" if rng.random() < 0.7 else f"({kind}.{op} {other} {old})"
        if rng.random() < 0.2:
            new = f"(local.tee {rng.choice([k for k, x in enumerate(self.locals[:7]) if x == kind])} {new})"
        if rng.random() < 0.2:
            place = self.place()
        return f"({kind}.{rng.choice(['store'] * 8 + ['store8', 'store16'])} {place[0]} {place[1]} {new})"

    def block(self):
        rng = self.rng
        size = rng.choice([rng.randrange(1, 70), rng.randrange(1, 70), rng.choice([3, 5, 9, 17, 19, 33, 47])])
        size = f"(i64.const {size})" if rng.random() < 0.7 else f"(i64.and {self.value('i64', 0)} (i64.const {rng.choice([15, 31, 63, 255])}))"
        to = self.place()[1]
        if rng.random() < 0.3:
            return f"(memory.fill {to} {rng.choice(['(i32.const 0)', '(i32.const 77)', self.value('i32', 0)])} {size})"
        return f"(memory.copy {to} {self.place()[1]} {size})"

    def set(self):
        k = self.rng.randrange(len(self.locals) - 1)
        return f"(local.set {k} {self.value(self.locals[k], 2)})"

    # A long sum with parts from before, from this round and from the round before.
    def sum(self):
        rng = self.rng
        kind = rng.choice(["i64", "i32"])
        op = rng.choice(["add", "add", "xor"])
        text = self.value(kind, 1)
        for _ in range(rng.choice([2, 3, 4, 6])):
            text = f"({kind}.{op} {text} {self.value(kind, 1)})" if rng.random() < 0.7 else f"({kind}.{op} {self.value(kind, 1)} {text})"
        return f"(local.set {rng.choice([k for k, x in enumerate(self.locals[:7]) if x == kind])} {text})"

    def lines(self, depth):
        rng = self.rng
        body = ""
        for _ in range(rng.choice([1, 2, 3, 4])):
            pick = rng.random()
            if pick < 0.35:
                body += self.update()
            elif pick < 0.45:
                body += self.block()
            elif pick < 0.6:
                body += self.sum()
            elif pick < 0.8 or depth == 0:
                body += self.set()
            else:
                body += f"(if {self.test()} (then {self.lines(depth - 1)}) (else {self.lines(depth - 1) if rng.random() < 0.7 else ''}))"
        return body

    def text(self):
        rng = self.rng
        turns = rng.choice([1, 3, 8, 20])
        body = f"(loop $again {self.lines(2)} (local.set 7 (i64.add (local.get 7) (i64.const 1))) (br_if $again (i64.lt_s (local.get 7) (i64.const {turns}))))"
        if rng.random() < 0.3:
            body = self.lines(2)
        shows = " ".join(f"(call $show {f'(local.get {k})' if x == 'i64' else f'(i64.extend_i32_u (local.get {k}))'})" for k, x in enumerate(self.locals))
        return f"(func ${self.name} (param i64 i64 i32) (local i64 i64 i32 i32 i64) {self.lines(1)} {body} {shows})"

    def call(self):
        rng = self.rng
        words = " ".join(f"({x}.const {rng.choice([0, 1, 2, 3, 7, 1000, 65536, -1, rng.getrandbits(31)])})" for x in self.locals[:3])
        return f"(call ${self.name} {words})\n"


# The first bytes of the memory in the end.
SEE = """(func $see (local i64) (loop $l (call $show (i64.load (local.get 0)))
    (local.set 0 (i64.add (local.get 0) (i64.const 8))) (br_if $l (i64.lt_u (local.get 0) (i64.const 2048)))))"""


def module(rng, count):
    functions = [Function(rng, f"f{k}") for k in range(count)]
    texts = "\n".join(f.text() for f in functions)
    calls = "".join(f.call() for f in functions for _ in range(3))
    return f"""(module {loops.SHOW}\n{SEE}\n{texts}\n(func (export "_start") (call $fill (i64.const 5)) {calls} (call $see)))"""

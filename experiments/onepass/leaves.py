"""Random functions with many parameters that can end early, before a call."""

import loops


class Function:
    def __init__(self, rng, name, before):
        self.rng, self.name, self.before = rng, name, before
        self.params = [rng.choice(["i64", "i64", "i64", "i32", "f64"]) for _ in range(rng.choice([1, 2, 3, 4, 6, 9, 14]))]
        self.results = [rng.choice(["i64", "i64", "i32", "f64"]) for _ in range(rng.choice([1, 1, 1, 2, 3]))]
        self.locals = self.params + ["i64", "i64", "i32", "f64"]

    def value(self, kind, depth):
        rng = self.rng
        have = [k for k, x in enumerate(self.locals) if x == kind]
        pick = rng.random()
        if depth == 0 or pick < 0.25:
            if have and rng.random() < 0.8:
                return f"(local.get {rng.choice(have)})"
            return f"({kind}.const {rng.choice([0, 1, 2, 7, 64, 1000])})"
        if kind == "f64":
            if pick < 0.4:
                return f"(f64.convert_i64_s (i64.and {self.value('i64', depth - 1)} (i64.const 65535)))"
            return f"(f64.{rng.choice(['add', 'sub', 'mul', 'min'])} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
        if pick < 0.35:
            return f"(i32.wrap_i64 {self.value('i64', depth - 1)})" if kind == "i32" else f"(i64.extend_i32_{rng.choice('su')} {self.value('i32', depth - 1)})"
        if pick < 0.42:
            return f"({kind}.load (i64.and {self.value('i64', depth - 1)} (i64.const 65528)))"
        if pick < 0.47:
            return f"({kind}.div_u {self.value(kind, depth - 1)} ({kind}.const {rng.choice([3, 10, 16])}))"
        if pick < 0.52:
            return f"(select {self.value(kind, depth - 1)} {self.value(kind, depth - 1)} {self.test(0)})"
        op = rng.choice(["add", "sub", "xor", "and", "or", "mul", "shl", "shr_u", "rotl"])
        return f"({kind}.{op} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"

    def test(self, depth):
        rng = self.rng
        if depth and rng.random() < 0.25:
            return f"(i32.{rng.choice(['and', 'or'])} {self.test(0)} {self.test(0)})"
        kind = rng.choice(["i64", "i64", "i32", "f64"])
        op = rng.choice(["eq", "ne", "lt", "gt"] if kind == "f64" else ["eq", "ne", "lt_s", "lt_u", "ge_s", "gt_u"])
        return f"({kind}.{op} {self.value(kind, 1)} {self.value(kind, depth)})"

    def set(self):
        k = self.rng.randrange(len(self.locals))
        return f"(local.set {k} {self.value(self.locals[k], 2)})"

    def leave(self):
        rng = self.rng
        values = " ".join(self.value(x, rng.choice([0, 1, 2])) for x in self.results)
        if rng.random() < 0.15:
            return "(unreachable)" if rng.random() < 0.03 else f"(local.set 0 {self.value(self.params[0], 1)}) (return {values})"
        return f"(return {values})"

    def call_one(self):
        f = self.rng.choice(self.before)
        words = " ".join(self.value(x, 1) for x in f.params)
        sets = "".join(f"(local.set {self.rng.choice([k for k, y in enumerate(self.locals) if y == x])})" if x in self.locals else "(drop)" for x in reversed(f.results))
        return f"(call ${f.name} {words}) {sets}"

    def text(self):
        rng = self.rng
        body = ""
        for _ in range(rng.choice([1, 1, 2, 3, 4])):
            if rng.random() < 0.3:
                body += self.set()
            if rng.random() < 0.7:
                body += f"(if {self.test(1)} (then {self.leave()}))"
            else:
                body += f"(if {self.test(1)} (then {self.set()}) (else {self.leave()}))"
        for _ in range(rng.choice([0, 1, 2, 3, 5])):
            body += self.call_one() if self.before and rng.random() < 0.7 else self.set()
            if rng.random() < 0.3:
                body += f"(if {self.test(0)} (then {self.leave()}))"
        params = "".join(f"(param {x})" for x in self.params)
        results = "".join(f"(result {x})" for x in self.results)
        return f"(func ${self.name} {params} {results} (local i64 i64 i32 f64) {body} {' '.join(self.value(x, 1) for x in self.results)})"

    def call(self):
        rng = self.rng
        words = " ".join(f"({x}.const {rng.choice([0, 1, 2, 3, 7, 1000, 65536, -1, rng.getrandbits(31)])})" for x in self.params)
        shows = {"i64": "(call $show)", "i32": "(i64.extend_i32_u) (call $show)", "f64": "(call $real)"}
        return f"(call ${self.name} {words}) " + " ".join(shows[x] for x in reversed(self.results)) + "\n"


# All kinds of NaN are the same one here.
REAL = "(func $real (param f64) (call $show (select (i64.const 1234567) (i64.reinterpret_f64 (local.get 0)) (f64.ne (local.get 0) (local.get 0)))))"


def module(rng, count):
    functions = []
    for k in range(count):
        functions.append(Function(rng, f"f{k}", functions[-4:]))
    texts = "\n".join(f.text() for f in functions)
    calls = "".join(f.call() for f in functions for _ in range(6))
    return f"""(module {loops.SHOW}\n{REAL}\n{texts}\n(func (export "_start") (call $fill (i64.const 5)) {calls}))"""

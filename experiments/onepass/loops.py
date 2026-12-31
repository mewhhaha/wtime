"""Random loops over arrays, which vector.goose takes 32 bytes at a time."""

SHOW = """
  (import "goose" "print_i64" (func $print (param i64)))
  (import "goose" "newline" (func $line))
  (memory (export "memory") i64 1 1)
  (func $show (param i64) (call $print (local.get 0)) (call $line))
  (func $fill (param $h i64) (local $at i64)
    (loop $next
      (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 6364136223846793005)) (i64.const 1442695040888963407)))
      (i64.store (local.get $at) (i64.xor (local.get $h) (i64.shr_u (local.get $h) (i64.const 29))))
      (local.set $at (i64.add (local.get $at) (i64.const 8)))
      (br_if $next (i64.lt_u (local.get $at) (i64.const 65536)))))
  (func $state (local $at i64) (local $h i64)
    (loop $next
      (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
      (local.set $at (i64.add (local.get $at) (i64.const 8)))
      (br_if $next (i64.lt_u (local.get $at) (i64.const 65536))))
    (call $show (local.get $h)))
  (func $fail (call $show (i64.const 77)) (call $state) unreachable)"""


TABLE = 40000


class Checksum:
    """The loop of CRC-32 with a table, which is not always the right one."""

    def __init__(self, rng, name):
        self.rng, self.name = rng, name

    def text(self):
        rng = self.rng
        byte = "(i32.load8_u (i64.add (local.get $p) (local.get $i)))"
        low = f"(i32.xor (i32.and (local.get $c) (i32.const 255)) {byte})" if rng.random() < 0.5 else f"(i32.and (i32.xor {byte} (local.get $c)) (i32.const 255))"
        entry = f"(i32.load (i64.add (i64.const {TABLE}) (i64.shl (i64.extend_i32_u {low}) (i64.const 2))))"
        return f"""(func $table{self.name} (local $i i32) (local $k i32) (local $c i32)
            (loop $next
              (local.set $c (local.get $i)) (local.set $k (i32.const 8))
              (loop $bit
                (local.set $c (i32.xor (i32.shr_u (local.get $c) (i32.const 1)) (i32.mul (i32.and (local.get $c) (i32.const 1)) (i32.const {rng.choice([0xEDB88320] * 9 + [0x82F63B78])}))))
                (br_if $bit (local.tee $k (i32.sub (local.get $k) (i32.const 1)))))
              (i32.store offset={TABLE} (i64.extend_i32_u (i32.shl (local.get $i) (i32.const 2))) (local.get $c))
              (br_if $next (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 256)))))
          (func ${self.name} (param $p i64) (param $i i64) (param $n i64) (param $c i32) (result i64)
            (call $table{self.name})
            (block $out (loop $next (br_if $out (i64.ge_s (local.get $i) (local.get $n)))
              (local.set $c (i32.xor {entry} (i32.shr_u (local.get $c) (i32.const 8))))
              (local.set $i (i64.add (local.get $i) (i64.const 1))) (br $next)))
            (i64.add (i64.extend_i32_u (local.get $c)) (i64.shl (local.get $i) (i64.const 32))))"""

    def call(self):
        rng = self.rng
        i = rng.choice([0, 0, 1, 7])
        words = f"(i64.const {rng.randint(100, 9000)}) (i64.const {i}) (i64.const {i + rng.choice([0, 1, 63, 64, 65, 127, 128, 200, 255, 256, 1000, 5000])})"
        return f"(call $fill (i64.const {rng.getrandbits(40)})) (call $show (call ${self.name} {words} (i32.const {rng.getrandbits(32)})))\n"


class Loop:
    def __init__(self, rng, name):
        self.rng, self.name = rng, name
        self.size = rng.choice([1, 2, 4, 4, 8, 8])
        self.wide = self.size == 8 or rng.random() < 0.3
        self.kind = "i64" if self.wide else "i32"
        self.low = rng.choice([0, 0, 0, 1, 2])

    def address(self):
        rng = self.rng
        shift = self.size.bit_length() - 1
        index = "(local.get $i)"
        if self.low and rng.random() < 0.3:
            index = f"(i64.sub {index} (i64.const {rng.randint(1, self.low)}))"
        elif rng.random() < 0.1:
            index = f"(i64.add {index} (i64.const {rng.randint(1, 40)}))"
        if shift:
            index = f"(i64.shl {index} (i64.const {shift}))" if rng.random() < 0.6 else f"(i64.mul {index} (i64.const {self.size}))"
        base = f"(local.get $p{rng.randint(0, 2)})" if rng.random() < 0.9 else f"(i64.const {rng.choice([64, 4096, 4100])})"
        return f"offset={rng.choice([0, 0, 0, 0, 8, 100])} (i64.add {base} {index})"

    def load(self):
        full = {8: "i64.load", 4: "i64.load32_u" if self.wide else "i32.load"}
        signed = self.rng.choice("su")
        op = full.get(self.size) or f"{self.kind}.load{self.size * 8}_{signed}"
        return f"({op} {self.address()})"

    def value(self, depth):
        rng, kind = self.rng, self.kind
        pick = rng.random()
        if depth == 0 or pick < 0.2:
            return self.load() if rng.random() < 0.7 else rng.choice([f"(local.get $k{kind})", f"({kind}.const {rng.choice([0, 1, 255, -1, 0x7F, rng.getrandbits(31)])})"])
        if pick < 0.3 and self.temporary:
            return f"(local.get $t{kind})"
        a = self.value(depth - 1)
        if pick < 0.5:
            op = rng.choice(["shl", "shr_u", "shr_s", "rotl", "rotr"])
            return f"({kind}.{op} {a} ({kind}.const {rng.choice([1, 7, 8, 16, 31, 5])}))"
        op = rng.choice(["add", "sub", "xor", "xor", "and", "or", "add"] + (["mul"] if rng.random() < 0.1 else []))
        return f"({kind}.{op} {a} {self.value(depth - 1)})"

    def store(self):
        op = f"{self.kind}.store" + ("" if self.size == (8 if self.wide else 4) else str(self.size * 8))
        value = f"(local.get $t{self.kind})" if self.temporary and self.rng.random() < 0.5 else self.value(self.rng.randint(0, 3))
        return f"({op} {self.address()} {value})"

    def text(self):
        rng = self.rng
        self.temporary = False
        body = ""
        if rng.random() < 0.3:
            body += f"(if (i64.ge_u (local.get $i) (local.get $len)) (then (call $show (local.get $i)) (call $show (local.get $p1)) (call $fail) unreachable))"
        if rng.random() < 0.4:
            body += f"(local.set $t{self.kind} {self.value(2)})"
            self.temporary = True
        for _ in range(rng.choice([1, 1, 1, 2, 3])):
            body += self.store()
        leave = rng.choice(["(i64.ge_s (local.get $i) (local.get $n))", "(i64.ge_u (local.get $i) (local.get $n))",
                            "(i32.eqz (i64.lt_s (local.get $i) (local.get $n)))", "(i64.eq (local.get $i) (local.get $n))", "(i64.ge_s (local.get $i) (i64.const 37))"])
        text = f"""(block $out (loop $next (br_if $out {leave}) {body} (local.set $i (i64.add (local.get $i) (i64.const 1))) (br $next)))"""
        if rng.random() < 0.3:
            text = f"""(local.set $j (i64.const 3)) (loop $outer (local.set $i (i64.const {self.low})) {text}
                (local.set $p0 (i64.add (local.get $p0) (i64.const {rng.choice([0, 8, 40])}))) (br_if $outer (i64.gt_s (local.tee $j (i64.sub (local.get $j) (i64.const 1))) (i64.const 0))))"""
        return f"""(func ${self.name} (param $p0 i64) (param $p1 i64) (param $p2 i64) (param $n i64) (param $len i64) (param $ki64 i64) (param $ki32 i32) (result i64)
            (local $i i64) (local $j i64) (local $ti64 i64) (local $ti32 i32)
            (local.set $i (i64.const {self.low})) {text} (local.get $i))"""

    def call(self):
        rng = self.rng
        at = rng.choice([12000, 30000])
        bases = [at + rng.choice([0, 0, 1, 8, 16, 31, 32, 40, 512, 2048, 10000]) * rng.choice([1, 1, -1]) for _ in range(3)]
        if rng.random() < 0.01:
            bases[rng.randint(0, 2)] = rng.choice([-8, 65536 - 80, 1 << 43, -(1 << 62)])
        n = rng.choice([0, 1, 2, 3, 4, 5, 8, 9, 31, 32, 33, 64, 100, 129, 200, 2])
        n = max(n, self.low)
        length = n if rng.random() < 0.97 else rng.choice([n - 1, n // 2, -1])
        words = " ".join(f"(i64.const {x})" for x in bases + [n, length, rng.getrandbits(64)])
        return f"(call $fill (i64.const {rng.getrandbits(40)})) (call $show (call ${self.name} {words} (i32.const {rng.getrandbits(32)}))) (call $state)\n"


def module(rng, count):
    loops = [(Checksum if rng.random() < 0.1 else Loop)(rng, f"f{k}") for k in range(count)]
    texts = "\n".join(loop.text() for loop in loops)
    calls = "".join(loop.call() for loop in loops for _ in range(3))
    return f"""(module {SHOW}\n{texts}\n(func (export "_start") {calls}))"""

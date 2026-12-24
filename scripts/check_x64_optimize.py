#!/usr/bin/env python3
"""Compare random programs built with and without --optimize."""

import argparse
from pathlib import Path
import random
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TYPES = ["i32", "i64", "i64", "i32", "i64", "f64", "f32", "v128"]
SCALARS = ["i32", "i64", "f64", "f32"]
INTEGERS = [0, 1, 2, 3, 4, 7, 8, 16, 31, 32, 63, 127, 128, 255, 256, 0x7FFF, 0x8000, 0xFFFF, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF, 0x100000000, 2**63 - 1, 2**63, 2**64 - 1]
BINARY = ["add", "sub", "mul", "and", "or", "xor", "shl", "shr_s", "shr_u", "rotl", "rotr", "add", "add", "and", "sub"]
COMPARE = ["eq", "ne", "lt_s", "lt_u", "gt_s", "gt_u", "le_s", "le_u", "ge_s", "ge_u"]
FLOAT_COMPARE = ["eq", "ne", "lt", "gt", "le", "ge"]
LOADS = {
    "i32": ["i32.load", "i32.load", "i32.load8_u", "i32.load8_s", "i32.load16_u", "i32.load16_s"],
    "i64": ["i64.load", "i64.load", "i64.load8_u", "i64.load8_s", "i64.load16_u", "i64.load16_s", "i64.load32_u", "i64.load32_s"],
    "f32": ["f32.load"], "f64": ["f64.load"], "v128": ["v128.load"],
}
STORES = {
    "i32": ["i32.store", "i32.store", "i32.store8", "i32.store16"],
    "i64": ["i64.store", "i64.store", "i64.store8", "i64.store16", "i64.store32"],
    "f32": ["f32.store"], "f64": ["f64.store"], "v128": ["v128.store"],
}
MEMORY = 65536


def constant(rng, kind):
    if kind == "v128":
        return f"(v128.const i64x2 {rng.choice(INTEGERS)} {rng.choice(INTEGERS)})"
    if kind in ("f32", "f64"):
        return f"({kind}.const {rng.choice(['0', '-0', '1', '-1.5', '0.1', '1e10', '-3e20', 'inf', '-inf', '4294967296'])})"
    value = rng.choice(INTEGERS) if rng.random() < 0.6 else rng.randrange(-200, 200)
    return f"({kind}.const {value % 2**32 if kind == 'i32' else value})"


class Function:
    def __init__(self, rng, name, earlier):
        self.rng = rng
        self.name = name
        self.earlier = earlier  # functions it may call
        self.params = [rng.choice(SCALARS + ["i64", "i32", "i32"]) for _ in range(rng.choice([0, 1, 2, 3, 4, 5, 6, 7, 9]))]
        self.results = [rng.choice(SCALARS + ["i64", "i32"]) for _ in range(rng.choice([0, 1, 1, 1, 2, 3, 4, 5]))]
        self.small = rng.random() < 0.35  # short enough to be inlined
        self.locals = [rng.choice(TYPES) for _ in range(rng.randint(1, 3) if self.small else rng.randint(3, 14))] + ["i32", "i64"]
        self.loops = 0
        self.labels = 0
        self.calls = 0  # each call may run many others
        self.budget = rng.choice([15, 40, 90, 300])

    def kinds(self):
        return self.params + self.locals

    def get(self, kind):
        options = [k for k, t in enumerate(self.kinds()) if t == kind]
        return f"(local.get {self.rng.choice(options)})" if options else constant(self.rng, kind)

    def address(self, depth):
        """An address inside memory, and an offset to add to it."""
        rng = self.rng
        offset = rng.choice([0, 0, 1, 4, 8, 100, 4096])
        roll = rng.random()
        if roll < 0.2:
            return f"(i64.const {rng.randrange(0, 512)})", offset
        if roll < 0.6:  # an index of elements, as compilers write it
            index = f"(i64.extend_i32_u (i32.and {self.value('i32', depth - 1)} (i32.const 4095)))"
            text = f"(i64.shl {index} (i64.const {rng.choice([0, 1, 2, 3])}))"
            return (f"(i64.add {text} (i64.const 512))" if rng.random() < 0.5 else text), offset
        return f"(i64.and {self.value('i64', depth - 1)} (i64.const 16383))", offset

    def value(self, kind, depth):
        rng = self.rng
        if self.small:
            depth = min(depth, 1)
        if depth <= 0 or rng.random() < 0.2:
            return constant(rng, kind) if rng.random() < 0.3 else self.get(kind)
        roll = rng.random()
        if roll < 0.2:
            address, offset = self.address(depth)
            return f"({rng.choice(LOADS[kind])} offset={offset} {address})"
        if roll < 0.24 and kind in ("i64", "i32"):
            return f"(global.get ${kind})"
        if kind == "v128":
            if roll < 0.6:
                return f"(i64x2.splat {self.value('i64', depth - 1)})"
            return f"(i64x2.replace_lane {rng.randrange(2)} {self.value('v128', depth - 1)} {self.value('i64', depth - 1)})"
        if kind in ("f32", "f64"):
            if roll < 0.32:
                source = rng.choice(["i32", "i64"])
                return f"({kind}.convert_{source}_s {self.value(source, depth - 1)})"
            if roll < 0.4:
                other = "f64" if kind == "f32" else "f32"
                return f"({'f32.demote_f64' if kind == 'f32' else 'f64.promote_f32'} {self.value(other, depth - 1)})"
            if roll < 0.5:
                return f"({kind}.{rng.choice(['neg', 'sqrt'])} {self.value(kind, depth - 1)})"
            return f"({kind}.{rng.choice(['add', 'sub', 'mul', 'div'])} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
        if roll < 0.4:
            return self.unary(kind, depth)
        if roll < 0.55 and kind == "i32":
            return self.condition(depth)
        if roll < 0.6:
            operation = rng.choice(["div_s", "div_u", "rem_s", "rem_u"])
            divisor = f"({kind}.or {self.value(kind, depth - 1)} ({kind}.const {rng.choice([1, 1, 1, 3, 7, -1])}))"
            if operation == "div_s":  # the smallest number divided by -1 traps
                divisor = f"({kind}.and {divisor} ({kind}.const 255))"
            return f"({kind}.{operation} {self.value(kind, depth - 1)} {divisor})"
        return f"({kind}.{rng.choice(BINARY)} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"

    def unary(self, kind, depth):
        rng = self.rng
        inner = lambda other: self.value(other, depth - 1)
        if kind == "i32":
            return rng.choice([
                lambda: f"(i32.wrap_i64 {inner('i64')})", lambda: f"(i32.{rng.choice(['clz', 'ctz', 'popcnt', 'extend8_s', 'extend16_s'])} {inner('i32')})",
                lambda: f"(i32.eqz {inner('i32')})", lambda: f"(i64.eqz {inner('i64')})"])()
        return rng.choice([
            lambda: f"(i64.extend_i32_{rng.choice('us')} {inner('i32')})", lambda: f"(i64.extend_i32_u {inner('i32')})",
            lambda: f"(i64.{rng.choice(['clz', 'ctz', 'popcnt', 'extend8_s', 'extend16_s', 'extend32_s'])} {inner('i64')})",
            lambda: f"(i64x2.extract_lane {rng.randrange(2)} {inner('v128')})"])()

    def condition(self, depth):
        rng = self.rng
        roll = rng.random()
        if roll < 0.15:
            kind = rng.choice(["f32", "f64"])
            return f"({kind}.{rng.choice(FLOAT_COMPARE)} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
        kind = rng.choice(["i32", "i64"])
        if roll < 0.35:
            return f"({kind}.{rng.choice(['eq', 'ne'])} ({kind}.and {self.value(kind, depth - 1)} {self.value(kind, depth - 1)}) ({kind}.const 0))"
        if roll < 0.5:
            return f"(i32.eqz {self.value('i32', depth - 1)})"
        right = constant(rng, kind) if rng.random() < 0.5 else self.value(kind, depth - 1)
        return f"({kind}.{rng.choice(COMPARE)} {self.value(kind, depth - 1)} {right})"

    def statement(self, labels, loop):
        """One statement. `labels` are the blocks it may leave, `loop` whether it runs many times."""
        rng = self.rng
        self.budget -= 1
        roll = rng.random()
        if roll < 0.4 or self.budget < 0:
            index = rng.randrange(len(self.kinds()) - 2)  # the last two count loops
            return f"(local.set {index} {self.value(self.kinds()[index], 3)})"
        if roll < 0.55:
            kind = rng.choice(TYPES)
            address, offset = self.address(2)
            value = self.value(kind, 2)
            if kind in ("f32", "f64"):  # the bits of a computed NaN may differ
                value = rng.choice([f"({kind}.convert_i64_s {self.value('i64', 2)})", f"(call $clean_{kind} {value})"])
            return f"({rng.choice(STORES[kind])} offset={offset} {address} {value})"
        if roll < 0.6:
            kind = rng.choice(["i32", "i64"])
            return f"(global.set ${kind} {self.value(kind, 2)})"
        if roll < 0.64:
            size = rng.choice([0, 1, 3, 4, 8, 12, 15, 16, 17, 24, 31, 32, 40, 63, 64, 65, 200])
            target, source = self.address(1)[0], self.address(1)[0]
            length = f"(i64.const {size})" if rng.random() < 0.8 else f"(i64.and {self.value('i64', 1)} (i64.const 127))"
            return rng.choice([f"(memory.copy {target} {source} {length})", f"(memory.fill {target} {self.value('i32', 1)} {length})"])
        if roll < 0.72 and self.earlier and self.calls < 3 and (not loop or any(callee.leaf() for callee in self.earlier)):
            self.calls += 1
            callee = rng.choice([callee for callee in self.earlier if not loop or callee.leaf()])
            arguments = " ".join(self.value(kind, 2) for kind in callee.params)
            sets = " ".join(f"(local.set {rng.choice([k for k, t in enumerate(self.kinds()[:-2]) if t == kind])})" if kind in self.kinds()[:-2] else "drop"
                            for kind in reversed(callee.results))
            return f"(call ${callee.name} {arguments}) {sets}"
        if roll < 0.77 and labels:
            return f"(br_if ${rng.choice(labels)} {self.condition(2)})"
        if roll < 0.79 and labels:
            targets = " ".join(f"${rng.choice(labels)}" for _ in range(rng.randint(1, 5)))
            return f"(if {self.condition(1)} (then (br_table {targets} {self.value('i32', 2)})))"
        if roll < 0.81 and labels:
            return f"(if {self.condition(2)} (then {self.leave()}))"
        self.labels += 1
        label = f"l{self.labels}"
        if roll < 0.87 and self.loops < 2 and not loop:
            self.loops += 1
            counter, count = len(self.kinds()) - 1, rng.choice([1, 2, 5, 9])
            return f"""(local.set {counter} (i64.const 0))
              (block ${label}o (loop ${label}
                {self.body(labels + [label + 'o'], True)}
                (local.set {counter} (i64.add (local.get {counter}) (i64.const 1)))
                (br_if ${label} (i64.lt_u (local.get {counter}) (i64.const {count})))))"""
        if roll < 0.92:
            return f"(block ${label} {self.body(labels + [label], loop)})"
        other = f"(else {self.body(labels, loop)})" if rng.random() < 0.6 else ""
        return f"(if {self.condition(2)} (then {self.body(labels, loop)}) {other})"

    def leaf(self):
        return self.small and self.calls == 0

    def body(self, labels, loop):
        return "\n".join(self.statement(labels, loop) for _ in range(1 if self.small else self.rng.randint(1, 5)))

    def leave(self):
        return f"{' '.join(self.get(kind) for kind in self.results)} return"

    def quick(self):
        """Ways out before any call, often enough that the function should not save registers for them."""
        text = ""
        for _ in range(self.rng.choice([0, 1] if self.small else [0, 0, 1, 2, 3])):
            if self.rng.random() < 0.3:
                text += self.statement([], True) + "\n"
            text += f"(if {self.condition(2)} (then {self.leave()}))\n"
        return text

    def text(self):
        body = self.quick() + "\n".join(self.statement([], False) for _ in range(self.rng.randint(0, 2) if self.small else self.rng.randint(3, 9 if self.budget < 300 else 40)))
        return f"""(func ${self.name} (param {' '.join(self.params)}) (result {' '.join(self.results)}) (local {' '.join(self.locals)})
          {body}
          {' '.join(self.value(kind, 2) for kind in self.results)})"""


def module(rng, count):
    functions = []
    for index in range(count):
        functions.append(Function(rng, f"f{index}", functions[-8:]))
    texts = [function.text() for function in functions]
    calls = []
    for function in functions:
        for _ in range(3):
            arguments = " ".join(constant(rng, kind) for kind in function.params)
            shows = " ".join(f"(call $show_{kind})" for kind in reversed(function.results))
            calls.append(f"(call ${function.name} {arguments}) {shows} (call $state)")
    return f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (memory (export "memory") i64 1 1)
      (global $i32 (mut i32) (i32.const 7))
      (global $i64 (mut i64) (i64.const -9))
      (func $show_i64 (param i64) (call $print (local.get 0)) (call $line))
      (func $show_i32 (param i32) (call $show_i64 (i64.extend_i32_u (local.get 0))))
      (func $clean_f64 (param f64) (result f64)
        (if (result f64) (f64.eq (local.get 0) (local.get 0)) (then (local.get 0)) (else (f64.const 7))))
      (func $clean_f32 (param f32) (result f32)
        (if (result f32) (f32.eq (local.get 0) (local.get 0)) (then (local.get 0)) (else (f32.const 7))))
      (func $show_f64 (param f64)
        (if (f64.eq (local.get 0) (local.get 0)) (then (call $show_i64 (i64.reinterpret_f64 (local.get 0)))) (else (call $show_i64 (i64.const 1)))))
      (func $show_f32 (param f32) (call $show_f64 (f64.promote_f32 (local.get 0))))
      (func $state (local $at i64) (local $h i64)
        (loop $next
          (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
          (local.set $at (i64.add (local.get $at) (i64.const 8)))
          (br_if $next (i64.lt_u (local.get $at) (i64.const {MEMORY}))))
        (call $show_i64 (local.get $h)) (call $show_i32 (global.get $i32)) (call $show_i64 (global.get $i64)))
      {"".join(texts)}
      (func (export "_start") {" ".join(calls)}))"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=str(ROOT / "build/wtime-aot"))
    parser.add_argument("--first", type=int, default=1)
    parser.add_argument("--seeds", type=int, default=40)
    parser.add_argument("--functions", type=int, default=12)
    parser.add_argument("--keep", type=Path, help="write the first differing module here")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        directory = Path(directory)
        wat, wasm, program = directory / "m.wat", directory / "m.wasm", directory / "m"
        lines = 0
        for seed in range(args.first, args.first + args.seeds):
            wat.write_text(module(random.Random(seed), args.functions))
            subprocess.run(["wat2wasm", "--enable-memory64", wat, "-o", wasm], check=True)
            outputs = []  # small code skips most other optimizations and is the reference
            for options in (["--opt-size"], ["--optimize"], ["--optimize", "--target-cpu", "x86-64-v2"]):
                subprocess.run([args.aot, wasm, "--backend", "x64", "--whole-program",
                                "--unsafe-no-memory-checks", *options, "-o", program], check=True)
                result = subprocess.run([program], capture_output=True, timeout=60)
                outputs.append((result.returncode, result.stdout, result.stderr))
            if outputs[0] != outputs[1] or outputs[0] != outputs[2]:
                if args.keep:
                    args.keep.write_bytes(wat.read_bytes())
                raise SystemExit(f"seed {seed}: --optimize changes the result")
            lines += outputs[0][1].count(b"\n")
        print(f"{args.seeds} random modules give the same {lines} lines with and without --optimize")


if __name__ == "__main__":
    main()

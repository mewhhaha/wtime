#!/usr/bin/env python3
"""Compare range-checked loops and array views with unoptimized code at the edges of their bounds."""

import argparse
from pathlib import Path
import random
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
EDGES = [0, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 100]
HUGE = [-1, -8, -2**31, 2**31 - 1, 2**31, 2**32, 2**40, 2**40 + 1, 2**62, 2**63 - 1, -2**63]
STORES = {"i32.store8": 1, "i32.store16": 2, "i32.store": 4, "i64.store": 8}
LOADS = {"i64.load8_u": 1, "i64.load8_s": 1, "i64.load16_u": 2, "i64.load32_u": 4, "i64.load": 8}


def number(rng):
    return rng.choice(EDGES) if rng.random() < 0.93 else rng.choice(HUGE)


# Locals of the tested function. Parameters: $a and $b are views (address,
# length), $n the bound, $from the first index, $k any number.
class Loop:
    def __init__(self, rng):
        self.rng = rng
        self.trap = 0

    def index(self):
        rng = self.rng
        scale = rng.choice([1, 1, 2, 3, 4, 8, 24])
        add = rng.choice([0, 1, 2, 3, 7, 8]) if rng.random() < 0.95 else rng.choice([-1, 2**31, 2**33])
        text = "(local.get $i)"
        if scale != 1:
            shift = {2: 1, 4: 2, 8: 3}.get(scale)
            text = f"(i64.shl {text} (i64.const {shift}))" if shift and rng.random() < 0.5 else f"(i64.mul {text} (i64.const {scale}))"
        if rng.random() < 0.3:
            text = f"(i64.add (local.get $k) {text})" if rng.random() < 0.5 else f"(i64.add {text} (local.get $k))"
        if add:
            text = f"(i64.add {text} (i64.const {add}))"
        return text

    def check(self, view, width):
        """Leave a checked address of `width` bytes in $p."""
        rng = self.rng
        self.trap += 1
        trap = f"(then (call $fail (i32.const {self.trap % 100})) unreachable)"
        index = self.index()
        if rng.random() < 0.25:  # neighbours in one joined check that names the failing part
            length = f"(i64x2.extract_lane 1 (local.get ${view}))"
            last = rng.choice([1, 2, 3, 7])
            arm = "".join(f"(if (i64.ge_u (i64.add (local.get $x) (i64.const {k})) {length}) (then (call $fail (i32.const {self.trap % 100 * 10 + k})) unreachable))"
                          for k in range(last))
            return f"""(if (i32.or (i64.ge_u (local.tee $x {index}) {length})
                    (i64.ge_u (i64.add (local.get $x) (i64.const {last})) {length}))
                  (then {arm} (call $fail (i32.const {self.trap % 100 * 10 + last})) unreachable))
                (local.set $p (i64.add (i64x2.extract_lane 0 (local.get ${view})) (local.get $x)))"""
        if rng.random() < 0.5:  # whole elements, then the checked index
            test = rng.choice([
                f"(i64.ge_u (local.tee $x {index}) (i64x2.extract_lane 1 (local.get ${view})))",
                f"(i64.le_u (i64x2.extract_lane 1 (local.get ${view})) (local.tee $x {index}))"])
            return f"""(if {test} {trap})
                (local.set $p (i64.add (i64x2.extract_lane 0 (local.get ${view})) (local.get $x)))"""
        # A view of `width` bytes cut out of the first one, read back from its parts.
        end = f"(i64.add {index} (i64.const {width}))"
        return f"""(local.set $x {index}) (local.set $y {end})
            (if (i32.or (i64.gt_u (local.get $x) (local.get $y))
                (i64.gt_u (local.get $y) (i64x2.extract_lane 1 (local.get ${view})))) {trap})
            (local.set $c (i64x2.replace_lane 1
                (i64x2.splat (i64.add (i64x2.extract_lane 0 (local.get ${view})) (local.get $x)))
                (local.tee $z (i64.sub (local.get $y) (local.get $x)))))
            (local.set $d (local.get $c))
            (if (i64.lt_s (i64x2.extract_lane 1 (local.tee $e (local.get $d))) (i64.const {width})) {trap})
            (local.set $p (i64x2.extract_lane 0 (local.get $e)))"""

    def value(self):
        return self.rng.choice([
            "(local.get $s)", "(local.get $i)", "(i64.shr_u (local.get $k) (i64.const 8))",
            "(i64.and (i64.add (local.get $k) (i64.const 77)) (i64.const 255))",
            "(i64.xor (local.get $s) (i64.mul (local.get $k) (local.get $k)))"])

    def statement(self):
        rng = self.rng
        view = rng.choice("ab")
        if rng.random() < 0.55:
            op, width = rng.choice(list(STORES.items()))
            value = self.value() if op == "i64.store" else f"(i32.wrap_i64 {self.value()})"
            return f"{self.check(view, width)} ({op} (local.get $p) {value})"
        op, width = rng.choice(list(LOADS.items()))
        return f"""{self.check(view, width)}
            (local.set $s (i64.{rng.choice(['add', 'xor', 'sub'])} (i64.rotl (local.get $s) (i64.const 5)) ({op} (local.get $p))))"""

    def function(self, name):
        rng = self.rng
        step = rng.choice([1, 1, 1, 2, 3, 16])
        bound = f"(i64.const {rng.choice([5, 8, 9, 16, 33])})" if rng.random() < 0.3 else "(local.get $n)"
        body = "\n".join(self.statement() for _ in range(rng.randint(1, 4)))
        after = rng.choice(["", "(local.set $s (i64.add (local.get $s) (local.get $x)))",
                            "(local.set $s (i64.xor (local.get $s) (local.get $p)))"])
        return f"""(func ${name} (param $a v128) (param $b v128) (param $n i64) (param $i i64) (param $k i64) (result i64)
            (local $s i64) (local $x i64) (local $y i64) (local $z i64) (local $p i64)
            (local $c v128) (local $d v128) (local $e v128)
            (block $out (loop $again
              (br_if $out (i64.ge_s (local.get $i) {bound}))
              {body}
              (local.set $i (i64.add (local.get $i) (i64.const {step})))
              (br $again)))
            {after}
            (i64.add (local.get $s) (i64.shl (local.get $i) (i64.const 32))))"""


def view(address, length):
    return f"(i64x2.replace_lane 1 (i64x2.splat (i64.const {address})) (i64.const {length}))"


def module(rng, count):
    functions, calls = [], []
    for f in range(count):
        functions.append(Loop(rng).function(f"f{f}"))
        # Each run may trap, so the program takes the number of the call to make.
        for _ in range(6):
            views = []
            for _ in "ab":
                size = rng.choice(EDGES) if rng.random() < 0.3 else rng.choice([128, 256, 800, 2400, 2500, 5000])
                address = rng.choice([4096, 8192, 131072 - size, 131072 - size + 1, 2**40 - 1]) if rng.random() < 0.2 else rng.randrange(4096, 60000)
                views.append(view(address, size))
            calls.append(f"(call $f{f} {views[0]} {views[1]} (i64.const {number(rng)}) (i64.const {rng.choice([0, 0, 0, 0, 1, 5, -1, -2**63])}) (i64.const {number(rng)}))")
    arms = "\n".join(f"(if (i64.eq (local.get $which) (i64.const {k})) (then (call $done {c})))" for k, c in enumerate(calls))
    return len(calls), f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (import "env" "gs_os_arg_count" (func $args (result i64)))
      (memory (export "memory") i64 2 2)
      (func $fail (param i32) (call $print (i64.extend_i32_u (local.get 0))) (call $line) unreachable)
      (func $done (param i64) (local $at i64) (local $h i64)
        (call $print (local.get 0)) (call $line)
        (loop $next
          (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
          (local.set $at (i64.add (local.get $at) (i64.const 8)))
          (br_if $next (i64.lt_u (local.get $at) (i64.const 131072))))
        (call $print (local.get $h)) (call $line))
      (func $fill (local $at i64)
        (loop $next
          (i64.store (local.get $at) (i64.mul (i64.add (local.get $at) (i64.const 1)) (i64.const 0x9E3779B97F4A7C15)))
          (local.set $at (i64.add (local.get $at) (i64.const 8)))
          (br_if $next (i64.lt_u (local.get $at) (i64.const 131072)))))
      {"".join(functions)}
      (func (export "_start") (local $which i64)
        (local.set $which (i64.sub (call $args) (i64.const 1)))
        (call $fill)
        {arms}))"""


def shared(statements, condition):
    """A loop whose check is built from values that use each other over and over."""
    return f"""(module (memory (export "memory") i64 1) (func (export "_start")
      (local $i i64) (local $n i64) (local $x i64) (local $c i32)
      (i64.store (i64.const 0) (i64.const 50))
      (local.set $n (i64.load (i64.const 0)))
      (block $out (loop $again
        (br_if $out (i64.ge_s (local.get $i) (local.get $n)))
        (local.set $x (local.get $i))
        {statements}
        (if {condition} (then unreachable))
        (i64.store8 (local.get $i) (local.get $x))
        (local.set $i (i64.add (local.get $i) (i64.const 1)))
        (br $again)))))"""


def check_shared(aot, tmp):
    outside = "(i64.ge_u (local.get $i) (local.get $n))"
    double = "(local.set $x (i64.add (local.get $x) (local.get $x)))"
    join = "(local.set $c (i32.or (local.get $c) (local.get $c)))"
    negate = "(local.set $c (i32.eqz (local.get $c)))"
    for text in (shared(double * 40, "(i64.eq (local.get $x) (i64.const 1))"),
                 shared(double * 40, "(i64.gt_u (local.get $x) (i64.const -1))"),
                 shared(f"(local.set $c {outside})" + join * 40, "(local.get $c)"),
                 shared("(local.set $c (i64.eq (local.get $i) (i64.const 90)))" + negate * 20000, "(local.get $c)")):
        (tmp / "s.wat").write_text(text)
        subprocess.run(["wat2wasm", "--enable-memory64", tmp / "s.wat", "-o", tmp / "s.wasm"], check=True)
        subprocess.run([aot, tmp / "s.wasm", "--backend", "x64", "-o", tmp / "s"], check=True, capture_output=True, timeout=20)
        subprocess.run([tmp / "s"], check=True, timeout=20)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=str(ROOT / "build/wtime-aot"))
    parser.add_argument("--seeds", type=int, default=12)
    parser.add_argument("--first", type=int, default=0)
    args = parser.parse_args()
    runs = traps = 0
    with tempfile.TemporaryDirectory(prefix="wtime-loops-") as directory:
        tmp = Path(directory)
        check_shared(args.aot, tmp)
        for seed in range(args.first, args.first + args.seeds):
            count, text = module(random.Random(seed), 10)
            (tmp / "m.wat").write_text(text)
            subprocess.run(["wat2wasm", "--enable-memory64", tmp / "m.wat", "-o", tmp / "m.wasm"], check=True)
            # Large modules skip some passes. A custom section makes one.
            size, section = 300000, bytes([0])
            while size > 0:
                section += bytes([size & 127 | (128 if size > 127 else 0)])
                size >>= 7
            (tmp / "large.wasm").write_bytes((tmp / "m.wasm").read_bytes() + section + bytes(300000))
            # Small code skips these optimizations and is the reference.
            variants = {"reference": ["--opt-size"], "default": [], "guards": ["--guard-pages"], "v3": ["--guard-pages", "--target-cpu", "x86-64-v3"], "large": []}
            for name, flags in variants.items():
                subprocess.run([args.aot, tmp / ("large.wasm" if name == "large" else "m.wasm"), "--backend", "x64", *flags, "-o", tmp / name], check=True, capture_output=True)
            for k in range(count):
                results = {}
                for name in variants:
                    r = subprocess.run([tmp / name, *["x"] * k], capture_output=True, text=True, timeout=60)
                    results[name] = (r.returncode, r.stdout, r.stderr)
                runs += 1
                traps += results["reference"][0] != 0
                for name, result in results.items():
                    assert result == results["reference"], (f"seed {seed} call {k} {name}", results["reference"], result)
    assert runs == traps or traps > runs // 10 and runs - traps > runs // 10, (runs, traps)
    print(f"Matched {runs} loop runs, {traps} of them traps, in {len(variants) - 1} builds")


if __name__ == "__main__":
    main()

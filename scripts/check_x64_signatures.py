#!/usr/bin/env python3
"""Compare random functions with unoptimized code: loops, many parameters and results of every type, vectors that carry
two numbers (as Goose passes arrays) and change in loops, and byte swaps and signed reads next to stores."""

import argparse
from pathlib import Path
import random
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TYPES = ["i64", "i32", "v128", "f64", "f32"]
CONSTS = {"i64": [0, 1, 2, 7, 8, 63, 255, -1, -2, 2**32, 2**31, 2**63 - 1, 0x123456789ABCDEF],
          "i32": [0, 1, 3, 8, 16, 255, -1, -128, 65535, 2**31 - 1, 40000],
          "f64": [0, 1.5, -2], "f32": [0, 1.5, -2]}
MASKS = {1: 1023, 2: 1022, 4: 1020, 8: 1016, 16: 1008}
# What a value of each type adds to the hash that the programs print.
MIX = {"i64": "(local.get $x)", "i32": "(i64.extend_i32_u (local.get $x))", "f64": "(i64.reinterpret_f64 (local.get $x))",
       "f32": "(i64.extend_i32_u (i32.reinterpret_f32 (local.get $x)))",
       "v128": "(i64.xor (i64x2.extract_lane 0 (local.get $x)) (i64.rotl (i64x2.extract_lane 1 (local.get $x)) (i64.const 9)))"}


class Function:
    def __init__(self, rng, index, signatures):
        self.rng = rng
        self.index = index
        self.signatures = signatures
        self.params, self.results = signatures[index]
        self.loops = 0
        self.in_loop = 0
        self.names = {t: [f"$p{i}" for i, p in enumerate(self.params) if p == t] for t in TYPES}
        self.locals = [f"(local $n{i} i64)" for i in range(3)]
        for t, counts in (("i64", [2, 5, 12]), ("i32", [2, 4]), ("v128", [1, 2, 5]), ("f64", [1, 2]), ("f32", [1])):
            for i in range(rng.choice(counts)):
                self.names[t].append(f"${t}{i}")
                self.locals.append(f"(local ${t}{i} {t})")

    def name(self, t):
        return self.rng.choice(self.names[t])

    def get(self, t):
        return f"(local.get {self.name(t)})"

    def address(self, size=16):
        mask = MASKS[size] if self.rng.random() < 0.5 else 63
        return f"offset={self.rng.choice([0, 0, 1, 8, 16])} (i32.and {self.expr('i32', 1)} (i32.const {mask}))"

    def signed_read(self, t):
        bits = self.rng.choice([8, 16])
        return f"({t}.extend{bits}_s ({t}.load{bits}_u {self.address(2)}))"

    def expr(self, t, depth):
        rng = self.rng
        pick = rng.random()
        if depth <= 0 or pick < 0.2:
            return self.get(t) if t not in ("i64", "i32") or rng.random() < 0.75 else f"({t}.const {rng.choice(CONSTS[t])})"
        part = lambda kind: self.expr(kind, depth - 1)
        if t == "v128":
            if pick < 0.60:
                return f"(i64x2.replace_lane 1 (i64x2.splat {part('i64')}) {part('i64')})"
            if pick < 0.68:
                return f"(i64x2.replace_lane {rng.randrange(2)} {part('v128')} {part('i64')})"
            if pick < 0.84:
                return f"(v128.load {self.address()})"
            if pick < 0.88:
                return f"(v128.const i64x2 {rng.choice(CONSTS['i64'])} {rng.choice(CONSTS['i64'])})"
            if pick < 0.92:
                return f"(i64x2.splat {part('i64')})"
            if pick < 0.96:
                return f"(select (result v128) {part('v128')} {part('v128')} {self.expr('i32', 1)})"
            return f"({rng.choice(['i64x2.add', 'v128.xor', 'i32x4.mul'])} {part('v128')} {part('v128')})"
        if t == "f64":
            return rng.choice([f"(f64.convert_i32_s {part('i32')})", f"(f64.convert_i64_s {part('i64')})",
                               f"(f64.add {self.get('f64')} (f64.convert_i32_s {part('i32')}))"])
        if t == "f32":
            return f"(f32.convert_i32_s {part('i32')})"
        if t == "i64":
            if pick < 0.50:
                return f"(i64x2.extract_lane {rng.randrange(2)} {self.expr('v128', rng.choice([0, 0, 0, depth - 1]))})"
            if pick < 0.55:
                return f"(i64.extend_i32_{rng.choice('us')} {part('i32')})"
            if pick < 0.62:
                return f"(i64.load {self.address(8)})"
            if pick < 0.66:
                return self.signed_read("i64")
            if pick < 0.70:
                return f"(i64.reinterpret_f64 {self.get('f64')})"
            op = rng.choice(["add", "add", "add", "sub", "mul", "and", "or", "xor", "shl", "shr_u"])
            return f"(i64.{op} {part('i64')} {part('i64')})"
        if pick < 0.32:
            return self.signed_read("i32")
        if pick < 0.44:  # mostly the two bytes of a read in reverse order
            local = self.name("i32")
            read = f"(i32.load{rng.choice(['16', '16', '8'])}_{rng.choice('uuus')} {self.address(2)})"
            low = f"(i32.and (local.tee {local} {read}) (i32.const {rng.choice([255, 255, 255, 127])}))"
            return (f"(i32.{rng.choice(['or', 'or', 'or', 'add'])} (i32.shl {low} (i32.const {rng.choice([8, 8, 8, 9])}))"
                    f" (i32.shr_u (local.get {local}) (i32.const 8)))")
        if pick < 0.50:
            return f"(i32.wrap_i64 {part('i64')})"
        if pick < 0.70:
            return f"(i64.{rng.choice(['lt_u', 'ge_s', 'eq', 'gt_u', 'ne', 'le_s'])} {part('i64')} {part('i64')})"
        return f"(i32.{rng.choice(['add', 'sub', 'mul', 'and', 'or', 'xor', 'shl', 'shr_s'])} {part('i32')} {part('i32')})"

    def call(self):
        # Only later functions, and in loops only the last three, so that programs end soon.
        last = len(self.signatures)
        callees = [i for i in range(self.index + 1, last) if not self.in_loop or i >= last - 3]
        if not callees:
            return "nop"
        f = self.rng.choice(callees)
        params, results = self.signatures[f]
        takes = ["drop" if self.rng.random() < 0.15 else f"(local.set {self.name(t)})" for t in reversed(results)]
        return f"(call $f{f} {self.values(params)}) {' '.join(takes)}"

    def values(self, types):
        return " ".join(self.expr(t, self.rng.choice([0, 1, 2])) for t in types)

    def block(self, depth, most):
        return " ".join(self.statement(depth) for _ in range(self.rng.randint(1, most)))

    def statement(self, depth):
        rng = self.rng
        pick = rng.random()
        if depth <= 0 or pick < 0.30:
            t = rng.choice(["i64", "i64", "v128", "v128", "i32", "f64", "f32"])
            return f"(local.set {self.name(t)} {self.expr(t, rng.randint(1, 3))})"
        if pick < 0.40:
            op, t, size = rng.choice([("i64.store", "i64", 8), ("i32.store8", "i32", 1), ("v128.store", "v128", 16),
                                      ("i32.store16", "i32", 2)])
            return f"({op} {self.address(size)} {self.expr(t, 2)})"
        if pick < 0.52:
            return self.call()
        if pick < 0.70:
            other = f"(else {self.block(depth - 1, 3)})" if rng.random() < 0.5 else ""
            return f"(if {self.expr('i32', 2)} (then {self.block(depth - 1, 3)}) {other})"
        if pick < 0.90 and self.loops < 3 and self.in_loop < 2:
            n = self.loops
            self.loops += 1
            self.in_loop += 1
            body = self.block(depth - 1, 4)
            self.in_loop -= 1
            return (f"(local.set $n{n} (i64.const 0)) (loop $l{n} {body} (local.set $n{n} (i64.add (local.get $n{n}) (i64.const 1)))"
                    f" (br_if $l{n} (i64.lt_u (local.get $n{n}) (i64.const {rng.choice([1, 2, 3, 9])}))))")
        if pick < 0.93:
            return f"(if {self.expr('i32', 2)} (then {self.values(self.results)} return))"
        return f"(local.set {self.name('v128')} {self.expr('v128', 2)})"

    def text(self):
        params = " ".join(f"(param $p{i} {t})" for i, t in enumerate(self.params))
        results = " ".join(f"(result {t})" for t in self.results)
        return (f"(func $f{self.index} {params} {results} {' '.join(self.locals)}\n"
                f"  {self.block(3, 7)} {self.values(self.results)})")


def module(rng):
    signatures = []
    for _ in range(rng.choice([8, 12, 24])):
        params = ["v128"] * rng.choice([0, 1, 2, 4, 5, 6, 8])
        params += [rng.choice(["i64", "i64", "i32", "f64", "f32"]) for _ in range(rng.choice([0, 2, 4, 5, 7]))]
        rng.shuffle(params)
        results = [rng.choice(["i64", "v128", "i32", "i64", "f64", "f32"]) for _ in range(rng.choice([0, 1, 1, 2, 2, 3, 4, 5, 6]))]
        signatures.append((params, results))
    functions = [Function(rng, i, signatures).text() for i in range(len(signatures))]
    runs = []
    for f, (params, results) in enumerate(signatures):
        for _ in range(2):
            values = [f"(v128.const i64x2 {rng.choice(CONSTS['i64'])} {rng.choice(CONSTS['i64'])})" if t == "v128"
                      else f"({t}.const {rng.choice(CONSTS[t])})" for t in params]
            mixes = " ".join(f"(call $mix_{t})" for t in reversed(results))
            runs.append(f"(call $f{f} {' '.join(values)}) {mixes} (call $show)")
    mixers = "\n".join(f"(func $mix_{t} (param $x {t}) (global.set $h (i64.xor (i64.mul (global.get $h) (i64.const 1000003)) {MIX[t]})))"
                       for t in TYPES)
    data = "".join(f"\\{rng.randrange(256):02x}" for _ in range(1100))
    lines = "\n"
    return f"""(module
 (import "goose" "print_i64" (func $print (param i64))) (import "goose" "newline" (func $line))
 (memory (export "memory") 1 1) (global $h (mut i64) (i64.const 3)) (data (i32.const 0) "{data}")
 {mixers}
 (func $show (local $i i32) (local $s i64)
  (loop $l (local.set $s (i64.add (i64.rotl (local.get $s) (i64.const 5)) (i64.load (local.get $i))))
   (br_if $l (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 8))) (i32.const 1100))))
  (call $print (i64.xor (local.get $s) (global.get $h))) (call $line))
 {lines.join(functions)}
 (func (export "_start") {lines.join(runs)}))"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=str(ROOT / "build/wtime-aot"))
    parser.add_argument("--seeds", type=int, default=150)
    parser.add_argument("--first", type=int, default=0)
    args = parser.parse_args()
    lines = 0
    variants = {"reference": ["--opt-size"], "default": [], "guard": ["--guard-pages"], "v2": ["--target-cpu", "x86-64-v2"],
                "whole": ["--optimize", "--whole-program", "--unsafe-no-memory-checks"]}
    with tempfile.TemporaryDirectory(prefix="wtime-signatures-") as directory:
        tmp = Path(directory)
        for seed in range(args.first, args.first + args.seeds):
            text = module(random.Random(seed))
            (tmp / "m.wat").write_text(text)
            subprocess.run(["wat2wasm", tmp / "m.wat", "-o", tmp / "m.wasm"], check=True)
            results = {}
            for name, flags in variants.items():
                made = subprocess.run([args.aot, tmp / "m.wasm", "--backend", "x64", *flags, "-o", tmp / name],
                                      capture_output=True, text=True)
                r = made if made.returncode else subprocess.run([tmp / name], capture_output=True, text=True, timeout=60)
                results[name] = (r.returncode, r.stdout, r.stderr)
            for name, result in results.items():
                if result != results["reference"] or result[0]:
                    kept = Path(tempfile.gettempdir()) / f"wtime-signatures-{seed}.wat"
                    kept.write_text(text)
                    raise AssertionError(f"seed {seed} {name}: {results['reference']} != {result} (module kept in {kept})")
            lines += results["reference"][1].count("\n")
    print(f"Matched {lines} results of functions with many values in {len(variants) - 1} builds")


if __name__ == "__main__":
    main()

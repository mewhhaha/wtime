#!/usr/bin/env python3
"""Compare long runs of integer arithmetic (as in ciphers), loops that borrow
registers for the values they read, and failure checks that leave operands
behind, with unoptimized code."""

import argparse
from pathlib import Path
import random
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CONSTS = [0, 1, 2, 3, 7, 8, 31, 32, 63, 64, 255, 0xFF00FF00, 0x00FF00FF, 0x7FFFFFFF, 0x80000000,
          0xFFFFFFFF, 2**32, 2**31 - 1, -1, -2, -2**31, -2**63, 0x9E3779B97F4A7C15, 0x00FF00FF00FF00FF]
LOCALS = {"i64": ["$a", "$b", "$c", "$d", "$e", "$f", "$g", "$h", "$p0", "$p1"],
          "i32": ["$u", "$v", "$w", "$x", "$y", "$z", "$p2", "$p3"]}


def const(rng, t):
    n = rng.choice(CONSTS) if rng.random() < 0.8 else rng.getrandbits(64)
    n &= (1 << (64 if t == "i64" else 32)) - 1
    return f"({t}.const {n - (1 << (64 if t == 'i64' else 32)) if n >> (63 if t == 'i64' else 31) else n})"


class Run:
    def __init__(self, rng, checked=False):
        self.rng = rng
        self.checked = checked

    def get(self, t):
        return f"(local.get {self.rng.choice(LOCALS[t])})"

    def expr(self, t, depth):
        rng = self.rng
        bits = 64 if t == "i64" else 32
        if depth <= 0 or rng.random() < 0.15:
            return const(rng, t) if rng.random() < 0.15 else self.get(t)
        pick = rng.random()
        x = self.expr(t, depth - 1)
        if pick < 0.08:  # rotate written as two shifts
            n = rng.randrange(1, bits)
            local = self.get(t)
            return f"({t}.or ({t}.shl {local} ({t}.const {n})) ({t}.shr_u {local} ({t}.const {bits - n})))"
        if pick < 0.13:  # ~x & y
            return f"({t}.and ({t}.xor {x} ({t}.const -1)) {self.expr(t, depth - 1)})"
        if pick < 0.16:  # byte swap
            v = self.get(t)
            if t == "i32":
                return (f"(i32.or (i32.rotl (i32.and {v} (i32.const 0x00FF00FF)) (i32.const 8))"
                        f" (i32.rotr (i32.and {v} (i32.const 0xFF00FF00)) (i32.const 8)))")
            s = f"(i64.or (i64.shl (i64.and {v} (i64.const 0x00FF00FF00FF00FF)) (i64.const 8)) (i64.and (i64.shr_u {v} (i64.const 8)) (i64.const 0x00FF00FF00FF00FF)))"
            return (f"(i64.rotr (i64.or (i64.shl (i64.and (local.tee $t {s}) (i64.const 0x0000FFFF0000FFFF)) (i64.const 16))"
                    f" (i64.and (i64.shr_u (local.get $t) (i64.const 16)) (i64.const 0x0000FFFF0000FFFF))) (i64.const 32))")
        if pick < 0.30:
            op = rng.choice(["shl", "shr_s", "shr_u", "rotl", "rotr"])
            n = rng.randrange(0, bits) if rng.random() < 0.9 else rng.choice([bits, bits + 3, -1])
            return f"({t}.{op} {x} ({t}.const {n}))"
        if pick < 0.33:  # ~x & y across widths, and constants cut to 32 bits
            if t == "i64":
                return f"(i64.and (i64.extend_i32_u (i32.xor {self.expr('i32', depth - 1)} (i32.const -1))) {x})"
            return f"(i32.wrap_i64 {rng.choice([const(rng, 'i64'), '(local.tee $t ' + const(rng, 'i64') + ')', '(i64.rotl ' + const(rng, 'i64') + ' (i64.const 64))'])})"
        if pick < 0.36:  # the other width
            if t == "i64":
                return f"(i64.extend_i32_{rng.choice('us')} {self.expr('i32', depth - 1)})"
            return f"(i32.wrap_i64 {self.expr('i64', depth - 1)})"
        if pick < 0.40:
            return f"(local.tee {rng.choice(LOCALS[t])} {x})"
        if pick < 0.44 and self.checked:  # a failure check under a waiting operand, as Goose writes it
            call = "(call $keep (local.get $b))" if rng.random() < 0.3 else ""
            return f"({t}.xor {x} (block (result {t}) {call} (br_if $fail (i32.eqz (i64.eqz (global.get $flag)))) {self.expr(t, depth - 1)}))"
        op = rng.choice(["add", "sub", "mul", "and", "or", "xor", "xor", "add", "and"])
        y = self.expr(t, depth - 1) if rng.random() < 0.75 else const(self.rng, t)
        return f"({t}.{op} {x} {y})"

    def statement(self):
        rng = self.rng
        t = "i64" if rng.random() < 0.6 else "i32"
        text = f"(local.set {rng.choice(LOCALS[t])} {self.expr(t, rng.randrange(1, 5))})"
        if rng.random() < 0.05:  # a block that only its end leaves
            text = f"(block {text} (br 0))"
        if rng.random() < 0.01:
            text += " (nop)"
        return text

    def tail(self):
        """Code after the run, which reads some locals and may write others first."""
        rng = self.rng
        parts = []
        for t, names in LOCALS.items():
            for name in names:
                if rng.random() < 0.2:
                    parts.append(f"(local.set {name} {const(rng, t)})")
        reads = [n for n in LOCALS["i64"] if rng.random() < 0.7] or ["$a"]
        reads32 = [n for n in LOCALS["i32"] if rng.random() < 0.7]
        h = "(i64.const 0)"
        for n in reads:
            h = f"(i64.add (i64.rotl {h} (i64.const 7)) (local.get {n}))"
        for n in reads32:
            h = f"(i64.xor (i64.mul {h} (i64.const 31)) (i64.extend_i32_u (local.get {n})))"
        return " ".join(parts) + f" (local.set $r (i64.add (local.get $r) {h}))"


def function(rng, k):
    run = Run(rng, rng.random() < 0.5)
    body = " ".join(run.statement() if rng.random() < 0.9 else store_loop(rng) for _ in range(rng.randrange(20, 160)))
    stop = rng.choice(["(call $keep (local.get $a))", "(drop (call $same (local.get $b)))", ""])
    tail = run.tail()
    if rng.random() < 0.4:  # repeat it, so locals live across the loop
        body = f"""(local.set $i (i32.const {rng.randrange(1, 4)}))
          (loop $again {body} {stop} {tail}
            (br_if $again (local.tee $i (i32.sub (local.get $i) (i32.const 1)))))"""
    else:
        body = f"{body} {stop} {tail}"
    if run.checked:
        body = f"(global.set $flag (i64.extend_i32_u (i32.eq (i32.and (local.get $p2) (i32.const 3)) (i32.const 3)))) (block $fail {body})"
    return f"""(func $f{k} (param $p0 i64) (param $p1 i64) (param $p2 i32) (param $p3 i32) (result i64)
      (local $a i64) (local $b i64) (local $c i64) (local $d i64) (local $e i64) (local $f i64) (local $g i64) (local $h i64)
      (local $t i64) (local $r i64) (local $u i32) (local $v i32) (local $w i32) (local $x i32) (local $y i32) (local $z i32) (local $i i32) (local $k i32)
      (local.set $a (local.get $p0)) (local.set $u (local.get $p2))
      {body}
      (local.get $r))"""


def store_loop(rng):
    """A loop that leaves through the block around it and writes memory. It
    reads locals that live in memory elsewhere in the function."""
    run = Run(rng)
    t = rng.choice(["i32", "i64"])
    value = run.expr("i32", 2)
    exits = "".join(f"(br_if 1 (i32.eq (local.get $k) (local.get {rng.choice(LOCALS['i32'])})))" for _ in range(rng.randrange(0, 2)))
    change = run.statement() if rng.random() < 0.5 else ""
    limit = f"(i32.and (local.get {rng.choice(LOCALS['i32'])}) (i32.const 63))" if rng.random() < 0.3 else f"(i32.const {rng.randrange(0, 40)})"
    store = rng.choice(["i32.store8", "i32.store16", "i32.store"])
    address = f"(i32.and (i32.add (i32.wrap_i64 (local.get {rng.choice(LOCALS['i64'])})) (i32.shl (local.get $k) (i32.const 2))) (i32.const 4095))"
    return f"""(local.set $k (i32.const 0))
      (block (loop
        (br_if 1 (i32.ge_u (local.get $k) {limit}))
        {exits}
        ({store} {address} {value})
        {change}
        (local.set $k (i32.add (local.get $k) (i32.const 1)))
        (br 0)))
      (local.set $r (i64.add (local.get $r) (i64.extend_i32_u (local.get $k))))"""


def module(rng, count):
    functions = [function(rng, k) for k in range(count)]
    calls = []
    for k in range(count):
        for _ in range(2):
            args = " ".join(const(rng, t) for t in ("i64", "i64", "i32", "i32"))
            calls.append(f"(call $print (call $f{k} {args})) (call $line)")
    return f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (memory 1)
      (global $kept (mut i64) (i64.const 0))
      (global $flag (mut i64) (i64.const 0))
      (func $keep (param i64) (global.set $kept (i64.add (global.get $kept) (local.get 0))))
      (func $same (param i64) (result i64) (local.get 0))
      {"".join(functions)}
      (func (export "_start") (local $at i32) (local $h i64)
        {" ".join(calls)} (call $print (global.get $kept)) (call $line)
        (loop $next
          (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
          (local.set $at (i32.add (local.get $at) (i32.const 8)))
          (br_if $next (i32.lt_u (local.get $at) (i32.const 4096))))
        (call $print (local.get $h)) (call $line)))"""


# Branches that leave operands behind, some of them spilled around a call.
# Folding drops the second check; the first still needs the stack put back.
WAITING = """(module
  (import "goose" "print_i64" (func $print (param i64)))
  (import "goose" "newline" (func $line))
  (global $flag (mut i64) (i64.const 0))
  (global $kept (mut i64) (i64.const 0))
  (func $keep (param i64) (global.set $kept (i64.add (global.get $kept) (local.get 0))))
  (func $f (param $a i64) (param $b i64) (result i64) (local $r i64)
    (global.set $flag (i64.extend_i32_u (i64.eq (local.get $a) (i64.const 7))))
    (block $fail
      (local.set $r
        (i64.add (local.get $a)
          (i64.mul (local.get $b)
            (i64.xor (i64.rotl (local.get $a) (i64.const 3))
              (block (result i64) (call $keep (local.get $b)) (br_if $fail (i32.eqz (i64.eqz (global.get $flag)))) (local.get $b))))))
      (local.set $r (i64.xor (local.get $r)
        (block (result i64) (br_if $fail (i32.eqz (i64.eqz (global.get $flag)))) (local.get $a)))))
    (local.get $r))
  (func (export "_start")
    (call $print (call $f (i64.const 3) (i64.const 5))) (call $line)
    (call $print (call $f (i64.const 7) (i64.const 5))) (call $line)
    (call $print (call $f (i64.const 9) (i64.const 2))) (call $line)
    (call $print (global.get $kept)) (call $line)))"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=str(ROOT / "build/wtime-aot"))
    parser.add_argument("--seeds", type=int, default=12)
    parser.add_argument("--first", type=int, default=0)
    args = parser.parse_args()
    lines = 0
    variants = {"reference": ["--opt-size"], "default": [], "v3": ["--guard-pages", "--target-cpu", "x86-64-v3"],
                "v2": ["--target-cpu", "x86-64-v2"],
                "whole": ["--optimize", "--whole-program", "--unsafe-no-memory-checks"]}
    with tempfile.TemporaryDirectory(prefix="wtime-straight-") as directory:
        tmp = Path(directory)
        for seed in [-1, *range(args.first, args.first + args.seeds)]:
            text = WAITING if seed < 0 else module(random.Random(seed), 8)
            (tmp / "m.wat").write_text(text)
            subprocess.run(["wat2wasm", tmp / "m.wat", "-o", tmp / "m.wasm"], check=True)
            results = {}
            for name, flags in variants.items():
                subprocess.run([args.aot, tmp / "m.wasm", "--backend", "x64", *flags, "-o", tmp / name], check=True, capture_output=True)
                r = subprocess.run([tmp / name], capture_output=True, text=True, timeout=60)
                results[name] = (r.returncode, r.stdout, r.stderr)
            for name, result in results.items():
                if result != results["reference"]:
                    (tmp / "m.wat").replace(Path(tempfile.gettempdir()) / f"wtime-straight-{seed}.wat")
                    raise AssertionError(f"seed {seed} {name}: {results['reference']} != {result}"
                                         f" (module kept in {tempfile.gettempdir()}/wtime-straight-{seed}.wat)")
            lines += results["reference"][1].count("\n")
    print(f"Matched {lines} results of long arithmetic runs in {len(variants) - 1} builds")


if __name__ == "__main__":
    main()

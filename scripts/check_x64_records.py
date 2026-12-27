#!/usr/bin/env python3
"""Compare random x64 library functions that read records, some with default values, with the C backend.

The optimizing compiler moves loads to the branch that needs them and turns loads from two places into one. The programs mix
such reads with stores, calls that change memory, loops, and addresses at and beyond the end of memory."""
import argparse
import ctypes
from pathlib import Path
import random
import tempfile

from aot_library import call_export, compile_numeric

LOADS = {"i32.load": 4, "i32.load8_u": 1, "i32.load16_u": 2, "i32.load8_s": 1}
RECORDS, FIELDS, POINTERS = 3, 6, 3


class Function:
    def __init__(self, rng, name):
        self.rng, self.name, self.loops = rng, name, 0

    def pointer(self):
        rng = self.rng
        # Places of records near each other, and sometimes at the end of memory.
        return rng.choice([f"(i32.and (i32.shl (local.get $x) (i32.const {rng.randrange(4)})) (i32.const 248))",
                           f"(i32.add (i32.const {rng.choice([64, 128, 65536 - 24, 65536 - 40])}) (i32.and (local.get $s) (i32.const 24)))",
                           f"(local.get $p{rng.randrange(POINTERS)})"])

    def value(self, depth=2):
        rng = self.rng
        kind = rng.randrange(6 if depth else 3)
        if kind == 0:
            return f"(i32.const {rng.choice([0, 1, -1, 255, 65536, rng.getrandbits(31)])})"
        if kind == 1:
            return "(local.get $s)"
        if kind == 2:
            return f"(local.get $r{rng.randrange(RECORDS)}_{rng.randrange(FIELDS)})"
        op = rng.choice(["add", "sub", "xor", "and", "or", "mul", "shl", "shr_u", "lt_u", "eq", "rotl"])
        return f"(i32.{op} {self.value(depth - 1)} {self.value(depth - 1)})"

    def condition(self):
        rng = self.rng
        return rng.choice([f"(i32.and (local.get $x) (i32.const {1 << rng.randrange(8)}))", f"(i32.lt_u {self.value(1)} {self.value(1)})", self.value(1)])

    def read(self, record):
        """All fields from a pointer, or the default."""
        rng = self.rng
        fields = rng.sample(range(FIELDS), rng.randrange(2, FIELDS + 1))
        p = rng.randrange(POINTERS)
        shift = rng.choice([0, 0, 4, 16])
        loads = " ".join(f"(local.set $r{record}_{k} ({rng.choice(['i32.load'] * 6 + list(LOADS))} offset={4 * k + shift} (local.get $p{p})))" for k in fields)
        if rng.randrange(4) == 0:
            return loads
        if rng.randrange(3) == 0:
            other = " ".join(f"(local.set $r{record}_{k} (i32.load offset={4 * k + 8} (local.get $p{(p + 1) % POINTERS})))" for k in fields)
            if rng.randrange(3) == 0:
                other += f" (local.set $r{record}_{fields[0]} (i32.load offset=4 (local.get $p{(p + 1) % POINTERS})))"
        else:
            other = " ".join(f"(local.set $r{record}_{k} (i32.const {rng.choice([0, 0, k, -k, 1 << 31])}))" for k in fields)
        if rng.randrange(4) == 0:
            loads += f" (i32.store offset={4 * rng.randrange(8)} (local.get $p{rng.randrange(POINTERS)}) (local.get $s))"
        ways = [loads, other]
        rng.shuffle(ways)
        return f"(if {self.condition()} (then {ways[0]}) (else {ways[1]}))"

    def statement(self, depth):
        rng = self.rng
        kind = rng.randrange(12)
        if kind < 4:
            return self.read(rng.randrange(RECORDS))
        if kind == 4:
            return f"(local.set $p{rng.randrange(POINTERS)} {self.pointer()})"
        if kind == 5:
            return f"(i32.store offset={4 * rng.randrange(8)} (local.get $p{rng.randrange(POINTERS)}) {self.value()})"
        if kind == 6:
            return f"(local.set $s (call ${rng.choice(['pure', 'pure', 'change'])} (local.get $s) (local.get $p{rng.randrange(POINTERS)})))"
        if kind == 7 and depth and self.loops < 2:
            self.loops += 1
            n = self.loops
            return (f"(local.set $n{n} (i32.const {rng.randrange(1, 5)})) (loop $l{n} {self.block(depth - 1)}"
                    f" (br_if $l{n} (local.tee $n{n} (i32.sub (local.get $n{n}) (i32.const 1)))))")
        if kind in (8, 9) and depth:
            other = f"(else {self.block(depth - 1)})" if rng.randrange(2) else ""
            return f"(if {self.condition()} (then {self.block(depth - 1)}) {other})"
        if kind == 10 and depth < 3:
            return f"(if {self.condition()} (then (return (local.get $s))))"
        return f"(local.set $s (i32.add (i32.mul (local.get $s) (i32.const 31)) {self.value()}))"

    def block(self, depth):
        return "\n".join(self.statement(depth) for _ in range(self.rng.randrange(2, 7)))

    def text(self):
        fields = " ".join(f"(local $r{r}_{k} i32)" for r in range(RECORDS) for k in range(FIELDS))
        pointers = " ".join(f"(local $p{p} i32)" for p in range(POINTERS))
        start = " ".join(f"(local.set $p{p} {self.pointer()})" for p in range(POINTERS))
        return (f'(func (export "{self.name}") (param $x i32) (result i32) (local $s i32) (local $n1 i32) (local $n2 i32) {fields} {pointers}'
                f" (local.set $s (local.get $x)) {start}\n{self.block(3)}\n{self.block(3)}\n(i32.xor (local.get $s) {self.value()}))")


def module(rng, functions):
    data = "".join(f"\\{rng.randrange(256):02x}" for _ in range(512))
    end = "".join(f"\\{rng.randrange(256):02x}" for _ in range(64))
    names = [f"f{k}" for k in range(functions)]
    return f"""(module (memory (export "memory") 1 1) (data (i32.const 0) "{data}") (data (i32.const {65536 - 64}) "{end}")
  (func $pure (param i32 i32) (result i32) (i32.add (i32.mul (local.get 0) (i32.const 7)) (i32.load offset=4 (i32.and (local.get 1) (i32.const 1020)))))
  (func $change (param i32 i32) (result i32) (i32.store offset=8 (i32.and (local.get 1) (i32.const 1020)) (local.get 0)) (i32.const 5))
  {chr(10).join(Function(rng, name).text() for name in names)})""", names


def results(api, names):
    out = []
    for name in names:
        trap = ctypes.c_uint8()
        ctx = api.wtime_aot_new(None, None, 0, ctypes.byref(trap))
        assert ctx, trap.value
        out.append([call_export(api, ctx, name.encode(), x) for x in [*range(24), 37, 85, 170, 255, 1 << 30, (1 << 32) - 1]])
        api.wtime_aot_drop(ctx)
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=Path("build/wtime-aot"), type=Path)
    parser.add_argument("--seeds", default=12, type=int)
    parser.add_argument("--first", default=0, type=int)
    args = parser.parse_args()
    calls = traps = 0
    with tempfile.TemporaryDirectory() as folder:
        tmp = Path(folder)
        for seed in range(args.first, args.first + args.seeds):
            source, names = module(random.Random(seed), 30)
            expected = results(compile_numeric(args.aot, tmp, f"reference-{seed}", source, "c", ["--c-opt", "O1"]), names)
            for n, flags in enumerate((["--guard-pages"], [])):
                actual = results(compile_numeric(args.aot, tmp, f"x64-{seed}-{n}", source, "x64", flags), names)
                bad = [name for name, e, a in zip(names, expected, actual) if e != a]
                if bad:
                    kept = Path(tempfile.gettempdir()) / f"wtime-records-{seed}.wat"
                    kept.write_text(source)
                    raise SystemExit(f"seed {seed}, {' '.join(flags) or 'no options'}: {' '.join(bad)} differ from the C backend ({kept})")
            calls += sum(len(values) for values in expected)
            traps += sum(status != 0 for values in expected for status, _ in values)
    print(f"{calls} calls of functions that read records match the C backend, {traps} of them with traps")


if __name__ == "__main__":
    main()

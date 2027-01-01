#!/usr/bin/env python3
"""Compare random programs built with and without --optimize and --opt-size, and as libraries with the C backend."""

import argparse
import ctypes
from pathlib import Path
import random
import re
import subprocess
import tempfile

from aot_library import call_export, compile_numeric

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
    def __init__(self, rng, name, earlier, traps=False, wide=True, asks=False):
        self.asks = asks
        self.rng = rng
        self.traps = traps  # some operations trap
        self.wide = wide  # addresses have 64 bits
        self.name = name
        self.earlier = earlier  # functions it may call
        vectors = ["v128"] if traps and wide else []
        self.params = [rng.choice(SCALARS + ["i64", "i32", "i32"] + vectors) for _ in range(rng.choice([0, 1, 2, 3, 4, 5, 6, 7, 9]))]
        self.results = [rng.choice(SCALARS + ["i64", "i32"] + vectors) for _ in range(rng.choice([0, 1, 1, 1, 2, 3, 4, 5]))]
        if earlier and rng.random() < 0.3:  # so that it can end with a call
            self.results = rng.choice(earlier).results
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
        kind = "i64" if self.wide else "i32"
        if self.traps and rng.random() < 0.02:  # near the end of memory, or far after it
            far = [65535, 65532, 65528, 65520, 0x7FFF0000] + ([1 << 32, 1 << 47, -8, -65536] if self.wide else [])
            return f"({kind}.or {self.value(kind, depth - 1)} ({kind}.const {rng.choice(far)}))", rng.choice([0, 1, 8, 16, 70000, 0xFFFFFFF0])
        if self.wide:
            return self.address64(depth)
        if rng.random() < 0.4:
            index = f"(i32.and {self.value('i32', depth - 1)} (i32.const 4095))"
            return f"(i32.{rng.choice(['shl', 'mul'])} {index} (i32.const {rng.choice([0, 1, 2, 3])}))", rng.choice([0, 0, 1, 4, 8, 100, 4096])
        text, offset = self.address64(depth)
        return f"(i32.wrap_i64 {text})", offset

    def address64(self, depth):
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
        if self.asks and kind == "i32" and rng.random() < 0.05:
            return f"(call $host {self.value(kind, depth - 1)})"
        if depth <= 0 or rng.random() < 0.2:
            return constant(rng, kind) if rng.random() < 0.3 else self.get(kind)
        roll = rng.random()
        if kind in ("i32", "i64") and rng.random() < 0.05:
            return self.summed(kind, depth - 1)
        if kind in ("i32", "i64") and rng.random() < 0.05:
            return self.masked(kind, depth - 1)
        if kind in ("i32", "i64") and rng.random() < 0.03:
            return self.repeated(kind, self.value(kind, depth - 1))
        if rng.random() < 0.1:
            return f"(select {self.value(kind, depth - 1)} {self.value(kind, depth - 1)} {self.condition(depth)})"
        if rng.random() < 0.06:
            return self.carried(kind, depth)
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
                return f"({kind}.{rng.choice(['neg', 'sqrt', 'abs', 'ceil', 'floor', 'trunc', 'nearest'])} {self.value(kind, depth - 1)})"
            if roll < 0.55:  # the sign of a computed NaN may differ
                return f"({kind}.copysign {self.value(kind, depth - 1)} (call $clean_{kind} {self.value(kind, depth - 1)}))"
            if roll < 0.65:
                return f"({kind}.{rng.choice(['min', 'max'])} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
            return f"({kind}.{rng.choice(['add', 'sub', 'mul', 'div'])} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
        if roll < 0.4:
            return self.unary(kind, depth)
        if roll < 0.55 and kind == "i32":
            return self.condition(depth)
        if roll < 0.6:
            operation = rng.choice(["div_s", "div_u", "rem_s", "rem_u"])
            if self.traps and rng.random() < 0.1:
                return f"({kind}.{operation} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"
            divisor = f"({kind}.or {self.value(kind, depth - 1)} ({kind}.const {rng.choice([1, 1, 1, 3, 7, -1])}))"
            if operation == "div_s":  # the smallest number divided by -1 traps
                divisor = f"({kind}.and {divisor} ({kind}.const 255))"
            return f"({kind}.{operation} {self.value(kind, depth - 1)} {divisor})"
        return f"({kind}.{rng.choice(BINARY)} {self.value(kind, depth - 1)} {self.value(kind, depth - 1)})"

    def carried(self, kind, depth):
        """A block that leaves a value, which some branches carry out."""
        rng = self.rng
        inner = lambda: self.value(kind, depth - 1)
        self.labels += 1
        out, near = f"v{self.labels}", f"v{self.labels}n"
        value = rng.choice([inner, lambda: f"(loop (result {kind}) {inner()})"])()
        shape = rng.randrange(4)
        if shape == 0:  # sometimes all cases go to one block
            targets = " ".join(f"${rng.choice([out, near])}" for _ in range(rng.randint(1, 3)))
            last = f"(block ${near} (result {kind}) (br_table {targets} {value} {self.value('i32', 1)}))"
            return f"(block ${out} (result {kind}) {last} {f'(drop) {inner()}' if rng.random() < 0.5 else ''})"
        if shape == 1:
            return f"(block ${out} (result {kind}) (drop (br_if ${out} {value} {self.condition(1)})) {inner()})"
        if shape == 2:
            return f"(if (result {kind}) {self.condition(1)} (then {value}) (else {inner()}))"
        return value

    def unary(self, kind, depth):
        rng = self.rng
        inner = lambda other: self.value(other, depth - 1)
        if rng.random() < 0.15:
            source = rng.choice(["f32", "f64"])
            saturate = "" if self.traps and rng.random() < 0.1 else "sat_"
            return f"({kind}.trunc_{saturate}{source}_{rng.choice('su')} {inner(source)})"
        if self.traps and kind == ("i64" if self.wide else "i32") and rng.random() < 0.05:
            return rng.choice(["(memory.size)", f"(memory.grow ({kind}.and {inner(kind)} ({kind}.const 3)))"])
        if rng.random() < 0.08:
            return self.swapped(kind, inner(kind))
        if kind == "i32":
            return rng.choice([
                lambda: f"(i32.wrap_i64 {inner('i64')})", lambda: f"(i32.{rng.choice(['clz', 'ctz', 'popcnt', 'extend8_s', 'extend16_s'])} {inner('i32')})",
                lambda: f"(i32.eqz {inner('i32')})", lambda: f"(i64.eqz {inner('i64')})"])()
        return rng.choice([
            lambda: f"(i64.extend_i32_{rng.choice('us')} {inner('i32')})", lambda: f"(i64.extend_i32_u {inner('i32')})",
            lambda: f"(i64.{rng.choice(['clz', 'ctz', 'popcnt', 'extend8_s', 'extend16_s', 'extend32_s'])} {inner('i64')})",
            lambda: f"(i64x2.extract_lane {rng.randrange(2)} {inner('v128')})"])()

    def summed(self, kind, depth):
        """A long sum whose parts are known at different times, in any grouping."""
        rng, op = self.rng, self.rng.choice(["add", "add", "xor"])
        parts = [self.value(kind, depth if rng.random() < 0.3 else 0) for _ in range(rng.randint(3, 14))]
        if rng.random() < 0.3:
            parts[rng.randrange(len(parts))] = rng.choice(parts)
        while len(parts) > 1:
            at = rng.randrange(len(parts) - 1) if rng.random() < 0.3 else 0
            parts[at:at + 2] = [f"({kind}.{op} {parts[at]} {parts[at + 1]})"]
        return parts[0]

    def masked(self, kind, depth):
        """One of two numbers by a mask of only zeros or only ones, the borrows between parts of long numbers, or close to that."""
        rng, bits = self.rng, 32 if kind == "i32" else 64
        x, y, z = (self.value(kind, depth if rng.random() < 0.3 else 0) for _ in range(3))
        near = lambda c, other: other if rng.random() < 0.06 else c
        top = f"({kind}.shr_u {z} ({kind}.const {near(bits - 1, bits - 2)}))"
        if rng.random() < 0.4:
            term = [y, top] if rng.random() < 0.6 else [top, y]
            return f"({kind}.{rng.choice(['sub', 'sub', 'add'])} {' '.join(term)})"
        test = f"({kind}.{rng.choice(['eq', 'lt_u', 'lt_s'])} {z} {y})"
        bit = rng.choice([top, top, f"({kind}.and {z} ({kind}.const {near(1, 2)}))", test if bits == 32 else f"(i64.extend_i32_u {test})", z])
        mask = f"({kind}.sub ({kind}.const {near(0, 1)}) {bit})"
        other = f"({kind}.xor {mask} ({kind}.const {near(-1, -2)}))"
        parts = []
        for v, m in ((x, mask), (y, other)) if rng.random() < 0.5 else ((x, other), (y, mask)):
            parts.append(f"({kind}.and {' '.join([v, m] if rng.random() < 0.5 else [m, v])})")
        return f"({kind}.{rng.choice(['or', 'or', 'xor', 'add'])} {' '.join(parts)})"

    def repeated(self, kind, x):
        """An instruction with the same number as both of its operands, or as an operand and an address, or in both of its operands."""
        rng = self.rng
        index = rng.choice([k for k, t in enumerate(self.kinds()) if t == kind])
        get = f"(local.get {index})"
        if index >= len(self.kinds()) - 2:  # these count loops
            return get
        if rng.random() < 0.6:
            text, x = f"({kind}.{rng.choice(['div_u', 'div_s', 'rem_u', 'rem_s'])} {get} {get})", f"({kind}.or {x} ({kind}.const 1))"
        elif rng.random() < 0.4:  # the length of a part, such as a[at..at + 64]
            moved = [f"({kind}.add {get} {rng.choice([constant(rng, kind), self.get(kind)])})", rng.choice([get, f"({kind}.add {get} {constant(rng, kind)})"])]
            text = f"({kind}.sub {' '.join(moved if rng.random() < 0.8 else moved[::-1])})"
        elif rng.random() < 0.5:
            text = f"({kind}.{rng.choice(['shl', 'shr_u', 'rotl', 'sub', 'mul'])} {get} {get})"
        else:
            address = get if kind == ("i64" if self.wide else "i32") else f"(i64.extend_i32_u {get})" if self.wide else f"(i32.wrap_i64 {get})"
            text, x = f"({kind}.{rng.choice(['add', 'xor', 'sub'])} {get} ({kind}.load {address}))", f"({kind}.and {x} ({kind}.const 4095))"
        return f"(block (result {kind}) (local.set {index} {x}) {text})"

    def swapped(self, kind, x):
        """The bytes of a number in reverse order, as goosew writes it, or something close to that."""
        rng = self.rng
        index = rng.choice([k for k, t in enumerate(self.kinds()) if t == kind])
        get, near = f"(local.get {index})", lambda c, bits: c ^ 1 << rng.randrange(bits) if rng.random() < 0.06 else c
        turn = lambda bits, n: f"rotl {{}} ({kind}.const {near(n, 5)})" if rng.random() < 0.5 else f"rotr {{}} ({kind}.const {near(bits - n, 5)})"
        if kind == "i32":
            parts = [f"(i32.{turn(32, 24)})".format(f"(i32.and {get} (i32.const {near(0x00FF00FF, 32)}))"), f"(i32.{turn(32, 8)})".format(f"(i32.and {get} (i32.const {near(0xFF00FF00, 32)}))")]
            text = f"(i32.or {parts[0]} {parts[1]})"
        else:
            for n, mask in ((8, 0x00FF00FF00FF00FF), (16, 0x0000FFFF0000FFFF)):
                up = f"(i64.shl (i64.and {get} (i64.const {near(mask, 64)})) (i64.const {near(n, 6)}))"
                down = f"(i64.and (i64.shr_u {get} (i64.const {near(n, 6)})) (i64.const {near(mask, 64)}))"
                get = f"(i64.or {up} {down})"
            text = f"(i64.{turn(64, 32)})".format(get)
        if index >= len(self.kinds()) - 2:  # these count loops
            return text
        again = f"(local.set {index} {text})" if rng.random() < 0.3 else ""
        return f"(block (result {kind}) (local.set {index} {x}) {again} {text})"

    def condition(self, depth):
        rng = self.rng
        roll = rng.random()
        if depth > 1 and rng.random() < 0.15:
            return f"(i32.{rng.choice(['and', 'or'])} {self.condition(depth - 1)} {self.condition(depth - 1)})"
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
        if roll < 0.43:
            return self.update()
        if roll < 0.45 and "i32" in self.kinds()[:-2]:
            return self.cases(labels, loop)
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
            size = rng.choice([0, 1, 3, 4, 8, 12, 15, 16, 17, 24, 31, 32, 40, 63, 64, 65, 72, 96, 127, 128, 129, 200])
            target, source = self.address(1)[0], self.address(1)[0]
            kind = "i64" if self.wide else "i32"
            length = f"({kind}.const {size})" if rng.random() < 0.8 else f"({kind}.and {self.value(kind, 1)} ({kind}.const 127))"
            if self.traps and rng.random() < 0.1:
                length = f"({kind}.const 5000)"
            return rng.choice([f"(memory.copy {target} {source} {length})", f"(memory.fill {target} {self.value('i32', 1)} {length})", f"(memory.fill {target} (i32.const {rng.choice([0, 0, 256])}) {length})"])
        if roll < 0.72 and self.earlier and self.calls < 3 and (not loop or any(callee.leaf() for callee in self.earlier)):
            self.calls += 1
            callee = rng.choice([callee for callee in self.earlier if not loop or callee.leaf()])
            arguments = " ".join(self.value(kind, 2) for kind in callee.params)
            sets = " ".join(f"(local.set {rng.choice([k for k, t in enumerate(self.kinds()[:-2]) if t == kind])})" if kind in self.kinds()[:-2] else "drop"
                            for kind in reversed(callee.results))
            if self.traps and rng.random() < 0.15:  # through the table
                types = f"(param {' '.join(callee.params)}) (result {' '.join(callee.results)})"
                return f"(call_indirect {types} {arguments} (i32.const {callee.name[1:]})) {sets}"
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
        if roll < 0.84 and self.loops < 2 and not loop:
            self.loops += 1
            return self.counting(label, labels)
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

    def counting(self, label, labels):
        """A loop that counts with constants, and tests and addresses that depend on the counter."""
        rng = self.rng
        counter = len(self.kinds()) - 1
        start, step = rng.choice([0, 0, 1, 3, 16, -3, 100]), rng.choice([1, 1, 1, 2, 3, 4, 16, 17])
        limit = start + step * rng.choice([1, 2, 4, 8, 20]) + rng.choice([0, 0, 0, 1, -1])
        near = lambda: rng.choice([start, limit]) + rng.choice([-step, -1, 0, 0, 1, step]) + rng.choice([0, 0, -3, 5])
        get, spot = f"(local.get {counter})", rng.choice([4096, 65536 - 8 * limit, 0] if self.traps else [4096])

        # An address that is often used first by itself, and then with what the loop adds to it.
        fixed, before = f"(i64.const {spot})", ""
        locals64 = [k for k, t in enumerate(self.kinds()[:-2]) if t == "i64"]
        if locals64 and rng.random() < 0.6:
            index = rng.choice(locals64)
            fixed = f"(local.get {index})"
            before = f"(local.set {index} (i64.add (i64.const {spot}) (i64.and {self.value('i64', 1)} (i64.const {rng.choice([24, 56])}))))"
            if rng.random() < 0.8:
                before += f" (global.set $i64 (i64.load {fixed if self.wide else f'(i32.wrap_i64 {fixed})'}))"

        def number():
            shift, by = rng.choice([0, 0, 1, 2]), rng.choice([0, 0, -1, -3, 1, 5, 64, 1 << 40])
            text = rng.choice([get, get, f"(i64.shl {get} (i64.const {shift}))", f"(i64.and {self.value('i64', 1)} (i64.const {rng.choice([7, 15, 255])}))",
                               f"(i64.shr_u {get} (i64.const {shift}))", f"(i64.extend_i32_u (i32.add (i32.wrap_i64 {get}) (i32.const {by % 2**32})))"])
            return rng.choice([f"(i64.add {text} (i64.const {by}))", f"(i64.sub (i64.const {near()}) {text})", text, f"(i64.sub {text} (i64.const {by}))"])

        def probe():
            if rng.random() < 0.5:
                kind = rng.choice(["i64", "i64", "i32"])
                x, c = number(), near() if rng.random() < 0.8 else rng.choice([-1, -(1 << 63), (1 << 63) - 1, 0])
                x, c = (x, c) if kind == "i64" else (f"(i32.wrap_i64 {x})", c % 2**32)
                then = rng.choice([f"(br ${label}o)", self.statement(labels, True)]) if rng.random() < 0.3 else f"(global.set $i64 (i64.add (global.get $i64) (i64.const {rng.randrange(99)})))"
                return f"(if ({kind}.{rng.choice(COMPARE)} {x} ({kind}.const {c})) (then {then}) (else (global.set $i64 (i64.rotl (global.get $i64) (i64.const 1)))))"
            by, shift = rng.choice([0, 0, -1, -3, 1, 5]), rng.choice([0, 2, 3])
            base = rng.choice([fixed, fixed, f"(i64.add (i64.const {spot}) (i64.and {self.value('i64', 1)} (i64.const 56)))"])
            address = f"(i64.add {base} (i64.shl (i64.add {get} (i64.const {by})) (i64.const {shift})))"
            if not self.wide:
                address = f"(i32.wrap_i64 {address})"
            return rng.choice([f"(i64.store offset={rng.choice([0, 0, 8])} {address} (global.get $i64))", f"(global.set $i64 (i64.xor (global.get $i64) (i64.load {address})))"])

        body = "\n".join(rng.choice([probe, probe, probe, lambda: self.statement(labels + [label + "o"], True)])() for _ in range(rng.randint(1, 5)))
        up = f"(local.set {counter} (i64.add {get} (i64.const {step})))"
        below = rng.choice(["lt_s", "lt_s", "le_s"])
        first = f"(memory.fill ({'i64' if self.wide else 'i32'}.const {spot}) (i32.const 0) ({'i64' if self.wide else 'i32'}.const {rng.choice([64, 200])}))" if rng.random() < 0.3 and spot == 4096 else ""
        first += before
        if rng.random() < 0.6:
            over = "ge_s" if below == "lt_s" else "gt_s"
            return f"{first} (local.set {counter} (i64.const {start})) (block ${label}o (loop ${label} (br_if ${label}o (i64.{over} {get} (i64.const {limit}))) {body} {up} (br ${label})))"
        return f"{first} (local.set {counter} (i64.const {start})) (block ${label}o (loop ${label} {body} {up} (br_if ${label} (i64.{below} {get} (i64.const {limit})))))"

    def update(self):
        """Changes a number in memory."""
        rng = self.rng
        kind = rng.choice(["i32", "i64"])
        address, offset = self.address(1)
        old, other = f"({kind}.load offset={offset} {address})", self.value(kind, 1)
        if rng.random() < 0.3:
            old, other = other, old
        return f"({kind}.store offset={offset} {address} ({kind}.{rng.choice(['add', 'sub', 'and', 'or', 'xor', 'mul'])} {old} {other}))"

    def cases(self, labels, loop):
        """A jump table whose cases compare the same number again."""
        rng = self.rng
        x = rng.choice([k for k, t in enumerate(self.kinds()[:-2]) if t == "i32"])
        first, count = rng.choice([0, 1, 5, 0xFFFFFFFE]), rng.randint(2, 5)
        self.labels += 1
        end = f"s{self.labels}"
        names = [f"{end}c{k}" for k in range(count)]
        index = rng.choice([f"(i32.sub (local.get {x}) (i32.const {first}))", f"(i32.add (local.get {x}) (i32.const {-first & 0xFFFFFFFF}))"]) if first else f"(local.get {x})"
        targets = " ".join(f"${rng.choice(names) if rng.random() < 0.2 else name}" for name in names + [end])
        text = f"(br_table {targets} {index})"
        for name in names:
            near = (first + rng.randrange(-1, count + 1)) & 0xFFFFFFFF
            same = f"(i32.{rng.choice(COMPARE)} (local.get {x}) (i32.const {near}))"
            text = f"(block ${name} {text}) (if {same} (then {self.body(labels, loop)})) {f'(br ${end})' if rng.random() < 0.8 else ''}"
        return f"(local.set {x} (i32.add (i32.and {self.value('i32', 1)} (i32.const 7)) (i32.const {(first - 1) & 0xFFFFFFFF}))) (block ${end} {text})"

    def leaf(self):
        return self.small and self.calls == 0

    def body(self, labels, loop):
        return "\n".join(self.statement(labels, loop) for _ in range(1 if self.small else self.rng.randint(1, 5)))

    def leave(self):
        return f"{self.last_call() or ' '.join(self.get(kind) for kind in self.results)} return"

    def last_call(self):
        """A call that gives the results of this function."""
        callees = [callee for callee in self.earlier if callee.results == self.results]
        if not callees or self.calls >= 3 or self.rng.random() < 0.5:
            return ""
        self.calls += 1
        callee = self.rng.choice(callees)
        return f"(call ${callee.name} {' '.join(self.value(kind, 2) for kind in callee.params)})"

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
          {self.last_call() or ' '.join(self.value(kind, 2) for kind in self.results)})"""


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


ACCESS = re.compile(r"(\.(?:load|store)\d*(?:_[su])?) (?:offset=(\d+) )?\(")


def distant(rng, text):
    """Moves most loads and stores of a module beyond 2 GiB, where an instruction cannot hold the offset. Compilers put it
    into the instruction or add it before."""
    base = rng.choice([1 << 31, 3 << 30, 5 << 30]) + 8 * rng.randrange(4)
    result, last = [], 0
    for found in ACCESS.finditer(text):
        if rng.random() < 0.2:
            continue
        offset, start = int(found[2] or 0), found.end() - 1
        offset = base + (offset % 64 if rng.random() < 0.8 else offset)  # the compiler looks for a place that many use
        result.append(text[last:found.start()] + found[1])
        if rng.random() < 0.5:
            result.append(f" offset={offset} ")
            last = start
            continue
        depth, end = 0, start
        while end == start or depth:
            depth += {"(": 1, ")": -1}.get(text[end], 0)
            end += 1
        if ACCESS.search(text, start, end):  # an access in the address moves itself
            result.append(f" offset={offset} ")
            last = start
            continue
        result.append(f" (i64.add {text[start:end]} (i64.const {offset}))")
        last = end
    pages = (base >> 16) + 2
    return ("".join(result) + text[last:]).replace('(memory (export "memory") i64 1 1)', f'(memory (export "memory") i64 {pages} {pages})')


HELPERS = """(global $i32 (mut i32) (i32.const 7))
      (global $i64 (mut i64) (i64.const -9))
      (func $clean_f64 (param f64) (result f64)
        (if (result f64) (f64.eq (local.get 0) (local.get 0)) (then (local.get 0)) (else (f64.const 7))))
      (func $clean_f32 (param f32) (result f32)
        (if (result f32) (f32.eq (local.get 0) (local.get 0)) (then (local.get 0)) (else (f32.const 7))))"""


def exports(rng, count, wide, asks=False):
    """Random functions, some of which trap, an export c0, c1, ... for each call, and an export with a hash of all state."""
    functions = []
    for index in range(count):
        functions.append(Function(rng, f"f{index}", functions[-8:], True, wide, asks))
    texts = [function.text() for function in functions]
    bits = {"i64": "{}", "i32": "(i64.extend_i32_u {})", "f64": "(i64.reinterpret_f64 (call $clean_f64 {}))", "f32": "(i64.extend_i32_u (i32.reinterpret_f32 (call $clean_f32 {})))",
            "v128": "(i64x2.extract_lane 0 (i8x16.shuffle 0 1 18 19 4 5 30 31 8 9 10 11 12 13 14 15 {0} {0}))"}
    calls = []
    for number, function in enumerate(function for function in functions for _ in range(3)):
        arguments = " ".join(constant(rng, kind) for kind in function.params)
        local = " ".join(f"(local $r{k} {kind})" for k, kind in enumerate(function.results))
        sets = " ".join(f"(local.set $r{k})" for k in reversed(range(len(function.results))))
        mix = "".join(f"(local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) {bits[kind].format(f'(local.get $r{k})')}))" for k, kind in enumerate(function.results))
        calls.append(f'(func $c{number} (export "c{number}") (param i32) (result i64) {local} (local $h i64) (call ${function.name} {arguments}) {sets} {mix} (local.get $h))')
    size, pages = ("i64", "(memory.size)") if wide else ("i32", "(i64.extend_i32_u (memory.size))")
    return f"""
      (memory (export "memory") {size} 1 2)
      (table funcref (elem {' '.join(f'${function.name}' for function in functions)}))
      {HELPERS}
      (func $state (export "state") (param i32) (result i64) (local $at {size}) (local $h i64)
        (local.set $h (i64.add (i64.mul (i64.extend_i32_u (global.get $i32)) (i64.const 31)) (global.get $i64)))
        (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) {pages}))
        (loop $next
          (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
          (br_if $next ({size}.lt_u (local.tee $at ({size}.add (local.get $at) ({size}.const 8))) ({size}.mul (memory.size) ({size}.const 65536)))))
        (local.get $h))
      {"".join(texts)} {"".join(calls)}"""


def library(rng, count, asks=False):
    """With `asks`, functions call the host, which can allocate. That changes a global and the size of memory."""
    if not asks:
        return f"(module {exports(rng, count, False)})"
    return f"""(module (import "env" "host" (func $host (param i32) (result i32))) {exports(rng, count, False, True)}
      (func (export "squid:allocate") (param i32) (result i32)
        (global.set $i32 (i32.add (global.get $i32) (local.get 0)))
        (drop (memory.grow (i32.eqz (i32.and (local.get 0) (i32.const 7)))))
        (i32.xor (global.get $i32) (memory.size))))"""


HOST = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint64, ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint64))


def host_for(library):
    """Answers with the argument, what the library allocates and how long memory is. It fails for some arguments."""
    def answer(data, active, number, token, argument, result):
        argument &= 0xFFFFFFFF
        if argument % 61 == 60:
            return 1
        place, trap, memory, length = ctypes.c_uint32(), ctypes.c_uint8(), ctypes.c_void_p(), ctypes.c_size_t()
        if argument % 3 == 0 and library[0].wtime_aot_active_allocate(ctypes.c_void_p(active), argument, ctypes.byref(place), ctypes.byref(trap)):
            return 1
        library[0].wtime_aot_active_mem_data(ctypes.c_void_p(active), ctypes.byref(memory), ctypes.byref(length))
        result[0] = (argument * 31 + place.value + length.value) % 2**32
        return 0
    return HOST(answer)


def checked(rng, count, wide):
    """A program that runs the calls after the first few, as many as it has arguments, until one traps."""
    calls = " ".join(f"""(if (i64.le_u (local.get $first) (i64.const {n}))
      (then (call $print (i64.const {n})) (call $line) (call $print (call $c{n} (i32.const 0))) (call $line) (call $print (call $state (i32.const 0))) (call $line)))""" for n in range(3 * count))
    return f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $line))
      (import "env" "gs_os_arg_count" (func $arguments (result i64)))
      {exports(rng, count, wide)}
      (func (export "_start") (local $first i64) (local.set $first (i64.sub (call $arguments) (i64.const 1))) {calls}))"""


DEEP = """(module (memory (export "memory") 1 1) (global $depth (mut i32) (i32.const 0)) (table funcref (elem $table))
  (func $plain (param i32) (result i32)
    (global.set $depth (i32.add (global.get $depth) (i32.const 1)))
    (i32.add (call $plain (i32.add (local.get 0) (i32.const 1))) (local.get 0)))
  (func $large (param i32 i64 f64 i32 i32 i32 i32 i32) (result i32 i32 i64) (local v128 v128 v128)
    (local.set 8 (i32x4.splat (local.get 0))) (local.set 9 (i64x2.splat (local.get 1))) (local.set 10 (f64x2.splat (local.get 2)))
    (call $large (i32.add (local.get 0) (i32.const 1)) (local.get 1) (local.get 2) (local.get 7) (local.get 6) (local.get 5) (local.get 4) (local.get 3))
    (v128.store (i32.const 0) (v128.xor (local.get 8) (v128.xor (local.get 9) (local.get 10)))))
  (func $table (param i32) (result i32)
    (i32.add (call $other (i32.add (local.get 0) (i32.const 1))) (local.get 0)))
  (func $other (param i32) (result i32)
    (i32.mul (call_indirect (param i32) (result i32) (local.get 0) (i32.const 0)) (i32.const 3)))
  (func $count (param i32) (result i32)
    (if (result i32) (local.get 0) (then (i32.add (call $count (i32.sub (local.get 0) (i32.const 1))) (i32.const 1))) (else (i32.const 0))))
  (func (export "plain") (param i32) (result i64) (i64.extend_i32_u (call $plain (local.get 0))))
  (func (export "large") (param i32) (result i64)
    (call $large (local.get 0) (i64.const 1) (f64.const 2) (i32.const 3) (i32.const 4) (i32.const 5) (i32.const 6) (i32.const 7))
    (drop) (drop) (i64.extend_i32_u))
  (func (export "table") (param i32) (result i64) (i64.extend_i32_u (call $table (local.get 0))))
  (func (export "count") (param i32) (result i64) (i64.extend_i32_u (call $count (local.get 0))))
  (func (export "depth") (param i32) (result i64) (i64.extend_i32_u (global.get $depth))))"""


SIZES = [1, 2, 3, 4, 5, 7, 8, 9, 12, 15, 16, 17, 24, 31, 32, 33, 48, 63, 64, 65]
EDGE = f"""(module (memory (export "memory") 1 1) (data (i32.const 0) "{''.join(chr(97 + k % 26) for k in range(200))}")
  (func (export "state") (param i32) (result i64) (local $at i32) (local $h i64)
    (loop $next
      (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load offset=65408 (local.get $at))))
      (br_if $next (i32.lt_u (local.tee $at (i32.add (local.get $at) (i32.const 8))) (i32.const 128))))
    (local.get $h))
  {" ".join(f'(func (export "copy{n}") (param i32) (result i64) (memory.copy (local.get 0) (i32.const 3) (i32.const {n})) (i64.const 0))'
            f'(func (export "fill{n}") (param i32) (result i64) (memory.fill (local.get 0) (local.get 0) (i32.const {n})) (i64.const 0))'
            f'(func (export "from{n}") (param i32) (result i64) (memory.copy (i32.const 65420) (local.get 0) (i32.const {n})) (i64.const 0))' for n in SIZES)})"""


# Every size of load and store, alone and after another one of the same address that reaches less or further.
ACCESS_LOADS = [(f"{t}.load{w}", t, size) for t, w, size in (
    ("i32", "", 4), ("i32", "8_s", 1), ("i32", "8_u", 1), ("i32", "16_s", 2), ("i32", "16_u", 2), ("i64", "", 8), ("i64", "8_u", 1), ("i64", "16_s", 2),
    ("i64", "32_u", 4), ("f32", "", 4), ("f64", "", 8), ("v128", "", 16), ("v128", "8x8_s", 8), ("v128", "16x4_u", 8), ("v128", "32x2_s", 8),
    ("v128", "8_splat", 1), ("v128", "16_splat", 2), ("v128", "32_splat", 4), ("v128", "64_splat", 8), ("v128", "32_zero", 4), ("v128", "64_zero", 8))]
ACCESS_STORES = [("i32.store", "i32", 4), ("i32.store8", "i32", 1), ("i32.store16", "i32", 2), ("i64.store", "i64", 8), ("i64.store32", "i64", 4), ("f32.store", "f32", 4),
                 ("f64.store", "f64", 8), ("v128.store", "v128", 16)]
OFFSETS = [0, 1, 40, 65535, 2**31 - 1, 2**31, 2**32 - 1]


def accesses():
    """A library with an export for each access, and for each the addresses around the last one that is valid."""
    as_int = {"i32": "(i64.extend_i32_u {})", "i64": "{}", "f32": "(i64.extend_i32_u (i32.reinterpret_f32 {}))", "f64": "(i64.reinterpret_f64 {})",
              "v128": "(i64.xor (i64x2.extract_lane 0 (local.tee 1 {})) (i64x2.extract_lane 1 (local.get 1)))"}
    number = {"i32": "(i32.const 77)", "i64": "(i64.const 78)", "f32": "(f32.const 7.5)", "f64": "(f64.const 8.5)", "v128": "(v128.const i64x2 79 80)"}
    exports, calls = [], []

    def add(size, offset, body, value="(i64.const 1)"):
        name = f"a{len(exports)}"
        exports.append(f'(func (export "{name}") (param i32) (result i64) (local v128) {body} {value})')
        end = 2**17 - offset - size
        calls.extend((name.encode(), at % 2**32) for at in {end - 1, end, end + 1, -1, -size, -offset, 2**31, 0})

    for offset in OFFSETS:
        for op, t, size in ACCESS_LOADS:
            add(size, offset, "", as_int[t].format(f"({op} offset={offset} (local.get 0))"))
        for op, t, size in ACCESS_STORES:
            add(size, offset, f"({op} offset={offset} (local.get 0) {number[t]})")
        for k, size in enumerate((1, 2, 4, 8)):
            lane = f"lane offset={offset} {15 >> k} (local.get 0) (v128.const i64x2 81 82)"
            add(size, offset, "", as_int["v128"].format(f"(v128.load{8 * size}_{lane})"))
            add(size, offset, f"(v128.store{8 * size}_{lane})")
    for first, second in ((0, 8), (8, 0), (4, 5), (0, 65528), (16, 16)):
        for between in ("", "(i32.store (i32.const 64) (i32.const 5))", "(global.set $g (i64.const 9))", "(drop (memory.grow (i32.const 0)))"):
            load = lambda offset: f"(i64.load offset={offset} (local.get 0))"
            add(8, max(first, second), f"(local.set 1 (i64x2.splat {load(first)})) {between}", f"(i64.add (i64x2.extract_lane 0 (local.get 1)) {load(second)})")
            add(8, max(first, second), f"(i64.store offset={first} (local.get 0) (i64.const 3)) {between} (i64.store offset={second} (local.get 0) (i64.const 4))")
            add(8, max(first, second), f"(drop {load(first)}) {between} (if (i32.and (local.get 0) (i32.const 1)) (then (drop {load(second)})))")
    state = """(func (export "state") (param i32) (result i64) (local $at i32) (local $h i64) (local.set $h (global.get $g))
      (loop $next (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) (i64.load (local.get $at))))
        (br_if $next (i32.lt_u (local.tee $at (i32.add (local.get $at) (i32.const 8))) (i32.const 131072))))
      (local.get $h))
      (func (export "grow") (param i32) (result i64) (i64.extend_i32_u (memory.grow (local.get 0))))"""
    return f'(module (memory (export "memory") 1 3) (global $g (mut i64) (i64.const 0)) {state} {" ".join(exports)})', calls


def large(source):
    """The same library above the size from which its functions are compiled in parallel, a part of them with more optimizations."""
    return f'{source.rstrip().removesuffix(")")} (@custom "pad" "{"p" * 65536}"))'


LEAF = "(select (f64.mul (local.get 0) (f64.const 1.5)) (f64.sub (local.get 1) (local.get 2)) (f64.lt (local.get 1) (local.get 2)))"
FAR = 9000


def shapes():
    """Libraries that are hard on the compiler: many sums across calls, many blocks, many exits, shared conditions, x / x."""
    head = '(module (memory (export "memory") 1 1)'
    load = lambda k: f"(f64.load offset={8 * k} (local.get $p))"
    sums = "".join(f"(local.set $s{k} (f64.add (local.get $s{k}) (f64.mul {load(k)} (f64.const {k + 1}))))" for k in range(6))
    calls = "".join(f"(f64.store offset={8192 + 8 * k} (local.get $p) (call $leaf {load(0)} {load(k)} {load(2)}))" for k in range(8))
    total = "(f64.const 0)"
    for k in range(6):
        total = f"(f64.add (f64.mul {total} (f64.const 1.5)) (local.get $s{k}))"
    for twin in ("", f"(func $twin (param f64 f64 f64) (result f64) {LEAF})"):  # with and without a function to fold with
        yield f"""{head} {twin} (func $leaf (param f64 f64 f64) (result f64) {LEAF})
      (func (export "f") (param i32) (result i64) (local $p i32) {" ".join(f"(local $s{k} f64)" for k in range(6))}
        (loop $fill (f64.store (local.get $p) (f64.convert_i32_s (i32.sub (i32.rem_u (i32.mul (local.get $p) (i32.const 7919)) (i32.const 1000)) (i32.const 500))))
          (br_if $fill (i32.lt_u (local.tee $p (i32.add (local.get $p) (i32.const 8))) (i32.const 4096))))
        (local.set $p (i32.const 0))
        (loop $next {sums} {calls}
          (br_if $next (i32.lt_u (local.tee $p (i32.add (local.get $p) (i32.const 8))) (i32.const 3000))))
        (i64.reinterpret_f64 {total})))"""
    yield (f'{head} (func (export "f") (param i32) (result i64) {"(local i64)" * 1500}'
           + "".join(f"(if (i32.load8_u offset={k} (local.get 0)) (then (local.set {1 + k % 1500} (i64.add (local.get {1 + (k * 7 + 3) % 1500}) (i64.const {k})))))" for k in range(4000))
           + "(local.get 1)" + "".join(f"(i64.xor (local.get {k + 1}))" for k in range(1, 1500)) + "))")
    yield (f'{head} (func (export "f") (param i32) (result i64) (local $x i64) (local $n i64) (local.set $x (i64.extend_i32_u (local.get 0)))'
           + "".join(f"(if (i32.and (local.get 0) (i32.const {1 << k % 5})) (then (local.set $n (i64.add (local.get $n) (i64.const {k})))))" for k in range(FAR // 9))
           + "(if (local.get 0) (then (nop)))" * FAR + "(i64.add (local.get $x) (local.get $n))))")
    yield (f'{head} (func (export "f") (param i32) (result i64) (local $x i64) (local.set $x (i64.const 5)) (block '
           + "".join(f"(br_if 0 (i32.load8_u offset={k} (local.get 0)))" for k in range(FAR)) + ") (i64.add (local.get $x) (i64.extend_i32_u (local.get 0)))))")
    chain = "".join(f"(local.set $a (i32.or (local.get $a) (i32.shr_u (local.get $b) (i32.const {k % 31})))) (local.set $b (i32.or (local.get $a) (local.get $b)))" for k in range(60))
    yield f'{head} (func (export "f") (param $a i32) (result i64) (local $b i32) {chain} (if (local.get $a) (then (if (local.get $b) (then (return (i64.const 3)))))) (i64.const 4)))'

    yield (f'{head} (func (export "f") (param i32) (result i64) (local $x i64) (local $n i64)'
           "(loop $next (local.set $x (i64.rem_s (i64.const 32767) (i64.or (i64.extend_i32_u (local.get 0)) (i64.const 32769))))"
           "(br_if $next (i64.lt_u (local.tee $n (i64.add (local.get $n) (i64.const 1))) (i64.const 9))))"
           "(i64.div_u (local.get $x) (local.get $x))))")

    # The optimizing generator leaves this function to the other one after it has compiled the indirect call, because the
    # counter of the loop turns out to be a constant. The other one then uses the numbers of its labels again. It has two
    # for each popcnt, so that the number of the call's label goes to one of the arms, which are too long for short jumps.
    counts = "".join(f"(local.set $x (i64.add (local.get $x) (i64.popcnt (i64.xor (local.get $x) (i64.const {k})))))" for k in range(10))
    arm = lambda c: "".join(f"(local.set $x (i64.xor (i64.mul (local.get $x) (i64.const {c})) (i64.const {k})))" for k in range(20))
    arms = "".join(f"(if (i32.and (local.get 0) (i32.const {1 << k})) (then {arm(3)}) (else {arm(5)}))" for k in range(8))
    yield (f'{head} (table funcref (elem $callee)) (func $callee (param i64) (result i64) (i64.add (local.get 0) (i64.const 1)))'
           ' (func (export "f") (param i32) (result i64) (local $x i64) (local $y i64) (local $n i64)'
           " (local.set $y (call_indirect (param i64) (result i64) (i64.extend_i32_u (local.get 0)) (i32.const 0)))"
           " (local.set $n (i64.const 100)) (block $out (loop $next (br_if $out (i64.ge_s (local.get $n) (i64.const 101)))"
           " (local.set $x (i64.load (i32.wrap_i64 (select (local.get $x) (local.get $y) (i64.ne (i64.and (local.get $n) (local.get $n)) (i64.const 0))))))"
           " (local.set $n (i64.add (local.get $n) (i64.const 2))) (br $next)))"
           f" {counts} {arms} (i64.add (local.get $x) (local.get $y))))")


def open_library(aot, directory, name, source, backend, options, host=None, cached=True):
    api = compile_numeric(aot, directory, name, source, backend, options, cached=cached)
    context = api.wtime_aot_new(None, host, 0, ctypes.byref(ctypes.c_uint8()))
    assert context
    return api, context


def replay_hint(args, group, seed):
    return f"replay with --replay {group} --first {seed} --functions {args.functions}"


def check_libraries(args, directory):
    """Results, kinds of traps and all of memory after each call. Memory may grow and calls may leave it."""
    flags = set(Path("/proc/cpuinfo").read_text().split("flags", 1)[1].split("\n", 1)[0].split())
    targets = ["x86-64-v2"] + (["x86-64-v3"] if {"avx2", "bmi1", "bmi2", "fma", "movbe"} <= flags else [])
    if {"avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"} <= flags:
        targets.append("x86-64-v4")
    checked = traps = 0
    for seed in range(args.first, args.first + args.libraries):
        source = library(random.Random(seed), args.functions, seed % 2 == 0)
        expected = None
        counts = directory / f"s{seed}.counts"
        whole = ["--guard-pages", "--target-cpu", targets[-1], "--whole-program"]
        # The run that counts blocks comes before the build that uses its counts.
        builds = [("c", "c", ["--c-opt", "O1"])] + [(cpu, "x64", ["--guard-pages", "--target-cpu", cpu]) for cpu in targets]
        builds += [(f"{size}checks", "x64", ["--target-cpu", targets[seed % len(targets)]]) for size in ("", "large-")] + [("large-guards", "x64", ["--guard-pages"])]
        builds += [("counting", "x64", [*whole, "--count-blocks", counts]), ("counted", "x64", [*whole, "--block-counts", counts])]
        for name, backend, options in builds:
            opened = []
            host = host_for(opened)
            api, context = open_library(args.aot, directory, f"s{seed}-{name}", large(source) if "large" in name else source, backend, options, host, "--whole-program" not in options)
            opened.append(api)
            results = []
            for number in range(3 * args.functions):
                results.append(call_export(api, context, f"c{number}".encode(), 0))
                results.append(call_export(api, context, b"state", 0))
            api.wtime_aot_drop(context)
            if expected is None:
                expected = results
                checked += len(results) // 2
                traps += sum(1 for status, _ in results if status)
            elif results != expected:
                if args.keep:
                    args.keep.write_text(source)
                at = next(k for k, pair in enumerate(zip(expected, results)) if pair[0] != pair[1])
                raise SystemExit(f"library {seed} for {name}: call c{at // 2} {'returns' if at % 2 == 0 else 'leaves'} {results[at]} instead of {expected[at]}\n"
                                 f"{replay_hint(args, 'library', seed)}")
        assert any(counts.read_bytes()[4096:]), "no block of a library was counted"
    assert traps or args.libraries < 5, "no library trapped"
    if args.replay:
        print(f"Replayed library {args.first} against C in {checked} calls, {traps} traps, on {', '.join(targets)} and with counts")
        return
    counts = directory / "deep.counts"
    for name, cpu, options in [(cpu, cpu, []) for cpu in targets] + [
            ("checks", targets[-1], ["checks"]), ("large", targets[-1], ["large"]), ("large-checks", targets[-1], ["large", "checks"]),
            ("counting", targets[-1], ["--whole-program", "--count-blocks", counts]),
            ("counted", targets[-1], ["--whole-program", "--block-counts", counts])]:
        api, context = open_library(args.aot, directory, f"deep-{name}", large(DEEP) if "large" in options else DEEP, "x64",
                                    ["--target-cpu", cpu, *([] if "checks" in options else ["--guard-pages"]), *(o for o in options if o not in ("large", "checks"))], cached=not options)
        old, reference = open_library(args.aot, directory, "deep-c", DEEP, "c", [])
        for export in (b"plain", b"large", b"table") * 3:
            actual, want = call_export(api, context, export, 1), call_export(old, reference, export, 1)
            assert actual == want and want[0], f"endless recursion in {export.decode()} for {name}: {actual} instead of {want}"
            assert call_export(api, context, b"count", 1000) == (0, 1000)
        assert call_export(api, context, b"depth", 0)[1] > 1000
        api.wtime_aot_drop(context)
        old.wtime_aot_drop(reference)
        outcomes = []
        for api, context in ((open_library(args.aot, directory, f"edge-{cpu}", EDGE, "x64", ["--guard-pages", "--target-cpu", cpu])),
                             open_library(args.aot, directory, f"edge-checks-{cpu}", EDGE, "x64", ["--target-cpu", cpu]),
                             open_library(args.aot, directory, f"edge-large-{cpu}", large(EDGE), "x64", ["--target-cpu", cpu]),
                             open_library(args.aot, directory, f"edge-guards-{cpu}", large(EDGE), "x64", ["--guard-pages", "--target-cpu", cpu]),
                             open_library(args.aot, directory, "edge-c", EDGE, "c", [])):
            outcomes.append([call_export(api, context, name, value) for n in SIZES for kind in ("copy", "fill", "from")
                             for at in range(65536 - n - 1, 65537) for name, value in ((f"{kind}{n}".encode(), at), (b"state", 0))])
            api.wtime_aot_drop(context)
        assert all(outcome == outcomes[0] for outcome in outcomes), f"copies and fills across the end of memory differ for {cpu}"
    source, calls = accesses()
    want = None
    for name, backend, options in [("c", "c", [])] + [(f"{cpu}-{kind}", "x64", ["--target-cpu", cpu, *flags])
                                                      for cpu in targets for kind, flags in (("checks", []), ("large-checks", []), ("large-guards", ["--guard-pages"]))]:
        api, context = open_library(args.aot, directory, f"access-{name}", large(source) if "large" in name else source, backend, options)
        assert call_export(api, context, b"grow", 1) == (0, 1)
        results = [(call_export(api, context, name, value), call_export(api, context, b"state", 0) if k % 16 == 0 else 0) for k, (name, value) in enumerate(calls)]
        api.wtime_aot_drop(context)
        want = want or results
        for call, got, expected in zip(calls, results, want):
            assert got == expected, f"access {call} for {name}: {got} instead of {expected}"
    for n, source in enumerate(shapes()):
        want = None
        for name, backend, options in [("c", "c", ["--c-opt", "O0"])] + [(cpu, "x64", ["--guard-pages", "--target-cpu", cpu]) for cpu in targets] + [("checks", "x64", []), ("large", "x64", [])]:
            api, context = open_library(args.aot, directory, f"shape{n}-{name}", large(source) if name == "large" else source, backend, options)
            results = [call_export(api, context, b"f", value) for value in (0, 1, 3, 6, 65000)]
            api.wtime_aot_drop(context)
            want = want or results
            assert results == want, f"shape {n} for {name}: {results} instead of {want}"
    print(f"{args.libraries} random libraries match the C backend in {checked} calls, {traps} of them traps, on {', '.join(targets)} and with counts")


def check_programs(args, directory):
    """Programs that keep their memory checks: what they print until they trap, and how they end."""
    wat, wasm = directory / "p.wat", directory / "p.wasm"
    lines = traps = 0
    for seed in range(args.first, args.first + args.programs):
        rng = random.Random(seed)
        wat.write_text(checked(rng, args.functions, seed % 3 != 0))
        subprocess.run(["wat2wasm", "--enable-memory64", wat, "-o", wasm], check=True)
        if seed % 2:  # modules of 8 KiB and more are compiled in parallel, those above 256 KiB with fewer optimizations
            size = 65540 if seed % 4 == 1 else 262148
            wasm.write_bytes(wasm.read_bytes() + bytes([0, size & 127 | 128, size >> 7 & 127 | 128, size >> 14, 3]) + b"pad" + bytes(size - 4))
        programs = []
        for name, options in [("small", ["--opt-size"]), ("usual", []), ("one", ["--jobs", "1", "--target-cpu", "x86-64-v2"]), ("whole", ["--whole-program"])]:
            programs.append(directory / f"p-{name}")
            subprocess.run([args.aot, wasm, "--backend", "x64", *options, "-o", programs[-1]], check=True)
        first = 0
        while first < 3 * args.functions:
            results = [subprocess.run([program] + ["x"] * first, capture_output=True, timeout=60) for program in programs]
            outcomes = [(result.returncode, result.stdout, result.stderr) for result in results]
            for program, outcome in zip(programs, outcomes):
                if outcome != outcomes[0]:
                    if args.keep:
                        args.keep.write_bytes(wat.read_bytes())
                    raise SystemExit(f"program {seed}: {program.name} from call {first} ends with {outcome[0]} {outcome[2]} after {outcome[1][-60:]}, "
                                     f"instead of {outcomes[0][0]} {outcomes[0][2]} after {outcomes[0][1][-60:]}\n"
                                     f"{replay_hint(args, 'program', seed)}")
            code, output, _ = outcomes[0]
            printed = output.split()
            lines += len(printed)
            if code == 0:
                break
            traps += 1
            first = int(printed[-1 if len(printed) % 3 == 1 else -3]) + 1  # after the call that trapped
    assert traps or args.programs < 5, "no program trapped"
    print(f"{args.programs} random programs with memory checks print the same {lines} lines and trap {traps} times like their --opt-size builds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=str(ROOT / "build/wtime-aot"))
    parser.add_argument("--first", type=int, default=1, help="starting seed, or the exact seed with --replay")
    parser.add_argument("--replay", choices=("library", "program", "module"),
                        help="run only the chosen seed and family, including its reference builds")
    parser.add_argument("--seeds", type=int)
    parser.add_argument("--libraries", type=int)
    parser.add_argument("--programs", type=int, help="how many programs that keep their memory checks")
    parser.add_argument("--functions", type=int, default=12)
    parser.add_argument("--keep", type=Path, help="write the first differing module here")
    args = parser.parse_args()
    if args.replay:
        if any(n is not None for n in (args.libraries, args.programs, args.seeds)):
            parser.error("--replay cannot be combined with --libraries, --programs or --seeds")
        args.libraries = args.programs = args.seeds = 1
    else:
        args.libraries = 30 if args.libraries is None else args.libraries
        args.programs = 30 if args.programs is None else args.programs
        args.seeds = 40 if args.seeds is None else args.seeds
    with tempfile.TemporaryDirectory() as directory:
        directory = Path(directory)
        if args.replay in (None, "library"):
            check_libraries(args, directory)
        if args.replay in (None, "program"):
            check_programs(args, directory)
        if args.replay not in (None, "module"):
            return
        wat, wasm, program, counts = directory / "m.wat", directory / "m.wasm", directory / "m", directory / "m.counts"
        lines = 0
        for seed in range(args.first, args.first + args.seeds):
            rng = random.Random(seed)
            text = module(rng, args.functions)
            wat.write_text(distant(rng, text) if seed % 3 == 0 else text)
            subprocess.run(["wat2wasm", "--enable-memory64", wat, "-o", wasm], check=True)
            outputs = []  # small code skips most other optimizations and is the reference
            # The run that counts blocks comes before the build that uses its counts.
            variants = (["--opt-size"], ["--optimize"], ["--optimize", "--target-cpu", "x86-64-v2"],
                        ["--optimize", "--count-blocks", counts], ["--optimize", "--block-counts", counts])
            for options in variants:
                subprocess.run([args.aot, wasm, "--backend", "x64", "--whole-program",
                                "--unsafe-no-memory-checks", *options, "-o", program], check=True)
                result = subprocess.run([program], capture_output=True, timeout=60)
                outputs.append((result.returncode, result.stdout, result.stderr))
            assert any(counts.read_bytes()[4096:]), "no block was counted"
            if any(output != outputs[0] for output in outputs):
                if args.keep:
                    args.keep.write_bytes(wat.read_bytes())
                at = next(i for i, output in enumerate(outputs) if output != outputs[0])
                fields = ("exit status", "stdout", "stderr")
                diff = ", ".join(key for key, a, b in zip(fields, outputs[at], outputs[0]) if a != b)
                flags = " ".join(str(flag) for flag in variants[at] if flag != counts)
                raise SystemExit(f"seed {seed}: {flags} differs from --opt-size in {diff}\n"
                                 f"{replay_hint(args, 'module', seed)}")
            lines += outputs[0][1].count(b"\n")
        print(f"{args.seeds} random modules give the same {lines} lines with and without --optimize and counts")


if __name__ == "__main__":
    main()

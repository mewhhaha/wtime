#!/usr/bin/env python3
"""Compare calls through tables that change while an x64 library runs with a model: instructions, segments and the host change them."""
import argparse
import ctypes
import itertools
from pathlib import Path
import random
import tempfile

from aot_library import call_export, compile_numeric

BOUNDS, BAD_CALL = 3, 4  # traps
SMALLEST, LARGEST = 12, 40  # places in the table
MASK = (1 << 64) - 1
# Type t0 is also the type of an imported function, the others are not. More than six functions have type t2.
TYPES = ["(param i64) (result i64)", "(param i64 i32) (result i64)", "(param i64) (result i64 i64)"]
# The name, type and number of each function, and where the module names it.
# Only the host puts the exported ones in the table.
FUNCTIONS = [
    ("exported", 1, 100, "export"), ("segment", 1, 200, "active"), ("passive", 1, 300, "passive"), ("declared", 1, 400, "declare"),
    ("global", 1, 500, "global"), ("initial", 1, 600, "first"), ("own", 0, 700, "export"), ("other", 0, 800, "active"),
    # These two share their code. Only the second one is in a segment.
    ("twin", 1, 900, "export"), ("twin2", 1, 900, "active"),
    *((f"many{n}", 2, 1000 + 100 * n, ("export", "active", "passive", "declare")[n % 4]) for n in range(9)),
]
IMPORTS = 2
PLACES = {name: IMPORTS + n for n, (name, *_) in enumerate(FUNCTIONS)}
KNOWN = [0] + [PLACES[name] for name, _, _, where in FUNCTIONS if where == "export"]
# The ways in which the host can give a reference. Each one has modules of its own, as one is enough for the compiler to expect them.
WAYS = {
    "take": '(func (export "take") (param funcref) (table.set $t (i32.const 1) (local.get 0)))',
    "take_global": """(global $given (export "given") (mut funcref) (ref.null func))
      (func (export "take_global") (table.set $t (i32.const 1) (global.get $given)))""",
    "take_import": '(func (export "take_import") (param i64) (table.set $t (i32.const 1) (call $give (local.get 0))))',
}
HOST = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint64, ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint64))


asked = 0


@HOST
def host(data, active, number, token, argument, result):
    global asked
    # Import 0 is a function that a table can hold, and import 1 gives a reference to the module.
    result[0] = (argument + 50) & MASK if number == 0 else argument
    # A loop whose counter is lost must not run forever.
    asked += 1
    return int(asked > 10)


def named(where):
    return [name for name, _, _, at in FUNCTIONS if at == where]


def module(first, way, large):
    """The Wasm text. `first` tells whether the table that changes is table 0, and `way` how the host gives references, if it does.
    A `large` module is compiled in pieces, which excludes passive segments."""
    part = lambda k: f"(i32.wrap_i64 (i64.and (i64.shr_u (local.get $x) (i64.const {8 * k})) (i64.const 255)))"
    code = {0: "", 1: "(i64.extend_i32_u (local.get 1)) i64.add", 2: "(local.get 0)"}
    functions = "\n".join(
        f"""(func ${name} {f'(export "{name}")' if where == 'export' else ''} (type $t{t}) (local $h i64)
          (local.set $h (i64.add (local.get 0) (i64.const {number}))) (i64.store (i32.const 8) (i64.const {number})) (local.get $h) {code[t]})"""
        for name, t, number, where in FUNCTIONS)
    tables = [f"(table $t {SMALLEST} {LARGEST} funcref)", "(table 1 funcref)"]
    call = {
        0: "(local.get $x) (local.get $i) (call_indirect $t (type $t0))",
        1: "(local.get $x) (i32.const 7) (local.get $i) (call_indirect $t (type $t1))",
        2: "(local.get $x) (local.get $i) (call_indirect $t (type $t2)) i64.xor",
    }
    # Memory is read again after each call, and the place goes up by one, so a loop can end with a trap.
    calls = "\n".join(
        f"""(func (export "call{t}") (param $x i64) (result i64) (local $i i32) (local $n i32) (local $h i64)
          (local.set $i {part(0)}) (local.set $n {part(1)}) (i64.store (i32.const 8) (i64.const 0))
          (loop $again
            (local.set $h (i64.add (local.get $h) (i64.load (i32.const 8))))
            {code} (local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)))) (local.set $h (i64.add (local.get $h) (i64.load (i32.const 8))))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $again (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
          (local.get $h))""" for t, code in call.items())
    refs = lambda names: " ".join(f"(ref.func ${name})" for name in names)
    sets = "\n".join(f'(func (export "set_{name}") (param $x i64) (table.set $t {part(0)} (ref.func ${name})))' for name in named("declare") + named("active"))
    add = " ".join(f"(i64.store (i32.const 64) (i64.add (i64.load (i32.const 64)) (i64.const {k * 77777})))" for k in range(300))
    more = " ".join(f'(func (export "more{n}") {add} (i64.store (i32.const 72) (i64.const {n})))' for n in range(20)) if large else ""
    return f"""(module {' '.join(f'(type $t{n} (func {t}))' for n, t in enumerate(TYPES))}
      (import "env" "known" (func $known (type $t0))) (import "host" "give" (func $give (param i64) (result {'funcref' if way == 'take_import' else 'i64'})))
      (memory (export "memory") 1 1) {' '.join(tables if first else reversed(tables))}
      (global $global (mut funcref) (ref.func $global)) 
      (elem (table $t) (i32.const 0) funcref {refs(["initial"] * SMALLEST)})
      (elem (table $t) (i32.const 2) funcref {refs(named("active"))} (ref.null func))
      (elem $rest {'declare' if large else ''} funcref (ref.null func) {refs(named("passive"))}) (elem declare func {' '.join('$' + name for name in named("declare"))})
      {functions} {calls} {sets}
      (func (export "global") (param $x i64) (table.set $t {part(0)} (global.get $global)))
      (func (export "swap") (param $x i64) (local $r funcref) (local.set $r (table.get $t {part(0)}))
        (table.set $t {part(0)} (table.get $t {part(1)})) (table.set $t {part(1)} (local.get $r)))
      (func (export "clear") (param $x i64) (table.fill $t {part(0)} (ref.null func) {part(1)}))
      (func (export "fill") (param $x i64) (table.fill $t {part(0)} (ref.func $twin2) {part(1)}))
      (func (export "copy") (param $x i64) (table.copy $t $t {part(0)} {part(1)} {part(2)}))
      (func (export "init") (param $x i64) (table.init $t $rest {part(0)} {part(1)} {part(2)}))
      (func (export "grow") (param $x i64) (result i64) (i64.extend_i32_s (table.grow $t (ref.func $segment) {part(0)})))
      {WAYS.get(way, "")} {more}
      (func (export "hand") (param i64) (result funcref) (table.get $t (i32.wrap_i64 (local.get 0)))))"""


class Model:
    """The table, with the number of a function in each place and -1 for null, as references are one more in libraries."""

    def __init__(self, large):
        self.table = [PLACES["initial"]] * SMALLEST
        start = [PLACES[name] for name in named("active")] + [-1]
        self.table[2:2 + len(start)] = start
        # A segment that only declares functions is empty when the module runs.
        self.rest = [] if large else [-1] + [PLACES[name] for name in named("passive")]

    def function(self, place, t):
        """What a call returns and stores, or a trap."""
        if place >= len(self.table):
            return BOUNDS
        f = self.table[place]
        if f == 0:
            return ("known",) if t == 0 else BAD_CALL
        if f < IMPORTS or FUNCTIONS[f - IMPORTS][1] != t:
            return BAD_CALL
        return FUNCTIONS[f - IMPORTS][2]

    def call(self, t, x):
        place, count, h, memory = x & 255, x >> 8 & 255, 0, 0
        for _ in range(count):
            found = self.function(place, t)
            if found in (BOUNDS, BAD_CALL):
                return 1, found
            h += memory
            if found == ("known",):
                value = x + 50
            else:
                memory = found
                value = x + found + (7 if t == 1 else 0)
                if t == 2:
                    value = (x + found & MASK) ^ x
            h = (h * 31 + value + memory) & MASK
            place += 1
        return 0, h

    def change(self, name, x):
        a, b, c = x & 255, x >> 8 & 255, x >> 16 & 255
        table, size = self.table, len(self.table)
        if name.startswith("set_") or name == "global":
            if a >= size:
                return 1, BOUNDS
            table[a] = PLACES[name.removeprefix("set_")]
        elif name == "swap":
            if max(a, b) >= size:
                return 1, BOUNDS
            table[a], table[b] = table[b], table[a]
        elif name in ("clear", "fill"):
            if a + b > size:
                return 1, BOUNDS
            table[a:a + b] = [PLACES["twin2"] if name == "fill" else -1] * b
        elif name == "copy":
            if max(a, b) + c > size:
                return 1, BOUNDS
            table[a:a + c] = table[b:b + c]
        elif name == "init":
            if a + c > size or b + c > len(self.rest):
                return 1, BOUNDS
            table[a:a + c] = self.rest[b:b + c]
        elif name == "grow":
            if size + a > LARGEST:
                return 0, MASK
            table += [PLACES["segment"]] * a
            return 0, size
        return 0, 0


def check(api, seed, steps, way, large):
    """Runs random changes and calls. Returns how many calls worked and how many trapped."""
    rng, model, counts = random.Random(seed), Model(large), [0, 0]
    trap = ctypes.c_uint8()
    ctx = api.wtime_aot_new(None, host, 0, ctypes.byref(trap))
    assert ctx, trap.value
    changes = [f"set_{name}" for name in named("declare") + named("active")] + ["global", "swap", "clear", "fill", "copy", "init", "init", "grow"]

    def expect(name, x, wanted):
        global asked
        asked = 0
        got = call_export(api, ctx, name.encode(), x)
        if got != wanted:
            raise SystemExit(f"seed {seed}: {name}({x:#x}) gives {got} instead of {wanted}, table {model.table}")

    def give(reference):
        if way == "take_global":
            assert api.wtime_aot_set_global(ctx, b"given", 5, reference) == 0
        expect(way, reference, (0, 0))

    for _ in range(steps):
        kind = rng.random()
        place = rng.randrange(len(model.table) + 2)
        if kind < 0.6:
            t = rng.randrange(3)
            # Start where a function has the type most of the time, or nearly all calls would trap.
            fits = [p for p in range(len(model.table)) if model.function(p, t) not in (BOUNDS, BAD_CALL)]
            if fits and rng.random() < 0.8:
                place = rng.choice(fits)
            x = place | rng.choice((1, 1, 2, 3)) << 8 | rng.randrange(1 << 20) << 16
            wanted = model.call(t, x)
            counts[wanted[0]] += 1
            expect(f"call{t}", x, wanted)
        elif kind < 0.8 or not way:
            name = rng.choice(changes)
            x = place | (rng.randrange(6) if name in ("clear", "fill", "init") else rng.randrange(len(model.table) + 1)) << 8 | rng.randrange(5) << 16
            if name == "grow":
                x = rng.randrange(6)
            expect(name, x, model.change(name, x))
        else:
            # The host gives a function that it knows, or a reference that it got before.
            p = rng.randrange(len(model.table))
            expect("hand", p, (0, model.table[p] + 1))
            reference = rng.choice([1, *(f + 1 for f in KNOWN), model.table[p] + 1])
            give(reference)
            model.table[1] = reference - 1
            for t in range(3):
                x = 1 | 1 << 8
                expect(f"call{t}", x, model.call(t, x))
    # No function has these references, so a call may only trap.
    for reference in (1000, 1 << 31, (1 << 32) + KNOWN[1] + 1, MASK) if way else ():
        give(reference)
        for t in range(3):
            expect(f"call{t}", 1 | 1 << 8, (1, BAD_CALL))
    api.wtime_aot_drop(ctx)
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=Path("build/wtime-aot"), type=Path)
    parser.add_argument("--rounds", default=8, type=int)
    args = parser.parse_args()
    worked = trapped = 0
    with tempfile.TemporaryDirectory() as folder:
        for n, flags in enumerate((["--guard-pages"], ["--guard-pages", "--target-cpu", "x86-64-v2"], [], ["--spectre-mitigations"], ["--baseline"])):
            for first, way, large in itertools.product((True, False), (None, *WAYS), (False, True)):
                name = f"{' '.join(flags) or 'no options'}, table {0 if first else 1}, {way or 'no references of the host'}{', large' if large else ''}"
                # A wrong jump can end the process, so say first what runs.
                print(name, flush=True)
                try:
                    api = compile_numeric(args.aot, Path(folder), f"changes-{n}-{first}-{way}-{large}", module(first, way, large), "x64", flags, features=())
                    api.wtime_aot_set_global.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_uint64]
                    for seed in range(args.rounds):
                        a, b = check(api, seed, 300, way, large)
                        worked, trapped = worked + a, trapped + b
                except SystemExit as error:
                    raise SystemExit(f"{name}: {error}") from None
    assert min(worked, trapped) > 1000, (worked, trapped)
    print(f"{worked} calls through tables that change match the model, and {trapped} trap as they should")


if __name__ == "__main__":
    main()

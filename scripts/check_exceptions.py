#!/usr/bin/env python3
"""Keep, rethrow and drop many exceptions in random order, natively and in a Store."""
import argparse
import ctypes
import os
import random
import shutil
import subprocess
import tempfile
from pathlib import Path

from aot_library import call_export, load

ROOT = Path(__file__).resolve().parents[1]
MASK = (1 << 64) - 1
SLOTS = 8
# More than fit into the 4 MiB for the exceptions of a module without exnref.
MANY = 300_000
WIDE = 40

# Four sizes of records. $nest keeps another exception alive through its payload.
COMMON = f"""
  (tag $none) (tag $int (param i32)) (tag $vector (param i64 v128 f64)) (tag $wide (param{' i64' * WIDE}))
  (global $sum (mut i64) (i64.const 0))
  (func $raise (param $kind i32) (param $seed i64)
    (block $d (block $c (block $b (block $a (br_table $a $b $c $d (local.get $kind)))
      (throw $none)) (throw $int (i32.wrap_i64 (local.get $seed))))
      (throw $vector (i64.add (local.get $seed) (i64.const 1)) (i64x2.splat (local.get $seed)) (f64.convert_i64_u (local.get $seed))))
    {' '.join(f'(i64.add (local.get $seed) (i64.const {k}))' for k in range(WIDE))} (throw $wide))
  (func $ints (param i32) (result i64) (i64.extend_i32_u (local.get 0)))
  (func $vectors (param i64 v128 f64) (result i64)
    (i64.add (i64.add (local.get 0) (i64x2.extract_lane 1 (local.get 1))) (i64.trunc_sat_f64_u (local.get 2))))
  (func $wides (param{' i64' * WIDE}) (result i64)
    (local.get 0) {' '.join(f'(i64.add (local.get {k}))' for k in range(1, WIDE))})
"""
def handlers(body, nested):
    """A function body that returns what its payload adds up to, for any tag."""
    wide = " i64" * WIDE
    inner = f"(try_table (catch $none $n) (catch $int $i) (catch $vector $v) (catch $wide $w) {'(catch $nest $x)' if nested else ''} {body}) (unreachable)"
    if nested:
        inner = f"(block $x (result exnref i64) {inner}) (local.set $seed) (local.set $e) (return (i64.add (local.get $seed) (call $read_ref (local.get $e))))"
    return (f"(block $n (block $i (result i32) (block $v (result i64 v128 f64) (block $w (result{wide}) {inner}) "
            "(return (call $wides))) (return (call $vectors))) (return (call $ints))) (i64.const 77)")


PLAIN = COMMON + f"""
  (func $catch (param $kind i32) (param $seed i64) (result i64) {handlers('(call $raise (local.get $kind) (local.get $seed))', False)})
  (func $drop (param $kind i32) (param $seed i64)
    (block $h (try_table (catch_all $h) (call $raise (local.get $kind) (local.get $seed)))))
  (func $churn (param $n i32) (result i64) (local $sum i64)
    (loop $again
      (local.set $sum (i64.add (i64.mul (local.get $sum) (i64.const 31))
        (call $catch (i32.and (local.get $n) (i32.const 3)) (i64.extend_i32_u (local.get $n)))))
      (call $drop (i32.and (i32.shr_u (local.get $n) (i32.const 2)) (i32.const 3)) (i64.const 5))
      (br_if $again (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
    (local.get $sum))
"""
KEPT = f"""
  (tag $nest (param exnref i64))
  (table $kept {SLOTS} exnref)
  (func $keep (param $kind i32) (param $seed i64) (param $slot i32)
    (table.set $kept (local.get $slot)
      (block $h (result exnref)
        (try_table (catch_all_ref $h) (call $raise (local.get $kind) (local.get $seed))) (unreachable))))
  (func $wrap (param $from i32) (param $seed i64) (param $slot i32)
    (table.set $kept (local.get $slot)
      (block $h (result exnref)
        (try_table (catch_all_ref $h) (throw $nest (table.get $kept (local.get $from)) (local.get $seed))) (unreachable))))
  (func $again (param $from i32) (param $slot i32)
    (table.set $kept (local.get $slot)
      (block $h (result exnref)
        (try_table (catch_all_ref $h) (throw_ref (table.get $kept (local.get $from)))) (unreachable))))
  (func $read_ref (param $e exnref) (result i64) (local $seed i64) {{read}})
  (func $read (param $slot i32) (result i64) (call $read_ref (table.get $kept (local.get $slot))))
  (func $clean (param $kind i32) (param $seed i64) (result i64) (local $e exnref)
    {{clean}})
"""


def payload(kind, seed):
    if kind == 0:
        return 77
    if kind == 1:
        return seed & 0xFFFFFFFF
    if kind == 2:
        return (3 * seed + 1) & MASK
    return (WIDE * seed + WIDE * (WIDE - 1) // 2) & MASK


def churn(n):
    total = 0
    while n:
        total = (total * 31 + payload(n & 3, n)) & MASK
        n -= 1
    return total


def module(rng, keep, library=False):
    """The functions, and calls with the results they must give."""
    text, calls = PLAIN, []
    values = [None] * SLOTS
    calls.append((f"(call $churn (i32.const {MANY}))", churn(MANY)))
    if keep:
        text += KEPT.replace("{read}", handlers("(throw_ref (local.get $e))", True)).replace(
            "{clean}", handlers("""(block $h (result exnref)
      (try_table (catch_all_ref $h) (call $raise (local.get $kind) (local.get $seed))) (unreachable))
      (local.set $e) (throw_ref (local.get $e))""", False))
        for _ in range(150):
            op, slot, seed = rng.randrange(8), rng.randrange(SLOTS), rng.randrange(1 << 40)
            kind, full = rng.randrange(4), [i for i, v in enumerate(values) if v is not None]
            if op < 2 or not full:
                calls.append((f"(call $keep (i32.const {kind}) (i64.const {seed}) (i32.const {slot}))", None))
                values[slot] = payload(kind, seed)
            elif op < 4:
                source = rng.choice(full)
                calls.append((f"(call $read (i32.const {source}))", values[source]))
            elif op == 4:
                source = rng.choice(full)
                calls.append((f"(call $wrap (i32.const {source}) (i64.const {seed}) (i32.const {slot}))", None))
                values[slot] = (values[source] + seed) & MASK
            elif op == 5:
                source = rng.choice(full)
                calls.append((f"(call $again (i32.const {source}) (i32.const {slot}))", None))
                values[slot] = values[source]
            elif op == 6:
                calls.append((f"(call $clean (i32.const {kind}) (i64.const {seed}))", payload(kind, seed)))
            else:
                n = rng.randrange(1, 40)
                calls.append((f"(call $churn (i32.const {n}))", churn(n)))
        for slot, value in enumerate(values):
            if value is not None:
                calls.append((f"(call $read (i32.const {slot}))", value))
    # The first wrong result gives its number.
    steps = "\n".join(call if want is None else f"(if (i64.ne {call} (i64.const {want})) (then (return (i32.const {100 + i}))))"
                      for i, (call, want) in enumerate(calls))
    text += f"(func $run (result i32) {steps} (i32.const 42))"
    if library:
        return f'(module {text} (func (export "run") (param i32) (result i32) (call $run)))'
    return f"""(module (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32))) {text}
  (func (export "_start") (call $exit (call $run))))"""


def run(command):
    """The exit code and the peak memory in MiB."""
    pid = os.posix_spawn(command[0], command, os.environ)
    _, status, usage = os.wait4(pid, 0)
    return os.waitstatus_to_exitcode(status), usage.ru_maxrss >> 10


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, default=ROOT / "build/wtime-aot")
    parser.add_argument("--encoder", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-wasi-run")
    parser.add_argument("--seeds", type=int, default=6)
    parser.add_argument("--first", type=int, default=1)
    args = parser.parse_args()
    qemu = shutil.which("qemu-aarch64")
    builds = [(name, ["--backend", "x64", *flags], []) for name, flags in
              (("x64", []), ("size", ["--opt-size"]), ("baseline", ["--baseline"]), ("guards", ["--guard-pages"]))]
    if qemu:
        builds.append(("aarch64", ["--backend", "aarch64"], [qemu]))
    with tempfile.TemporaryDirectory(prefix="wtime-exceptions-") as temporary:
        root = Path(temporary)
        for seed in range(args.first, args.first + args.seeds):
            # The first module has no exnref.
            keep = seed != args.first
            wat, wasm, out = root / "m.wat", root / "m.wasm", root / "m"
            wat.write_text(module(random.Random(seed), keep))
            subprocess.run([args.encoder, "encode", wat, "-o", wasm], check=True)
            for name, flags, emulator in builds:
                subprocess.run([args.aot, wasm, *flags, "-o", out], check=True)
                code, _ = run([*emulator, str(out)])
                assert code == 42, (seed, name, code)
            # Without reuse the records alone take 70 MiB.
            code, memory = run([str(args.runner), str(wasm)])
            assert code == 42 and memory < 40, (seed, "Store", code, memory)
            wat.write_text(module(random.Random(seed), keep, True))
            subprocess.run([args.encoder, "encode", wat, "-o", wasm], check=True)
            for flags in ([], ["--guard-pages"]):
                # An instance keeps its exceptions between two calls.
                library = root / f"{seed}-{len(flags)}.so"
                subprocess.run([args.aot, wasm, "--backend", "x64", "--cdylib", *flags, "-o", library], check=True)
                api = load(library)
                trap = ctypes.c_uint8()
                context = api.wtime_aot_new(None, None, 0, ctypes.byref(trap))
                assert context, (seed, trap.value)
                for _ in range(2):
                    assert call_export(api, context, b"run", 0) == (0, 42), (seed, flags)
                api.wtime_aot_drop(context)
    print(f"{args.seeds} modules with {2 * MANY} exceptions each gave the same results in {len(builds)} programs, 2 libraries and a Store")


if __name__ == "__main__":
    main()

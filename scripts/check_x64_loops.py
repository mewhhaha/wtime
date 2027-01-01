#!/usr/bin/env python3
"""Check x64 library calls, numeric loops, scalar tails and trap side effects."""

import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from check_x64_sparse import DRIVER_C, run_driver, sec


def disassemble(library, *options):
    """Leave out objdump's first lines: they name the temporary directory,
    whose random name can contain the letters that a check looks for."""
    listing = subprocess.check_output(["objdump", "-d", *options, library], text=True)
    return listing[listing.index("Disassembly of section"):]


def variant(template, src, dst, start, divisor):
    # Also expose the final loop locals, and force wrapping in the reduction.
    wat = template.replace('(export "prepare")', '$prepare (export "prepare")')
    wat = wat.replace('(local.set $i (i32.const 0))', f'(local.set $i (i32.const {start}))')
    wat = wat.replace('(block $filter_done', '''(call $prepare (i32.const 65536))
    (local.set $sum (i32.const -123))
    (block $filter_done''')
    prepare, run = wat.split('(func (export "run")')
    wat = run.replace('(i32.load8_u (local.get', f'(i32.load8_u offset={src} (local.get')
    wat = wat.replace('(i32.const 3)))', f'(i32.const {divisor})))')
    wat = wat.replace('(i32.add (local.get $i) (i32.const 4096))', '(local.get $i)')
    wat = wat.replace('(i32.store8 (local.get $i) (local.get $pixel))',
                      f'(i32.store8 offset={dst} (local.get $i) (local.get $pixel))')
    wat = wat.replace('(i32.load8_u (local.get $i))', f'(i32.load8_u offset={dst} (local.get $i))')
    return prepare + '(func (export "run")' + wat.replace('(local.get $sum)))', '''(i32.xor (local.get $sum)
      (i32.add (local.get $pixel) (i32.add (local.get $left)
        (i32.mul (local.get $right) (i32.const 37)))))))''')


def heap_variant(template, order, base, extra=""):
    # Call just the repair operation, even on arrays with no heap invariant.
    # A small key space makes ties at either child common.
    wat = template.split('  (func (export "run")')[0]
    wat = wat.replace('(export "prepare")', '$prepare (export "prepare")')
    wat = wat.replace('offset=32768', f'offset={base}')
    wat = wat.replace('i32.lt_s', 'i32.' + order)
    wat = wat.replace('(br $sift))))', '(br $sift)))' + extra + ')')
    wat = wat.replace('(local.get $x))\n        (local.set $i',
                      '(i32.and (local.get $x) (i32.const 0x80000003)))\n        (local.set $i')
    return wat + """
      (func (export "repair") (param $packed i32)
        (call $prepare (i32.const 16384))
        (call $sift_down (i32.shr_u (local.get $packed) (i32.const 16))
                         (i32.and (local.get $packed) (i32.const 65535))))
      (func (export "wrap") (param $root i32)
        (call $prepare (i32.const 16384))
        (call $sift_down (local.get $root) (i32.const 32))))
    """


def older_module(wat):
    # Large libraries use the optimizing generator, except with several
    # memories. An unused one shows the code of the older generator.
    older = wat.with_name("older-" + wat.name)
    older.write_text(wat.read_text().rstrip()[:-1] + "(memory 0))")
    wasm = older.with_suffix(".wasm")
    subprocess.run(["wat2wasm", "--enable-all", older, "-o", wasm], check=True)
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    return wasm


def check_heap(args, root, driver):
    template = (Path('tests/fixtures/aot') / 'heapsort_i32.wat').read_text()
    commands = ''.join(f'repair {start << 16 | n:x}\n'
                       for n in [*range(66), 127, 128, 129, 511, 4095, 8192, 16384, 16385]
                       for start in sorted({0, 1, n // 4, n // 2, n, n + 1}))
    commands += 'wrap 80000000\nwrap ffffffff\nwrap 40000001\n'
    cases = [('lt_s', 0, ''), ('lt_u', 12, ''), ('gt_s', 129, ''), ('gt_u', 32768, ''),
             ('lt_s', 65512, ''), ('lt_s', 0, '(i32.store (i32.const 0) (local.get $v_child))')]
    for order, base, extra in cases:
        wat = root / 'heap.wat'
        wasm = root / 'heap.wasm'
        wat.write_text(heap_variant(template, order, base, extra))
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        for name, tool, flags in [('previous', args.bootstrap, []), ('baseline', args.compiler, ['--baseline']),
                                  ('goose', args.compiler, [])]:
            library = root / (name + ".so")
            subprocess.run([tool, wasm, "--backend", "x64", "--cdylib", *flags, "-o", library], check=True)
            if name == 'goose':
                asm = disassemble(library)
                assert ("0x4(%rbx,%rcx,8)" in asm) == (not extra), (order, base, extra)
            lines = run_driver(driver, library, commands)
            assert len(lines) == commands.count("\n")
            if name == 'previous':
                expected = lines
            else:
                for left, right in zip(expected, lines):
                    assert left == right, (name, order, base, left, right)
    print(f"Matched {len(lines)*len(cases)} heap repairs, traps and memory hashes per mode")


def check_parallel(args, root, driver):
    # Cross several worker boundaries and return through an indirect call.
    # A custom section controls input size without depending on huge functions.
    chain = "".join(
        ("(func $wrong)" if i == 23 else "")
        + f"(func $f{i} (type $t) (param i32) (result i32) "
        f"(i32.add (call $f{i-1} (local.get 0)) (i32.const {i})))"
        for i in range(1, 45)
    )
    text = """(module
      (type $t (func (param i32) (result i32)))
      (memory (export "memory") 1 2)
      (table 6 funcref)
      (elem (i32.const 0) $f44 $f0 $wrong $before $after)
      (func $before)
      (global $seed (mut i32) (i32.const 47))
      (global $v v128 (v128.const i32x4 123 67 31 5))
      (func $f0 (type $t) (param i32) (result i32)
        (drop (select (global.get $v) (v128.const i32x4 4 2 6 8) (local.get 0)))
        (i32.store (local.get 0) (global.get $seed))
        (global.set $seed (i32.add (global.get $seed) (i32.const 7)))
        (i32.add (i32.load (local.get 0)) (i32x4.extract_lane 1 (global.get $v))))
    """ + chain + """
      (func (export "pick") (type $t) (param i32) (result i32)
        (call_indirect (type $t) (i32.const 0) (local.get 0)))
      (func (export "invoke") (type $t) (param i32) (result i32)
        (call_indirect (type $t) (local.get 0) (i32.const 0)))
      (func $recur (export "recur") (type $t) (param i32) (result i32)
        (if (result i32) (local.get 0)
          (then (i32.add (call $recur (i32.sub (local.get 0) (i32.const 1))) (i32.const 1)))
          (else (i32.const 123))))
      (func (export "grow") (type $t) (param i32) (result i32)
        (memory.grow (local.get 0)))
      (func $after))
    """
    wasm = root / 'workers.wasm'
    wat = root / 'workers.wat'
    commands = "invoke 0\ninvoke fffc\ninvoke fffd\nrecur 100\nrecur 7fffffff\ninvoke 7\n"
    # Call a late and the first compatible function, a hole, mismatching
    # references below and above its range, then null and a valid target.
    commands += "".join(f"pick {i}\n" for i in (0, 1, 2, 3, 4, 5, 0))
    commands += "grow 1\ngrow 1\ngrow 0\ninvoke 10000\n"
    for valid in (True, False):
        wat.write_text(text if valid else text.replace('(i32.const 37)', '(f32.const 37)'))
        subprocess.run(["wat2wasm", wat, "--no-check", "-o", wasm], check=True)
        with wasm.open('ab') as stream:
            stream.write(sec(0, bytes(131072)))
        for jobs, flags in [(1, []), (2, []), (0, []), (2, ["--opt-size", "--guard-pages"])]:
            library = root / f"workers{jobs}.so"
            result = subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs), *flags,
                                     "-o", library], text=True, capture_output=True, timeout=30)
            if valid:
                assert result.returncode == 0, result.stderr
                rows = run_driver(driver, library, commands)
                assert len(rows) == 17 and "tr=2 " in rows[2] and "tr=8 " in rows[4], rows
                assert all("rc=0 " in rows[i] for i in (5, 6, 7, 12)), rows
                assert all("tr=4 " in rows[i] for i in (8, 9, 10, 11)), rows
                for row, pages in zip(rows[13:16], [1, 0xffffffff, 2], strict=True):
                    assert f"rc=0 tr=0 res={pages:08x}" in row, row
                assert "rc=0 tr=0" in rows[16], rows[16]
            else:
                assert result.returncode == 1 and 'operand type mismatch' in result.stderr, result.stderr
                rows = result.stderr
            if jobs == 1:
                expected = rows
            else:
                assert rows == expected, (jobs, rows, expected)
    print("Parallel library calls, vector globals, stack and memory traps, recovery and invalid input matched")


def check_export_calls(args, root, driver):
    # A mismatch at either end of a short name must leave arguments intact.
    names = ["a" * n for n in range(1, 28)] + ["aaaaaaab", "baaaaaaa", "a" * 21 + "ba", "b" + "a" * 23, "a" * 24 + "b"]
    exports = "".join(f'(func (export "{name}") (param i32) (result i32) '
                      f'(i32.add (local.get 0) (i32.const {i})))' for i, name in enumerate(names))
    wat, wasm, lib = root / "entry.wat", root / "entry.wasm", root / "entry.so"
    cases = [(name, 0x1234 + i) for i, name in enumerate(names)]
    commands = "".join(f"{name} 1234\n" for name in names) + "aaaabaaa 0\n"
    for mixed in (False, True):
        # The integer entrypoint calls a helper. Only the mixed variant
        # can observe the rounding mode and must preserve the MXCSR protocol.
        helper = '(i32.const 5)'
        if mixed:
            helper = '(i32.reinterpret_f32 (f32.add (f32.const 1) (f32.const 0x1p-24)))'
        wat.write_text(f'''(module (memory (export "memory") 1)
          {exports}
          (func (export "get") (result i32) (call $helper))
          (func $helper (result i32) {helper})
          (func (export "bad") unreachable))''')
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib", "-o", lib], check=True)
        asm = disassemble(lib)
        assert ("stmxcsr" in asm) == mixed and ("ldmxcsr" in asm) == mixed
        rows = run_driver(driver, lib, commands + "get 0\nbad 0\nget 0\n")
        for (name, value), row in zip(cases, rows[:-4], strict=True):
            assert f"rc=0 tr=0 res={value:08x}" in row, (name, row)
        assert "rc=3 " in rows[-4] and "rc=1 " in rows[-2], rows[-4:]
        expected = 0x3f800000 if mixed else 5
        for row in (rows[-3], rows[-1]):
            assert f"rc=0 tr=0 res={expected:08x}" in row, row
    print("Short export names, integer and floating-point entry paths and trap recovery matched")


FLOAT_MODE_C = r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <xmmintrin.h>

static unsigned host;

static int32_t callback(void *user, void *active, uint32_t index, uint64_t token, uint64_t arg, uint64_t *out) {
    // Flags the guest raised before the call don't show, and a mode that the
    // callback leaves behind doesn't reach the guest.
    *out = _mm_getcsr() == host;
    _mm_setcsr(0x5fff);
    return 0;
}

int main(int argc, char **argv) {
    void *so = dlopen(argv[1], RTLD_NOW);
    if (!so) { fprintf(stderr, "%s\n", dlerror()); return 2; }
    void *(*create)(void *, int32_t (*)(void *, void *, uint32_t, uint64_t, uint64_t, uint64_t *), uint64_t, uint8_t *) =
        dlsym(so, "wtime_aot_new");
    int32_t (*call)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *) = dlsym(so, "wtime_aot_call_export");
    // Clear flags, one of them, all, other rounding, subnormals off in either or both ways, and unmasked.
    const unsigned modes[] = {0x1f80, 0x1fa0, 0x1fbf, 0x5f80, 0x7fbf, 0x1fc0, 0x9fa0, 0x9fc0, 0x9fe0, 0x0000, 0x003f};
    const struct { const char *name; uint32_t want; int trap; } cases[] = {
        {"round", 0x3f800000, 0}, {"small", 0x00400000, 0}, {"tiny", 0x00c00000, 0}, {"zero", 0x7f800000, 0}, {"calm", 7, 0},
        {"bad", 0, 1}, {"round", 0x3f800000, 0}, {"back", 0x3f800001, 0}, {"round", 0x3f800000, 0},
    };
    for (size_t m = 0; m < sizeof modes / sizeof *modes; m++) {
        uint8_t trap = 0;
        host = modes[m];
        _mm_setcsr(host);
        void *guest = create(NULL, callback, 0, &trap);
        if (!guest || _mm_getcsr() != host) { fprintf(stderr, "opening changed %x\n", host); return 3; }
        for (size_t i = 0; i < sizeof cases / sizeof *cases; i++) {
            uint64_t out = 0;
            int rc = call(guest, (const uint8_t *)cases[i].name, strlen(cases[i].name), 0, &out, &trap);
            unsigned after = _mm_getcsr();
            _mm_setcsr(0x1f80);
            if (after != host || !rc != !cases[i].trap || (!rc && (uint32_t)out != cases[i].want)) {
                fprintf(stderr, "%s under %x: %x after, rc %d, %llx\n", cases[i].name, host, after, rc, (unsigned long long)out);
                return 4;
            }
            _mm_setcsr(host);
        }
    }
    return 0;
}
"""


def check_float_mode(args, root):
    # Whatever mode and flags the host has, the guest rounds to nearest and
    # keeps subnormals, and the host finds its own again.
    source, driver = root / "mode.c", root / "mode"
    source.write_text(FLOAT_MODE_C)
    subprocess.run(["cc", "-O1", source, "-o", driver, "-ldl"], check=True)
    add = "(i32.reinterpret_f32 (f32.add (f32.const 1) (local.get $x)))"
    wat, wasm = root / "mode.wat", root / "mode.wasm"
    wat.write_text(f"""(module (import "env" "host" (func $host (param i32) (result i32)))
      (memory (export "memory") 1) (data (i32.const 0) "\\00\\00\\80\\33\\00\\00\\80\\00\\00\\00\\00\\00\\00\\00\\40\\00")
      (func (export "round") (result i32) (local $x f32)
        (local.set $x (f32.load (i32.const 0))) {add})
      (func (export "small") (result i32)
        (i32.reinterpret_f32 (f32.mul (f32.load (i32.const 4)) (f32.const 0.5))))
      (func (export "tiny") (result i32)
        (i32.reinterpret_f32 (f32.mul (f32.load (i32.const 12)) (f32.const 3))))
      (func (export "zero") (result i32)
        (i32.reinterpret_f32 (f32.div (f32.const 1) (f32.load (i32.const 8)))))
      (func (export "calm") (result i32) (i32.const 7))
      (func (export "bad") (result i32) (local $x f32)
        (local.set $x (f32.load (i32.const 0))) (drop {add}) unreachable)
      (func (export "back") (result i32) (local $x f32) (local $sum i32)
        (local.set $x (f32.load (i32.const 0)))
        (local.set $sum {add})
        (local.set $sum (i32.add (local.get $sum) (call $host (i32.const 0))))
        (i32.add (local.get $sum) (i32.sub {add} (i32.const 0x3f800000)))))""")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    for flags in (["--backend", "x64"], ["--backend", "x64", "--guard-pages"], ["--backend", "c"]):
        built = subprocess.check_output([args.compiler, "build", wasm, "--cdylib", "--cache", root / "mode-cache", *flags],
                                        text=True).strip()
        subprocess.run([driver, built], check=True)
    print("Host floating-point modes and flags survive calls, traps and callbacks")


def check_packed_loop(args, root, driver):
    # Force a frame beyond the short displacement range. The counted-loop
    # shortcut and ordinary local.get must agree on the reordered slots.
    wat = root / "packed.wat"
    wasm = root / "packed.wasm"
    wat.write_text(f"""(module (memory (export "memory") 1)
      (func (export "counted") (param $seed i32) (result i32)
        (local $i i32) (local $sum i32) (local {"i32 " * 24})
        (local.set $sum (local.get $seed))
        (loop
          (local.set $sum (i32.add (local.get $sum) (local.get $i)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if 0 (i32.lt_u (local.get $i) (i32.const 100))))
        (local.get $sum)))""")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    for flags in ([], ["--opt-size"]):
        library = root / "packed.so"
        subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib", *flags, "-o", library], check=True)
        rows = run_driver(driver, library, "counted 2\ncounted ffffffff\n")
        for row, seed in zip(rows, [2, 0xffffffff], strict=True):
            expected = (seed + sum(range(100))) & 0xffffffff
            assert f"rc=0 tr=0 res={expected:08x}" in row, row


def check_post_scans(args, root, driver):
    # The single-byte loop tests after advancing. Clang -O2 also groups
    # four adjacent terms, with a different addition order for plain sums.
    widths = [*range(132), 255, 256, 257, 65532, 65535, 65536, 65537]
    commands = "".join(f"run {n:x}\n" for n in widths)
    cases = [
        ([0], [], True),
        ([0], [10], True),
        ([3, 2, 1, 0], [], True),
        ([0, 1, 2, 3], [10] * 4, True),
        ([0, 1, 1, 3], [], False),
        ([0, 1, 2, 3], [10, 10, 9, 10], False),
    ]
    for offsets, needles, eligible in cases:
        expr = "(local.get $sum)"
        for i, offset in enumerate(offsets):
            term = f"(i32.load8_u (i32.add (local.get $i) (i32.const {offset})))"
            if needles:
                term = f"(i32.eq {term} (i32.const {needles[i]}))"
            expr = f"(i32.add {expr} {term})"
        test = "(i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (local.get $n))"
        if len(offsets) == 4:
            test = "(i32.ne (local.get $n) (local.tee $i (i32.add (local.get $i) (i32.const 4))))"
        wat = root / "scan.wat"
        wasm = root / "scan.wasm"
        wat.write_text(f"""(module (memory (export "memory") 1)
          (func (export "run") (param $n i32) (result i32) (local $i i32) (local $sum i32)
            (memory.fill (i32.const 0) (i32.const 10) (i32.const 65536))
            (i32.store (i32.const 0) (i32.const 0x01020304))
            (local.set $sum (i32.const -17))
            (loop (local.set $sum {expr}) (br_if 0 {test}))
            (i32.xor (local.get $i) (local.get $sum))))""")
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        for cpu in ("generic", "native", "x86-64-v3", "x86-64-v4"):
            library = root / f"scan-{cpu}.so"
            subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib",
                            "--target-cpu", cpu, "-o", library], check=True)
            asm = disassemble(library)
            if cpu != "native":
                vector = eligible and cpu != "generic"
                assert ("vpsadbw" in asm) == vector, (cpu, offsets, needles)
                assert ("vpcmpeqb" in asm) == (vector and bool(needles)), (cpu, offsets, needles)
            if cpu == "generic":
                expected = run_driver(driver, library, commands)
                assert len(expected) == len(widths)
            elif cpu == "native":
                assert run_driver(driver, library, commands) == expected, (offsets, needles)
    print(f"Matched {len(widths)*len(cases)} post-tested scans, scalar tails and traps")


def check_loop_stride(args, root, driver):
    # Four live accumulators leave one register for the single-use stride.
    # A rare call forces all five values to survive across the call.
    wat = root / "stride.wat"
    wasm = root / "stride.wasm"
    wat.write_text("""
(module (memory 1)
  (func $mark (param i32)
    (memory.fill (local.get 0) (i32.const 255) (i32.const 4)))
  (func (export "run") (param $stride i32) (result i32)
    (local $i i32) (local $sum i32) (local $hash i32) (local $n i32)
    (loop $next
      (if (i32.eq (local.get $n) (i32.const 47))
        (then (call $mark (local.get $i))))
      (i32.store8 (local.get $i) (local.get $n))
      (local.set $hash (i32.xor (local.get $hash) (local.get $sum)))
      (local.set $sum (i32.add (local.get $sum) (local.get $i)))
      (local.set $i (i32.add (local.get $i) (local.get $stride)))
      (local.set $n (i32.add (local.get $n) (i32.const 1)))
      (br_if $next (i32.lt_u (local.get $i) (i32.const 65000))))
    (i32.add (local.get $sum) (local.get $hash))))
""")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    strides = (1, 3, 1379, 1383, 65536)
    commands = "".join(f"run {stride:x}\n" for stride in strides)
    for name, flags in [("baseline", ["--baseline"]), ("optimized", [])]:
        library = root / f"stride-{name}.so"
        subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib", "--target-cpu", "generic",
                        *flags, "-o", library], check=True)
        rows = run_driver(driver, library, commands)
        if name == "baseline":
            assert len(rows) == len(strides) and all("rc=0 tr=0" in row for row in rows), rows
            expected = rows
        else:
            assert rows == expected, (rows, expected)

    # Look between the cold-call guard and the loop bound. No local should
    # need reloading from the frame, regardless of which register holds it.
    asm = disassemble(library)
    loop = asm.split("$0x2f,", 1)[1].split("$0xfde8,", 1)
    assert len(loop) == 2 and "call" in loop[0] and "(%rbp)" not in loop[0], loop[0]
    print("Single-use stride stayed in a register across the x64 loop")


def check_scalar_calls(args, root, driver):
    # Call the same three-argument function through both internal and
    # table entries. Its second argument must survive the stack check.
    functions = ["""
      (type $tri (func (param f64 f64 f64) (result f64)))
      (memory (export "memory") 1)
      (table 1 funcref)
      (elem (i32.const 0) $mix)
      (func $mix (type $tri) (param f64 f64 f64) (result f64)
        (f64.div (f64.sub (local.get 0) (f64.mul (local.get 1) (local.get 2)))
                 (f64.add (local.get 2) (f64.const 0.125))))
      (func $div (param i32 i32) (result i32)
        (i32.div_s (local.get 0) (local.get 1)))
      (func (export "division") (param i32) (result i32)
        (i32.store (i32.const 4) (local.get 0))
        (call $div (i32.const -2147483648) (local.get 0)))
      (func $deep (export "deep") (param i32) (result i32)
        (if (result i32) (local.get 0)
          (then (call $deep (i32.sub (local.get 0) (i32.const 1))))
          (else (call $div (i32.const 99) (i32.const 3)))))
      (func (export "pair") (param i32) (result i32) (local $v f64)
        (local.set $v (f64.convert_i32_s (local.get 0)))
        (f64.store (i32.const 8)
          (call $mix (local.get $v) (f64.const 7.25) (f64.const -1.5)))
        (f64.store (i32.const 16)
          (call_indirect (type $tri) (local.get $v) (f64.const 7.25) (f64.const -1.5) (i32.const 0)))
        (i64.ne (i64.load (i32.const 8)) (i64.load (i32.const 16))))
    """]
    # The integer helper fits two scratch registers. Repeated calls
    # exhaust the caller's inlining budget and fall back to register calls.
    functions.append("""
      (func $affine (param i64 i64) (result i64)
        (local.tee 0 (i64.mul (local.get 0) (i64.const -19)))
        (local.get 1) i64.sub)
      (func $with_local (param i32 i32) (result i32) (local i32)
        (local.set 2 (i32.mul (local.get 0) (i32.const 5)))
        (i32.sub (local.get 2) (local.get 1)))
      (func (export "repeat") (param i32) (result i32)
        (local $v i64) (local.set $v (i64.extend_i32_u (local.get 0)))
    """ + "(local.set $v (call $affine (local.get $v) (i64.const 12345678901)))" * 24 + """
        (i64.store (i32.const 0) (local.get $v))
        (call $with_local (local.get 0) (i32.wrap_i64 (local.get $v))))
    """)
    commands = ["division 0", "division ffffffff", "division 3", "deep 7fffffff", "deep 20"]
    commands += [f"pair {n:x}" for n in (0, 1, 0x7fffffff, 0x80000000, 0xffffffff)]
    # Select i64 payloads, including high bits, with both FP widths.
    commands += [f"repeat {n:x}" for n in (0, 1, 0x7fffffff, 0x80000000, 0xffffffff)]
    for width in (32, 64):
        # Exercise tee in the caller and the inlined callee, a live value
        # below the arguments, and a fallback when that value is computed.
        bits_expr = "(local.get 0)"
        if width == 64:
            bits_expr = "(i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32))"
        functions.append(f"""
          (global $scale{width} (mut f{width}) (f{width}.const 0.5))
          (func $choose{width} (param f{width} f{width}) (result f{width})
            local.get 0 local.get 1 local.get 0 local.get 1 f{width}.ge select
            local.tee 0 local.get 0 f{width}.mul)
          (func (export "expr{width}") (param i32)
            (local $x f{width}) (local $sum f{width}) (local $i i32)
            (local.set $x (f{width}.reinterpret_i{width} {bits_expr}))
            (loop $again
              local.get $x global.get $scale{width} f{width}.mul f{width}.const -0
              call $choose{width} local.tee $x local.get $sum f{width}.sub local.set $sum
              local.get $sum local.get $x f{width}.const 2 call $choose{width}
              f{width}.add local.set $sum
              local.get $x f{width}.const 1 f{width}.add
              local.get $sum local.get $x call $choose{width} f{width}.div local.set $x
              local.get $i i32.const 1 i32.add local.tee $i i32.const 3 i32.lt_u br_if $again)
            (f{width}.store (i32.const 32) (local.get $sum))
            (f{width}.store (i32.const 40) (local.get $x)))
        """)
        for bits in (0, 0x80000000, 1, 0x3f800000, 0x40100000, 0x7f800000,
                     0x7fc00001, 0x7ff00000, 0x7ff80001, 0xfff80001):
            commands.append(f"expr{width} {bits:x}")
        for op in ("lt", "gt", "le", "ge"):
            name = f"cmp{width}{op}"
            functions.append(f"""
              (func ${name}_bits (param f{width} f{width}) (result f{width})
                (select (local.get 0) (local.get 1) (f{width}.{op} (local.get 0) (local.get 1))))
              (func ${name} (param f{width} f{width}) (result i64)
                (select (i64.const 0xface000000000001) (i64.const 0x1234000000000002)
                  (f{width}.{op} (local.get 0) (local.get 1))))
              (func (export "{name}") (param i32)
                (local $x f{width})
                (local.set $x (f{width}.reinterpret_i{width}
                  {"(i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32))" if width == 64 else "(local.get 0)"}))
                (i64.store (i32.const 0) (call ${name} (local.get $x) (f{width}.const -0)))
                (i64.store (i32.const 8) (call ${name} (f{width}.const 1) (local.get $x)))
                (f{width}.store (i32.const 24)
                  (call ${name}_bits (f{width}.const -0) (local.get $x)))
                (f{width}.store (i32.const 16)
                  (f{width}.sub (f{width}.const 3)
                    (f{width}.div (f{width}.add (local.get $x) (f{width}.const 2))
                                  (f{width}.mul (f{width}.const 3) (local.get $x))))))
            """)
            for bits in (0, 0x80000000, 1, 0x3f800000, 0x3ff00000, 0xbf800000,
                         0x7f800000, 0xff800000, 0x7ff00000, 0x7ff80001, 0xfff80001):
                commands.append(f"{name} {bits:x}")
    # Six register reductions, one overflow slot, and a dependency that
    # consumes its initial value before the last add. Compare every sum.
    functions.append("""
      (func $mod (param i32) (result i32) (i32.rem_u (local.get 0) (i32.const 5)))
    """)
    for width in (32, 64):
        fp = f"f{width}"
        locals_ = " ".join(f"(local $s{i} {fp})" for i in range(8))
        seeds = " ".join(f"(local.set $s{i} ({fp}.const {i + 1}.125))" for i in range(8))
        updates = []
        for i in range(7):
            delta = f"local.get $x {fp}.const {i + 1}.5 {fp}.mul"
            pair = f"{delta} local.get $s{i}" if i % 2 else f"local.get $s{i} {delta}"
            updates.append(f"{pair} {fp}.add local.set $s{i}")
        stores = " ".join(f"({fp}.store (i32.const {128 + 8*i}) (local.get $s{i}))" for i in range(8))
        functions.append(f"""
          (func $sums{width} (export "sums{width}") (param i32)
            (local $i i32) (local $x {fp}) {locals_}
            {seeds}
            (block $done (loop $again
              local.get $i local.get 0 i32.ge_u br_if $done
              local.get $i call $mod {fp}.convert_i32_u local.set $x
              {" ".join(updates)}
              local.get $s7 {fp}.const -1 {fp}.mul local.get $x {fp}.add local.set $s7
              local.get $i i32.const 1 i32.add local.set $i br $again))
            {stores})
          (func (export "latch{width}") (param i32) (local $total {fp}) (local $i i32)
            (loop $again
              local.get $total {fp}.const 1.25 {fp}.add local.set $total
              local.get $i i32.const 1 i32.add local.tee $i local.get 0 i32.lt_u br_if $again)
            ({fp}.store (i32.const 224) (local.get $total)))
          (func (export "nested{width}") (param i32) (local $total {fp}) (local $i i32)
            (loop $again
              local.get $total {fp}.const 2.5 {fp}.add local.set $total
              local.get 0 call $sums{width}
              local.get $i i32.const 1 i32.add local.tee $i i32.const 3 i32.lt_u br_if $again)
            ({fp}.store (i32.const 232) (local.get $total)))
        """)
        for entry in ("sums", "latch", "nested"):
            commands.extend(f"{entry}{width} {n:x}" for n in (0, 1, 2, 17, 1003))
    # Two independent recurrences, including an inline select, a live tee
    # and both orders of the final addition. Also exercise scalar fallback
    # when the second update needs the first tee or a different constant.
    functions.append("""
      (func $limit (param f64) (result f64)
        local.get 0 f64.const -0 local.get 0 f64.const -0 f64.le select)
    """)
    for entry, source, factor in (("paired", "y", "1.25"), ("dependent", "x", "1.25"),
                                  ("different", "y", "2")):
        functions.append(f"""
          (func (export "{entry}") (param i32)
            (local $x f64) (local $y f64) (local $s f64) (local $t f64)
            (local $a f64) (local $b f64) (local $i i32)
            (local.set $x (f64.reinterpret_i64 (i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32))))
            (local.set $y (f64.const -1.5))
            (local.set $s (f64.const 3))
            (local.set $t (f64.const -7))
            (block (loop $again
              local.get 0 i32.eqz br_if 1
              local.get $x global.get $scale64 f64.mul f64.const 1.25 f64.mul
              call $limit local.tee $x local.get $s f64.add local.set $s
              local.get ${source} global.get $scale64 f64.mul f64.const {factor} f64.mul
              call $limit local.tee $y local.get $t f64.add local.set $t
              local.get $a local.get $x f64.add local.set $a
              local.get $b local.get $y f64.add local.set $b
              local.get $i i32.const 1 i32.add local.tee $i i32.const 3 i32.lt_u br_if $again))
            (f64.store (i32.const 0) (local.get $x))
            (f64.store (i32.const 8) (local.get $y))
            (f64.store (i32.const 16) (local.get $s))
            (f64.store (i32.const 24) (local.get $t))
            (f64.store (i32.const 32) (local.get $a))
            (f64.store (i32.const 40) (local.get $b)))
        """)
        for bits in (0, 1, 0x80000000, 0xbff00003, 0x7ff00000, 0x7ff00001,
                     0x7ff80003, 0xfff80003):
            commands.append(f"{entry} {bits:x}")
    # Keep both selected bit patterns visible. MAXPD/MINPD return the
    # right operand on ties, which would change the sign of a zero.
    for helper, fallback in (("clamp", 2), ("near", 0)):
        functions.append(f"""
          (func ${helper} (param f64 f64 f64) (result f64)
            local.get 0 local.get 1 local.get 0 local.get 1 f64.ge select
            local.tee 0 local.get {fallback} local.get 0 local.get 2 f64.le select)
        """)
    for entry, lo, hi in (("normal", "-100", "100"), ("reversed", "5", "-3"),
                          ("lowerzero", "0", "1"), ("upperzero", "-1", "-0"),
                          ("tiny", "-0x1p-1074", "1"), ("infinite", "-inf", "inf"),
                          ("nanbound", "-1", "nan:0x8000000000042"), ("near", "-1", "1"),
                          ("dynamic", "-1", None)):
        helper = "near" if entry == "near" else "clamp"
        upper = f"f64.const {hi}" if hi else "global.get $scale64"
        functions.append(f"""
          (func (export "{entry}") (param i32)
            (local $x f64) (local $y f64) (local $s f64) (local $t f64) (local $i i32)
            (local.set $x (f64.reinterpret_i64 (i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32))))
            (local.set $y (f64.neg (local.get $x)))
            (loop $again
              local.get $x f64.const {lo} {upper} call ${helper}
              local.tee $x local.get $s f64.add local.set $s
              local.get $y f64.const {lo} {upper} call ${helper}
              local.tee $y local.get $t f64.add local.set $t
              local.get $i i32.const 1 i32.add local.tee $i i32.const 2 i32.lt_u br_if $again)
            (f64.store (i32.const 0) (local.get $x))
            (f64.store (i32.const 8) (local.get $y))
            (f64.store (i32.const 16) (local.get $s))
            (f64.store (i32.const 24) (local.get $t)))
        """)
        for bits in (0, 1, 0x3fe00000, 0x40590000, 0x40590001, 0x7ff00000, 0x7ff00001, 0x7ff80003):
            commands.append(f"{entry} {bits:x}")
    # Reuse an inline result across another reduction only while its
    # arguments and XMM0 are intact. Check both sums on every path.
    functions.append("""
      (func $norm2 (param f64 f64) (result f64)
        local.get 0 local.get 0 f64.mul local.get 1 local.get 1 f64.mul f64.add)
    """)
    norm = "local.get $x local.get $y call $norm2"
    for entry, middle, second in (
        ("reuse", "local.get $mid local.get $y f64.add local.set $mid", norm),
        ("write", "local.get $y f64.const 2 f64.add local.set $y", norm),
        ("tee", "local.get $x f64.const 1 f64.sub local.tee $x local.get $mid f64.add local.set $mid", norm),
        ("other", "local.get $y call $limit local.set $mid", norm),
        ("gap", "f64.const 2 local.get $x f64.mul local.set $mid", norm),
        ("args", "", "local.get $y local.get $y call $norm2"),
        ("computed", "", "local.get $x f64.const 1 f64.add local.get $y call $norm2"),
    ):
        functions.append(f"""
          (func (export "{entry}") (param i32)
            (local $x f64) (local $y f64) (local $s f64) (local $t f64)
            (local $mid f64) (local $i i32)
            (local.set $x (f64.reinterpret_i64 (i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32))))
            (local.set $y (f64.const -1.5))
            (loop $again
              {norm} local.get $s f64.add local.set $s
              {middle}
              local.get $t {second} global.get $scale64 f64.mul f64.add local.set $t
              local.get $i i32.const 1 i32.add local.tee $i i32.const 3 i32.lt_u br_if $again)
            (f64.store (i32.const 0) (local.get $s))
            (f64.store (i32.const 8) (local.get $t))
            (f64.store (i32.const 16) (local.get $mid)))
        """)
        for bits in (0x80000000, 0x40040000, 0x7ff00000, 0x7ff80003):
            commands.append(f"{entry} {bits:x}")
    # A vector can occupy XMM4 without crossing a call. Its value must
    # survive scalar arithmetic in the same loop.
    functions.append("""
      (func (export "vector") (param i32) (local $v v128) (local $x f64) (local $i i32)
        (local.set $x (f64.convert_i32_u (local.get 0)))
        (loop $again
          (local.set $v (i32x4.splat (local.get 0)))
          (local.set $x (f64.mul (local.get $x) (f64.const 2)))
          (v128.store (i32.const 64) (local.get $v))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $again (i32.lt_u (local.get $i) (i32.const 3))))
        (f64.store (i32.const 80) (local.get $x)))
    """)
    functions.append("""
      (func $zero (param i32) (result i32) local.get 0 i32.const 0 i32.div_u)
      (func (export "zero") (param i32) (result i32) local.get 0 call $zero)
      (func (export "remzero") (param i32) (result i32) local.get 0 i32.const 0 i32.rem_u)
      (func (export "variable") (param i32) (result i32) i32.const -1 local.get 0 i32.div_u)
    """)
    traps = {0, 1, 3, len(commands), len(commands)+1, len(commands)+2}
    commands.extend(["zero 7", "remzero ffffffff", "variable 0", "variable 7", "vector 12345678"])
    wat, wasm = root / "calls.wat", root / "calls.wasm"
    wat.write_text("(module" + "".join(functions) + ")")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    # Force worker compilation without changing any guest instructions.
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    older = older_module(wat)
    for name, source, jobs, cpu in (("bootstrap", wasm, 1, "generic"), ("serial", wasm, 1, "generic"),
                                    ("parallel", wasm, 2, "generic"), ("native", wasm, 4, "native"),
                                    ("older", older, 1, "generic"), ("older-parallel", older, 2, "generic"),
                                    ("older-native", older, 4, "native")):
        tool = args.bootstrap if name == "bootstrap" else args.compiler
        library = root / f"calls-{name}.so"
        subprocess.run([tool, source, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                        "--target-cpu", cpu, "-o", library], check=True)
        if source is older:
            asm = disassemble(library)
            # The masks occur only in the inlined select. Ordinary calls
            # use ucomis and cmov, so scalar fallback alone cannot pass.
            assert "cmpltss" in asm and "cmplesd" in asm, name
            assert "mulpd" in asm and "cmplepd" in asm, name
            # Only the normal and reversed constant limits qualify.
            assert asm.count("maxpd") == asm.count("minpd") == 2, name
            # A scalar operation in the caller must keep both operands
            # in XMM registers outside the leaf's XMM0..3 scratch space.
            for op in ("mulss", "mulsd"):
                assert re.search(rf"\bv?{op}\s+%xmm[4-9],%xmm[4-9](?:,%xmm[4-9])?\s*$", asm, re.M), (name, op)
            for op in ("addss", "addsd"):
                regs = set(re.findall(rf"\bv?{op}\s+[^\n]*?%xmm(1[0-5])", asm))
                assert len(regs) == 6, (name, op, regs)
            # The only signed divide stays out of line. Its checked entry
            # should be called by the stack adapter and both direct callers.
            before, divide, _ = asm.partition("idiv")
            entries = re.findall(r"^\s*([0-9a-f]+):.*\blea\s+-0x[0-9a-f]+\(%rsp\),%rax", before, re.M)
            assert divide and entries, name
            assert len(re.findall(rf"\bcallq?\s+{entries[-1]}\b", asm)) == 3, name
        rows = run_driver(driver, library, "\n".join(commands) + "\n")
        assert len(rows) == len(commands)
        if name == "bootstrap":
            expected = rows
            assert {i for i, row in enumerate(rows) if "rc=0 " not in row} == traps
        else:
            for left, right in zip(expected, rows):
                assert left == right, (left, right)
    # Invalid speculative metadata must still fail validation on its owning lane.
    wat.write_text(wat.read_text().replace("(i64.const -19)", "(local.get 99)"))
    subprocess.run(["wat2wasm", wat, "--no-check", "-o", wasm], check=True)
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    for jobs in (1, 2):
        bad = subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib",
                              "--jobs", str(jobs), "-o", root / "bad.so"], text=True, capture_output=True)
        assert bad.returncode == 1 and "local" in bad.stderr.lower(), bad.stderr
        if jobs == 1:
            diagnostic = bad.stderr
        else:
            assert diagnostic == bad.stderr
    print(f"Matched {len(commands)} scalar calls, inlining, FP selections and trap recovery cases per mode")


def check_constant_division(args, root, driver):
    # Exercise both reciprocal roundings, the full-width n+1 correction,
    # and signed immediates in the low half of the remainder product.
    limit = (1 << 32) - 1
    divisors = sorted({1, 2, 3, 5, 7, 9, 10, 14, 15, 19, 31, 37, 127, 255, 641, 65535,
                       65536, 65537, 0x40000001, 0x7fffffff, 0x80000000,
                       0x80000001, 0xaaaaaaab, 0xfffffffe, limit})
    functions, cases = [], []
    for d in divisors:
        # Keep high bits set until i32.wrap_i64. The multiply needs a
        # zero-extended dividend even if the wrap itself emits no code.
        for name, op in (("q", "div_u"), ("r", "rem_u")):
            functions.append(f"""
              (func (export "{name}{d}") (param i32) (result i32)
                local.get 0 i64.extend_i32_u i64.const -4294967296 i64.or
                i32.wrap_i64 i32.const {d} i32.{op})
            """)
        last = limit // d * d
        values = {0, 1, d-1, d, d+1, 2*d-1, 2*d, last-1, last, last+1,
                  0x7fffffff, 0x80000000, 0xdeadbeef, limit-1, limit}
        for n in sorted(values):
            if n <= limit:
                cases.extend([(f"q{d}", n, n // d), (f"r{d}", n, n % d)])
    # Keep one operand live while computing a second remainder. A third
    # parameter occupies the scratch register used by two-argument leaves.
    functions.append("""
      (func $mix (param i32 i32) (result i32)
        local.get 0 i32.const 3 i32.div_u i32.const 79 i32.mul
        local.get 1 i32.const 7 i32.rem_u i32.add
        local.get 0 i32.const 10 i32.rem_u i32.xor)
      (func $third (param i32 i32 i32) (result i32)
        local.get 0 i32.const 7 i32.div_u local.get 2 i32.xor)
      (func (export "mix") (param i32) (result i32) (local $v i32)
        (loop
          (local.set $v (call $mix (local.get 0) (i32.const -1))))
        (local.get $v))
      (func (export "third") (param i32) (result i32)
        (call $third (local.get 0) (i32.const 0) (i32.const 1234567)))
    """)
    for n in (0, 1, 7, 31, 0x7fffffff, 0x80000000, limit-1, limit):
        cases.append(("mix", n, (((n // 3) * 79 + limit % 7) ^ (n % 10)) & limit))
        cases.append(("third", n, (n // 7) ^ 1234567))
    # Keep a third argument live while multiplying and exercise both
    # sides of the wrap boundary in a two-argument inlined helper.
    for factor in (7, 31, 127, 0x7fffffff, 0xffffffff):
        functions.append(f"""
          (func $mul{factor} (param i32 i32) (result i32)
            local.get 0 local.get 1 i32.const {factor} i32.mul i32.xor)
          (func $keep{factor} (param i32 i32 i32) (result i32)
            local.get 0 i32.const {factor} i32.mul local.get 2 i32.add)
          (func (export "mul{factor}") (param i32) (result i32)
            i32.const 41 local.get 0 call $mul{factor})
          (func (export "keep{factor}") (param i32) (result i32)
            local.get 0 i32.const 0 i32.const 41 call $keep{factor})
        """)
        for n in (0, 1, limit // factor, limit // factor + 1, 0x80000000, limit):
            cases.append((f"mul{factor}", n, (n * factor ^ 41) & limit))
            cases.append((f"keep{factor}", n, (n * factor + 41) & limit))
    # The value below the call must survive argument setup. A lazy read of
    # the destination must still see its previous value, even on overflow.
    functions.append("""
      (func $step (param i32 i32) (result i32)
        local.get 0 i32.const 7 i32.rem_u local.get 1 i32.const 10 i32.rem_u i32.add)
    """)
    for mode in ("add", "xor", "alias"):
        op = "add" if mode == "add" else "xor"
        arg = "local.get $v" if mode == "alias" else "local.get $v i32.const 7 i32.add"
        functions.append(f"""
          (func (export "{mode}") (param i32) (result i32) (local $v i32) (local $i i32)
            local.get 0 local.set $v
            (loop $again
              local.get $v i32.const 31 i32.mul
              {arg} local.get $i i32.const 3 i32.mul i32.const 5 i32.div_u
              call $step i32.{op} local.set $v
              local.get $i i32.const 1 i32.add local.tee $i i32.const 41 i32.lt_u br_if $again)
            local.get $v)
        """)
        for n in (0, 1, 7, 0x7fffffff, 0x80000000, limit-7, limit-1, limit):
            value = n
            for i in range(41):
                arg0 = value if mode == "alias" else (value + 7) & limit
                step = arg0 % 7 + (i * 3 // 5) % 10
                value = ((value * 31 + step) if op == "add" else (value * 31 ^ step)) & limit
            cases.append((mode, n, value))
    wat, wasm = root / "constants.wat", root / "constants.wasm"
    wat.write_text('(module (memory (export "memory") 1)' + "".join(functions) + ")")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    commands = "".join(f"{name} {n:x}\n" for name, n, _ in cases)
    older = older_module(wat)
    for source, jobs in ((wasm, 1), (wasm, 2), (older, 1), (older, 2)):
        library = root / f"constants-{source.stem}-{jobs}.so"
        subprocess.run([args.compiler, source, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                        "--target-cpu", "generic", "-o", library], check=True)
        rows = run_driver(driver, library, commands)
        assert len(rows) == len(cases)
        for case, row in zip(cases, rows):
            assert f"rc=0 tr=0 res={case[2]:08x}" in row, (jobs, case, row)
        asm = disassemble(library)
        assert not re.search(r"\bdiv[lq]?\s", asm), jobs
        # The multiply by 79 must appear in both the leaf and its caller.
        assert source is wasm or len(re.findall(r"\bimull?\s+\$0x4f,", asm)) == 2, jobs
    print(f"Matched {len(cases)} integer arithmetic cases per mode")


def check_copy_forwarding(args, root, driver):
    # Compare complete memory hashes even on traps. Source stores must
    # survive a failed copy, and a shifted destination can alias the tail.
    for width, shared in ((32, False), (64, False), (32, True)):
        addr = f"i{width}"
        src = "(i32.shr_u (local.get 0) (i32.const 16))"
        dst = "(i32.and (local.get 0) (i32.const 65535))"
        if width == 64:
            src, dst = (f"(i64.extend_i32_u {expr})" for expr in (src, dst))
        functions, commands = [], []
        cases = [(f"copy{n}", n, "") for n in (16, 17, 31, 32, 33, 48, 64)]
        cases += [("rewrite", 32, "i64.const 7 local.set $lo"),
                  ("overwrite", 32, "local.get $src i32.const 11 i32.store8 offset=3"),
                  ("change", 32, f"{addr}.const 145 local.set $src")]
        for name, n, extra in cases:
            functions.append(f"""
              (func (export "{name}") (param i32)
                (local $src {addr}) (local $dst {addr}) (local $lo i64) (local $hi f64)
                (local.set $src {src}) (local.set $dst {dst})
                i64.const 0x1122334455667788 local.set $lo
                f64.const -19.75 local.set $hi
                {addr}.const 144 i64.const 0x123456789abcdef i64.store
                {addr}.const 152 i64.const 0x76543210fedcba98 i64.store
                local.get $src local.get $lo i64.store
                local.get $src local.get $hi f64.store offset=8
                {extra}
                local.get $dst local.get $src {addr}.const {n} memory.copy
                {addr}.const 512 local.get $lo i64.store
                {addr}.const 520 local.get $hi f64.store)
            """)
            pairs = [(128, 128+d) for d in (-33, -16, -7, -1, 0, 1, 7, 8, 15, 16, 31, 64)]
            pairs += [(129, 263), (128, 65536-n), (128, 65537-n),
                      (65537-n, 256), (65521, 256), (65529, 256), (128, 128)]
            commands.extend(f"{name} {(s << 16) | d:x}\n" for s, d in pairs)
        wat, wasm = root / "copy.wat", root / "copy.wasm"
        limits = "1 1 shared" if shared else "1"
        wat.write_text(f'(module (memory (export "memory") {addr} {limits})' +
                       "".join(functions) + "(func)" * 16 + ")")
        subprocess.run(["wat2wasm", "--enable-all", wat, "-o", wasm], check=True)
        with wasm.open("ab") as stream:
            stream.write(sec(0, bytes(131072)))
        older = older_module(wat)
        for mode, source, jobs in (("bootstrap", wasm, 1), ("serial", wasm, 1), ("parallel", wasm, 2),
                                   ("older", older, 1), ("older-parallel", older, 2)):
            lib = root / f"copy-{width}-{mode}.so"
            tool = args.bootstrap if mode == "bootstrap" else args.compiler
            subprocess.run([tool, source, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                            "--target-cpu", "generic", "-o", lib], check=True)
            rows = run_driver(driver, lib, "".join(commands))
            assert len(rows) == len(commands)
            if mode == "bootstrap":
                expected = rows
                assert any("tr=2 " in row for row in rows) and "rc=0 " in rows[-1]
            else:
                for left, right in zip(expected, rows):
                    assert left == right, (width, shared, mode, left, right)
                if source is wasm and width == 32 and not shared:
                    continue
                # Private memory needs prefix loads only for the two short
                # tails and three invalidations. Shared memory always reloads.
                asm = disassemble(lib)
                prefixes = re.findall(r"\bmovdqu\s+\(%r12,[^)]+\),%xmm", asm)
                assert len(prefixes) == (len(cases) if shared else 5), (width, shared, mode, prefixes)
    print("Memory32, memory64 and shared copies matched overlaps, traps and intervening writes")


def check_float_fields(args, root, driver):
    # Compare complete memory after successful, overlapping and trapping
    # updates. A destination trap must leave the preceding stores visible.
    for width, limits in ((32, "1"), (32, "1 1"), (64, "1"), (32, "1 1 shared")):
        shared = "shared" in limits
        w = f"i{width}"
        cast = "(local.get 0)" if width == 32 else "(i64.extend_i32_u (local.get 0))"
        functions = [f"""
          (memory (export "memory") {w} {limits})
          (func $len (param f64 f64) (result f64)
            local.get 0 local.get 0 f64.mul local.get 1 local.get 1 f64.mul f64.add)
          (func $mix (param f64 f64 f64) (result f64)
            local.get 0 local.get 1 f64.mul local.get 2 f64.sub)
        """]
        commands = []
        stores = "local.get $p local.get $x f64.store local.get $p local.get $y f64.store offset=8"
        # Include dirty lanes whose values differ from memory, a single-lane
        # write and a call that needs a spare XMM register below its inputs.
        for name, delta, size, before in (
            ("same", 0, 32, stores), ("forward", 7, 32, stores), ("next", 32, 32, stores), ("back", -5, 32, stores),
            ("two", 7, 16, stores), ("short", 16, 16, stores), ("tail", 32, 48, stores), ("dirty", 32, 32, ""),
            ("split", 32, 32, "local.get $x f64.const 2 f64.mul local.set $x " + stores),
            ("live", 0, 0, "local.get $v local.get $x local.get $y local.get $u call $mix f64.add local.set $v"),
        ):
            velocity = "" if name == "two" else """
                  local.get $p f64.load offset=16 local.set $u
                  local.get $p f64.load offset=24 local.set $v"""
            copy = f"local.get $p {w}.const {delta} {w}.add local.get $p {w}.const {size} memory.copy" if size else ""
            functions.append(f"""
              (func (export "{name}") (param i32)
                (local $p {w}) (local $x f64) (local $y f64) (local $u f64) (local $v f64)
                (local $s f64) (local $t f64) (local $z f64) (local $i i32)
                (local.set $p {cast})
                {w}.const 129 f64.const 2.5 f64.store
                {w}.const 137 f64.const -3 f64.store
                {w}.const 145 f64.const 1.25 f64.store
                {w}.const 153 f64.const -0.75 f64.store
                (loop $again
                  local.get $p f64.load local.set $x
                  local.get $p f64.load offset=8 local.set $y
                  {velocity}
                  local.get $x local.get $u f64.add f64.const 1 f64.add local.tee $x local.get $s f64.add local.set $s
                  local.get $y local.get $v f64.add f64.const 1 f64.add local.tee $y local.get $t f64.add local.set $t
                  local.get $x local.get $y call $len local.get $z f64.add local.set $z
                  {before} {copy}
                  local.get $i i32.const 1 i32.add local.tee $i i32.const 2 i32.lt_u br_if $again)
                {w}.const 512 local.get $s f64.store
                {w}.const 520 local.get $t f64.store
                {w}.const 528 local.get $z f64.store
                {w}.const 536 local.get $v f64.store)
            """)
            commands.extend(f"{name} {p:x}\n" for p in (0, 129, 65472, 65473, 65504, 65505, 65521, 0xffffffff, 129))
        wat, wasm = root / "fields.wat", root / "fields.wasm"
        wat.write_text("(module" + "".join(functions) + "(func)" * 16 + ")")
        subprocess.run(["wat2wasm", "--enable-all", wat, "-o", wasm], check=True)
        with wasm.open("ab") as stream:
            stream.write(sec(0, bytes(131072)))
        for mode, jobs in (("bootstrap", 1), ("serial", 1), ("parallel", 2), ("native", 4)):
            lib = root / f"fields-{width}-{limits.replace(' ', '-')}-{mode}.so"
            tool = args.bootstrap if mode == "bootstrap" else args.compiler
            cpu = "native" if mode == "native" else "generic"
            subprocess.run([tool, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                            "--target-cpu", cpu, "-o", lib], check=True)
            rows = run_driver(driver, lib, "".join(commands))
            assert len(rows) == len(commands)
            if mode == "bootstrap":
                expected = rows
                assert any("tr=2 " in r for r in rows) and "rc=0 " in rows[-1]
            else:
                for left, right in zip(expected, rows):
                    assert left == right, (width, shared, mode, left, right)
                asm = disassemble(lib)
                loads = re.findall(r"\bmovdqu\s+[^\n]*\(%r12,[^)]+\),%xmm[89]\b", asm)
                writes = re.findall(r"\bmovdqu\s+%xmm[89],[^\n]*\(%r12,", asm)
                assert bool(loads) == bool(writes) == (not shared), (width, shared, mode, loads, writes)
    print("Paired f64 fields matched live locals, memory32/64, shared memory, overlap and bounds traps")


def check_field_guards(args, root, driver):
    # A true left-hand comparison cannot suppress a later bounds or
    # division trap. Compare the first trap, memory and subsequent calls.
    for width in (32, 64):
        addr = "i32" if width == 32 else "i64"
        cast = "(local.get 0)" if width == 32 else "(i64.extend_i32_u (local.get 0))"
        wat, wasm = root / "guards.wat", root / "guards.wasm"
        wat.write_text(f"""(module
          (memory (export "memory") {"i64 " if width == 64 else ""}1)
          (func $mark (i32.store ({addr}.const 20) (i32.const 77)))
          (func (export "pair") (param i32) (result i32) (local $p {addr})
            (local.set $p {cast})
            (i32.store ({addr}.const 8) (i32.const 1))
            (i32.store ({addr}.const 12) (i32.const 7))
            (if (i32.or
              (i32.eqz (i32.and (i32.load offset=8 (local.get $p)) (i32.const 1)))
              (i32.ne (i32.load offset=12 (local.get $p)) (i32.const 7)))
              (then unreachable))
            (i32.const 42))
          (func (export "write") (param i32) (local $p {addr})
            (local.set $p {cast})
            (drop (i32.load (local.get $p)))
            (i32.store ({addr}.const 16) (i32.const 99))
            (drop (i32.load offset=4 (local.get $p))))
          (func (export "divide") (param i32) (local $p {addr})
            (local.set $p {cast})
            (i32.load (local.get $p)) i32.eqz
            (i32.div_u (i32.const 13) (i32.const 0)) i32.or
            (i32.load offset=4 (local.get $p)) i32.or
            if unreachable end)
          (func (export "change") (param i32) (result i32) (local $p {addr})
            (local.set $p {cast})
            (drop (i32.load (local.get $p)))
            (local.set $p ({addr}.const 0))
            (i32.load offset=4 (local.get $p)))
          (func (export "call") (param i32)
            (if (i32.or (i32.eqz (local.get 0)) (i32.gt_u (local.get 0) (i32.const 7)))
              (then (call $mark) unreachable)))
          {"(func)" * 16})""")
        subprocess.run(["wat2wasm", "--enable-all", wat, "-o", wasm], check=True)
        with wasm.open("ab") as stream:
            stream.write(sec(0, bytes(131072)))
        commands = "pair fff4\npair 4\npair 0\nwrite fffc\ndivide fffc\nchange fffc\ncall 0\ncall 4\n"
        commands += "".join(f"pair {p:x}\n" for p in [1, 8, 0xffffffff, *range(65515, 65536), 0])
        for mode, jobs in (("bootstrap", 1), ("serial", 1), ("parallel", 2), ("spectre", 1)):
            lib = root / f"guards-{width}-{mode}.so"
            tool = args.bootstrap if mode == "bootstrap" else args.compiler
            flags = ["--spectre-mitigations"] if mode == "spectre" else []
            subprocess.run([tool, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                            *flags, "-o", lib], check=True)
            rows = run_driver(driver, lib, commands)
            if mode == "bootstrap":
                expected = rows
                assert len(rows) == len(commands.splitlines())
                assert all(f"tr={tr} " in rows[i] for i, tr in enumerate((2, 1, 0, 2, 5, 0, 1, 0))), rows[:8]
            else:
                assert len(rows) == len(expected), (width, mode, len(rows))
                for command, actual, oracle in zip(commands.splitlines(), rows, expected):
                    assert actual == oracle, (width, mode, command, actual, oracle)
    print("Memory32 and memory64 field guards preserved trap order, writes and recovery")


def check_leaf_frames(args, root, driver):
    # A pointer and generation check like those in compiled games. Preserve
    # the argument register and a live value in the caller across each call.
    wat, wasm = root / "leaves.wat", root / "leaves.wasm"
    wat.write_text("""(module
      (type $t (func (param i32 i32) (result i32)))
      (memory (export "memory") 1)
      (table 1 funcref) (elem (i32.const 0) $check)
      (func $check (type $t) (local $p i32) (local $slot i32)
        (if (i32.or (i32.ge_u (i32.sub (local.get 0) (i32.const 1)) (i32.const 65535))
                    (i32.eqz (local.get 1))) (then unreachable))
        (local.tee $p (i32.load offset=1024
          (i32.shl (i32.shr_u (local.get 0) (i32.const 8)) (i32.const 2))))
        i32.eqz if unreachable end
        (local.tee $slot (i32.add (local.get $p)
          (i32.shl (i32.and (local.get 0) (i32.const 255)) (i32.const 4))))
        i32.load offset=8 i32.const 0xabc00000 i32.and i32.eqz
        local.get $slot i32.load offset=12 local.get 1 i32.ne i32.or
        if unreachable end local.get $slot)
      (func (export "lookup") (param i32) (result i32)
        (i32.store (i32.const 1024) (i32.const 65024))
        (i32.store (i32.const 65048) (i32.const 0x80000000))
        (i32.store (i32.const 65052) (i32.const 7))
        (i32.add (local.get 0) (i32.add
          (call $check (local.get 0) (i32.const 7))
          (call_indirect (type $t) (local.get 0) (i32.const 7) (i32.const 0)))))
      (func $alias (param i32 i32 i32) (result i32) (local i32)
        (if (i32.eqz (local.get 0)) (then unreachable))
        (local.set 3 (local.get 0))
        local.get 0
        (local.set 0 (i32.sub (local.get 3) (local.get 1)))
        local.get 0 i32.xor local.get 3 i32.add local.get 2 i32.add i32.const 5 i32.shl)
      (func (export "aliases") (param i32) (result i32)
        (call $alias (local.get 0) (i32.const -31) (i32.const 5)))
      (func $load (param i32) (result i32)
        (if (i32.eqz (local.get 0)) (then unreachable))
        (i32.load (local.get 0)))
      (func (export "wrapped") (param i32) (result i32)
        (i32.store (i32.const 4) (i32.const 101))
        (call $load (i32.wrap_i64 (i64.or (i64.const 0x700000000)
                                          (i64.extend_i32_u (local.get 0))))))"""
        + "(func)" * 16 + ")")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    commands = "lookup 1\nlookup 2\nlookup 20\nlookup 1\n"
    commands += "".join(f"{name} {n:x}\n" for name in ("lookup", "aliases", "wrapped")
                        for n in (0, 1, 4, 31, 32, 255, 256, 65532, 65533, 65535, 65536, 0x80000000, 0xffffffff, 4))
    for mode, jobs in (("bootstrap", 1), ("serial", 1), ("parallel", 2), ("spectre", 1)):
        lib = root / f"leaves-{mode}.so"
        tool = args.bootstrap if mode == "bootstrap" else args.compiler
        flags = ["--spectre-mitigations"] if mode == "spectre" else []
        subprocess.run([tool, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                        *flags, "-o", lib], check=True)
        if mode in ("serial", "parallel"):
            # Locate the checked helper by its mask. A fallback prologue
            # would hide a regression in the frameless path.
            asm = disassemble(lib, "--no-show-raw-insn")
            prefix, marker, suffix = asm.partition("$0xabc00000")
            entry = prefix.rsplit("ret", 1)[-1]
            assert marker and "%rsp" in entry and "%rbp" not in entry, mode
            assert "leave" not in suffix.split("ret", 1)[0], mode
        rows = run_driver(driver, lib, commands)
        assert len(rows) == len(commands.splitlines())
        if mode == "bootstrap":
            expected = rows
            assert all(f"tr={tr} " in rows[i] for i, tr in enumerate((0, 1, 2, 0))), rows[:4]
        else:
            for cmd, actual, oracle in zip(commands.splitlines(), rows, expected):
                assert actual == oracle, (mode, cmd, actual, oracle)
    print("Frameless helpers matched direct and indirect calls, aliases, traps and recovery")


def check_repeated_guards(args, root, driver):
    # A successful check depends on both its inputs and the contents of
    # guest memory. An invalidating call must be visible on the next use.
    wat, wasm = root / "reuse.wat", root / "reuse.wasm"
    bodies = ["""(module
      (memory (export "memory") 1)
      (func $read (param $ptr i32) (param $tag i32) (result i32)
        (if (i32.ne (i32.load (local.get $ptr)) (local.get $tag)) (then unreachable))
        (i32.load offset=4 (local.get $ptr)))
      (func $write (param i32) (i32.store (i32.const 0) (local.get 0)))
      (func $replace (param i32) (i32.store (i32.const 4) (local.get 0)))"""]
    commands = []
    for name, effect in [
        ("pure", "local.get 1 local.get 2 i32.const 0 i32.add call $read local.set 4"),
        ("write", "i32.const 4 local.get 0 i32.store"),
        ("call", "local.get 0 call $write"),
        ("input", "local.get 0 local.set 2"),
        ("result", "local.get 0 local.set 3"),
        ("branch", "local.get 0 if local.get 0 call $replace end"),
    ]:
        bodies.append(f"""(func (export "{name}") (param i32) (result i32)
          (local i32 i32 i32 i32)
          i32.const 0 local.set 1
          i32.const 7 local.set 2
          local.get 2 call $write
          i32.const 13 call $replace
          local.get 1 local.get 2 call $read local.tee 3 local.set 4
          {effect}
          local.get 1 local.get 2 call $read local.get 3 i32.add)""")
        commands.extend(f"{name} {n:x}\n" for n in (7, 0, 0xffffffff, 7))
    for name, effect in [
        ("mutate", "local.get 0 call $replace"),
        ("invalidate", "i32.const 0 local.get 0 i32.store"),
        ("change", "local.get 0 local.set 2"),
        ("jump", "local.get 0 call $write br $again"),
    ]:
        bodies.append(f"""(func (export "{name}") (param i32) (result i32)
          (local i32 i32 i32 i32 i32)
          i32.const 0 local.set 1
          i32.const 7 local.set 2
          local.get 2 call $write
          i32.const 0 call $replace
          loop $again
            local.get 1 local.get 2 call $read local.get 3 i32.add local.set 3
            local.get 4 i32.const 1 i32.add local.set 4
            local.get 4 i32.const 2 i32.eq if {effect} end
            local.get 4 i32.const 5 i32.lt_u br_if $again
          end local.get 3)""")
        commands.extend(f"{name} {n:x}\n" for n in (7, 0, 0xffffffff, 7))
    # A provider may initialize memory on the first call. Its result can be
    # reused only when every normal path sets the flag and the return values
    # are independent of locals written during initialization.
    bodies.append("(global $ready (mut i32) (i32.const 0))")
    for name, early, tail, between, tag in [
        ("stable", "", "", "", "i32.const 7"),
        ("bypass", "br 0", "", "", "i32.const 7"),
        ("reset", "", "", "i32.const 0 global.set $ready", "i32.const 7"),
        ("dirty", "", "i32.const 4 i32.load i32.const 1 i32.add call $replace", "", "i32.const 7"),
        ("different", "", "", "", "local.get 0"),
    ]:
        bodies.append(f"""(func ${name} (result i32 i32) (local i32)
          global.get $ready i32.const 1 i32.ne if
            i32.const 7 local.set 0
            i32.const 4 i32.load i32.const 1 i32.add call $replace
            {early}
            i32.const 1 global.set $ready
          end
          {tail}
          i32.const 0 {tag})
        (func (export "{name}") (param i32) (result i32)
          (local i32 i32 i32 i32 i32 i32)
          i32.const 7 call $write
          local.get 0 call $replace
          i32.const 0 global.set $ready
          call ${name} local.set 2 local.set 1
          local.get 1 local.get 2 call $read local.tee 3 local.set 4
          {between}
          call ${name} local.set 6 local.set 5
          local.get 5 local.get 6 call $read local.get 3 i32.add)""")
        commands.extend(f"{name} {n:x}\n" for n in (0, 7, 0xffffffff))
    wat.write_text("".join(bodies) + "(func)" * 16 + ")")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    for mode, jobs in (("bootstrap", 1), ("serial", 1), ("parallel", 2), ("spectre", 1)):
        lib = root / f"reuse-{mode}.so"
        flags = ["--spectre-mitigations"] if mode == "spectre" else []
        tool = args.bootstrap if mode == "bootstrap" else args.compiler
        subprocess.run([tool, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                        *flags, "-o", lib], check=True)
        rows = run_driver(driver, lib, "".join(commands))
        assert len(rows) == len(commands)
        if mode == "bootstrap":
            expected = rows
        else:
            for cmd, actual, oracle in zip(commands, rows, expected):
                assert actual == oracle, (mode, cmd, actual, oracle)
    print("Repeated checks preserved results and traps across calls, writes and loop backedges")


def check_axpy(args, root, driver):
    # The driver compares all memory (including writes before a trap) and
    # the final cursor. Exercise both directions of byte-granular overlap.
    cases = [(0, 2048, 0), (3, 4097, 3), (16, 16, 1), (64, 65, 0),
             (64, 72, 0), (64, 80, 0), (64, 127, 0), (64, 128, 0),
             (65, 64, 0), (65500, 256, 0), (256, 65500, 0),
             (0xfffffff8, 1024, 1), (0, 1024, 0x20000000)]
    functions = []
    commands = []
    for case, (src, dst, start) in enumerate(cases):
        functions.append(f"""
        (func (export "test{case}") (param $n i32) (result i32)
          (local $i i32) (local $src i32) (local $dst i32) (local $scale f64)
          (loop $fill
            (f64.store (local.get $i)
              (f64.add (f64.const 0.1) (f64.convert_i32_u (local.get $i))))
            (br_if $fill (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 8)))
                                   (i32.const 8192))))
          (local.set $src (i32.const {src})) (local.set $dst (i32.const {dst}))
          (local.set $scale (f64.const -1.3))
          (local.set $i (i32.const {start}))
          (block $end (loop $again
            (br_if $end (i32.ge_u (local.get $i) (local.get $n)))
            (f64.store (i32.add (local.get $dst) (i32.shl (local.get $i) (i32.const 3)))
              (f64.add
                (f64.load (i32.add (local.get $dst) (i32.shl (local.get $i) (i32.const 3))))
                (f64.mul (local.get $scale)
                  (f64.load (i32.add (local.get $src) (i32.shl (local.get $i) (i32.const 3)))))))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $again)))
          (local.get $i))
        """)
        commands.extend(f"test{case} {start+n:x}\n" for n in [*range(19), 31, 32, 63, 64, 65])
    # A nonzero memarg, different destination load or different arithmetic
    # must keep the original scalar operations.
    for name, old, new in [
        ("offset", "f64.load (i32.add (local.get $src)", "f64.load offset=8 (i32.add (local.get $src)"),
        ("other", "f64.load (i32.add (local.get $dst)", "f64.load (i32.add (local.get $src)"),
        ("sub", "f64.mul", "f64.sub"),
    ]:
        functions.append(functions[0].replace('test0', name).replace(old, new))
        commands.append(f"{name} 20\n")
    wat = root / "axpy.wat"
    wasm = root / "axpy.wasm"
    wat.write_text('(module (memory (export "memory") 1)' + ''.join(functions) + ')')
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    for cpu in ("bootstrap", "native", "generic", "x86-64-v3", "x86-64-v4"):
        library = root / f"axpy-{cpu}.so"
        compiler = args.bootstrap if cpu == "bootstrap" else args.compiler
        flags = [] if cpu == "bootstrap" else ["--target-cpu", cpu]
        subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", *flags,
                        "-o", library], check=True)
        asm = disassemble(library)
        if cpu != "bootstrap":
            packed = [line for line in asm.splitlines() if "mulpd" in line]
            assert len(packed) == len(cases) and "addpd" in asm, (cpu, packed)
            if cpu == "native":
                native = packed[0]
            elif cpu == "generic":
                assert "vmulpd" not in asm
            else:
                register = "ymm" if cpu.endswith("3") else "zmm"
                assert register in packed[0]
                if register not in native and "zmm" not in native:
                    continue
        rows = run_driver(driver, library, ''.join(commands))
        assert len(rows) == len(commands)
        if cpu == "bootstrap":
            expected = rows
            assert any("tr=2 " in row for row in rows)
        else:
            for left, right in zip(expected, rows):
                assert left == right, (cpu, left, right)
    print(f"Matched {len(commands)} f64 AXPY results, traps and memory hashes per supported CPU profile")


def check_escape(args, root, driver):
    source = Path("tests/fixtures/aot/escape_f32.wat").read_text()
    start = source.index("          (local.set $xx")
    stop = source.index("          (br_if $step")
    second = source[start:stop].replace("(br $done (local.get $it))",
                                        "(br $done (i32.add (local.get $it) (i32.const 1)))")
    unrolled = source[:stop] + second + source[stop:].replace("i32.const 1)", "i32.const 2)", 1)
    variants = [source, unrolled, source.replace("0.125", "nan"), source.replace("0.125", "-inf"),
                source.replace("0.125", "-0.0"), source.replace("(local.get $width))))", "(i32.const 35))))")]
    for cmp in ("i32.lt_u", "i32.lt_s"):
        variants.extend([source.replace("i32.ne", cmp), unrolled.replace("i32.ne", cmp),
                         source.replace("i32.ne", cmp, 1),
                         source.replace("i32.ne (local.tee $i ", cmp + " (local.tee $i ")])
    variants.extend(source.replace("f32.gt", "f32." + op) for op in ("eq", "ne", "lt", "le", "ge"))
    # A negative signed width must bypass the vector path at runtime.
    variants.append(source.replace("i32.ne", "i32.lt_s").replace("(local.get $width))))", "(i32.const -1))))"))
    # Carrying x between pixels or introducing a side effect forbids the transformation.
    rejected = [source.replace("(local.set $x (f32.const 0))", ""),
                source[:start] + "(i32.store (i32.const 0) (local.get $it))" + source[start:],
                source.replace("(local.set $it (i32.const 0))", "(local.set $it (i32.const 1))"),
                source.replace("i32.ne", "i32.lt_s", 1).replace("i32.const 80", "i32.const -1")]
    widths = [*range(35), 63, 64, 65, 1024, 4095, 4096, 4097]
    commands = "".join(f"run {n:x}\n" for n in widths)
    wat, wasm = root / "escape.wat", root / "escape.wasm"
    for index, text in enumerate(variants + rejected):
        wat.write_text(text)
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        for cpu in ("bootstrap", "generic", "native", "x86-64-v3", "x86-64-v4"):
            lib = root / ("escape-" + cpu + ".so")
            cmd = [args.bootstrap] if cpu == "bootstrap" else [args.compiler, "--target-cpu", cpu]
            subprocess.run([cmd[0], wasm, "--backend", "x64", "--cdylib", *cmd[1:], "-o", lib], check=True)
            if cpu == "bootstrap":
                expected = run_driver(driver, lib, commands)
                continue
            asm = disassemble(lib)
            assert "(bad)" not in asm, (index, cpu)
            vector = "vcvtdq2ps" in asm and ("vptest" in asm or "kortestw" in asm)
            if cpu == "x86-64-v4" and index < len(variants):
                assert "zmm" in asm and "kortestw" in asm and "vextracti64x4" in asm
            if cpu != "native":
                assert vector == (cpu != "generic" and index < len(variants)), (index, cpu)
            if cpu in ("native", "generic"):
                assert run_driver(driver, lib, commands) == expected, (index, cpu)
    print(f"Matched {len(widths)*(len(variants)+len(rejected))} escape-loop results and memory hashes per mode")


def check(args, root):
    fixture = Path('tests/fixtures/aot') / 'image_filter.wat'
    source = root / 'driver.c'
    source.write_text(DRIVER_C)
    driver = root / 'driver'
    subprocess.run(['cc', '-O2', source, '-ldl', '-o', driver], check=True)
    check_escape(args, root, driver)
    check_parallel(args, root, driver)
    check_export_calls(args, root, driver)
    check_float_mode(args, root)
    check_packed_loop(args, root, driver)
    check_scalar_calls(args, root, driver)
    check_constant_division(args, root, driver)
    check_copy_forwarding(args, root, driver)
    check_float_fields(args, root, driver)
    check_field_guards(args, root, driver)
    check_leaf_frames(args, root, driver)
    check_repeated_guards(args, root, driver)
    check_heap(args, root, driver)
    check_axpy(args, root, driver)
    check_loop_stride(args, root, driver)
    check_post_scans(args, root, driver)
    widths = [*range(132), 255, 256, 257, 1024, 4096, 4097, 65536]
    commands = ''.join(f'run {n:x}\n' for n in widths)
    cases = [(0, 4096, 0, 3), (9, 400, 7, 2), (400, 7, 1, 7),
             (0, 64, 0, 3), (19, 19, 2, 3), (0, 65470, 0, 3),
             (65470, 0, 1, 3), (0, 256, 1, 0), (0, 256, 0, 1000)]
    # Count matches after the filter. Fusing this as a plain sum would
    # produce the wrong result. Also exercise the commuted addition.
    counts = {(0, 4096, 0, 2): 10, (9, 400, 7, 3): 255, (0, 65470, 0, 2): 0,
              (0, 256, 1, 3): 256, (0, 256, 0, 2): -1}
    cases.extend(counts)
    for case in cases:
        wat = root / "byte.wat"
        wasm = root / "byte.wasm"
        text = variant(fixture.read_text(), *case)
        if case[2] == 7:
            # Exercise the commuted addition with nonzero start and offset.
            load = f"(i32.load8_u offset={case[1]} (local.get $i))"
            original = f"(i32.add (local.get $sum)\n                   {load})"
            assert original in text
            text = text.replace(original, f"(i32.add {load} (local.get $sum))")
        if case in counts:
            load = f"(i32.load8_u offset={case[1]} (local.get $i))"
            assert text.count(load) == 1
            text = text.replace(load, f"(i32.eq {load} (i32.const {counts[case]}))")
        wat.write_text(text)
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        for cpu in ("bootstrap", "native", "generic", "x86-64-v3", "x86-64-v4"):
            library = root / (cpu + ".so")
            cmd = [args.bootstrap] if cpu == "bootstrap" else [args.compiler, "--target-cpu", cpu]
            subprocess.run([cmd[0], wasm, "--backend", "x64", "--cdylib", *cmd[1:], "-o", library], check=True)
            if cpu != "bootstrap":
                asm = disassemble(library)
                if cpu == "native":
                    can_run_v3 = "vpsadbw" in asm
                elif cpu == "generic":
                    assert "vpsadbw" not in asm and "vpmulhuw" not in asm
                else:
                    filtered = case[0] != case[1] and case[3] in (2, 3, 7)
                    count = case in counts and 0 <= counts[case] <= 255
                    assert ("vpcmpeqb" in asm) == count, case
                    assert ("vpsadbw" in asm) == (case not in counts or count), case
                    if cpu == "x86-64-v4":
                        assert ("vpmovwb" in asm) == filtered, case
                        continue  # Native already covers v4 on supported CPUs.
                    assert "zmm" not in asm and ("vpackuswb" in asm) == filtered, case
                    if not can_run_v3:
                        continue
            lines = run_driver(driver, library, commands)
            assert len(lines) == len(widths)
            if cpu == "bootstrap":
                expected = lines
            else:
                for left, right in zip(expected, lines):
                    assert left == right, (case, cpu, left, right)
    print(f"Matched {len(widths)*len(cases)} byte-loop results, traps and memory hashes per CPU profile")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--bootstrap", type=Path, required=True)
    with tempfile.TemporaryDirectory() as temp:
        check(parser.parse_args(), Path(temp))

#!/usr/bin/env python3
"""Compare heap repairs, byte loops, scalar tails and trap side effects on the cdylib ABI."""

import argparse
from pathlib import Path
import subprocess
import tempfile

from check_x64_sparse import DRIVER_C, run_driver, sec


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
                asm = subprocess.check_output(["objdump", "-d", library], text=True)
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
      (memory (export "memory") 1)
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
      (func $after))
    """
    wasm = root / 'workers.wasm'
    wat = root / 'workers.wat'
    commands = "invoke 0\ninvoke fffc\ninvoke fffd\nrecur 100\nrecur 7fffffff\ninvoke 7\n"
    # Call a late and the first compatible function, a hole, mismatching
    # references below and above its range, then null and a valid target.
    commands += "".join(f"pick {i}\n" for i in (0, 1, 2, 3, 4, 5, 0))
    for valid in (True, False):
        wat.write_text(text if valid else text.replace('(i32.const 37)', '(f32.const 37)'))
        subprocess.run(["wat2wasm", wat, "--no-check", "-o", wasm], check=True)
        with wasm.open('ab') as stream:
            stream.write(sec(0, bytes(131072)))
        for jobs in (1, 2, 0):
            library = root / f"workers{jobs}.so"
            result = subprocess.run([args.compiler, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                                     "-o", library], text=True, capture_output=True, timeout=30)
            if valid:
                assert result.returncode == 0, result.stderr
                rows = run_driver(driver, library, commands)
                assert len(rows) == 13 and "tr=2 " in rows[2] and "tr=8 " in rows[4], rows
                assert all("rc=0 " in rows[i] for i in (5, 6, 7, 12)), rows
                assert all("tr=4 " in rows[i] for i in (8, 9, 10, 11)), rows
            else:
                assert result.returncode == 1 and 'operand type mismatch' in result.stderr, result.stderr
                rows = result.stderr
            if jobs == 1:
                expected = rows
            else:
                assert rows == expected, (jobs, rows, expected)
    print("Parallel library calls, vector globals, stack and memory traps, recovery and invalid input matched")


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
    asm = subprocess.check_output(["objdump", "-d", library], text=True)
    loop = asm.split("$0x2f,", 1)[1].split("$0xfde8,", 1)
    assert len(loop) == 2 and "call" in loop[0] and "(%rbp)" not in loop[0], loop[0]
    print("Single-use stride stayed in a register across the x64 loop")


def check(args, root):
    fixture = Path('tests/fixtures/aot') / 'image_filter.wat'
    source = root / 'driver.c'
    source.write_text(DRIVER_C)
    driver = root / 'driver'
    subprocess.run(['cc', '-O2', source, '-ldl', '-o', driver], check=True)
    check_parallel(args, root, driver)
    check_heap(args, root, driver)
    check_loop_stride(args, root, driver)
    widths = [*range(132), 255, 256, 257, 1024, 4096, 4097, 65536]
    commands = ''.join(f'run {n:x}\n' for n in widths)
    cases = [(0, 4096, 0, 3), (9, 400, 7, 2), (400, 7, 1, 7),
             (0, 64, 0, 3), (19, 19, 2, 3), (0, 65470, 0, 3),
             (65470, 0, 1, 3), (0, 256, 1, 0), (0, 256, 0, 1000)]
    for case in cases:
        wat = root / "byte.wat"
        wasm = root / "byte.wasm"
        wat.write_text(variant(fixture.read_text(), *case))
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        for cpu in ("bootstrap", "native", "generic", "x86-64-v4"):
            library = root / (cpu + ".so")
            cmd = [args.bootstrap] if cpu == "bootstrap" else [args.compiler, "--target-cpu", cpu]
            subprocess.run([cmd[0], wasm, "--backend", "x64", "--cdylib", *cmd[1:], "-o", library], check=True)
            if cpu != "bootstrap":
                asm = subprocess.check_output(["objdump", "-d", library], text=True)
                if cpu == "x86-64-v4":
                    assert "vpsadbw" in asm, case
                    assert ("vpmovwb" in asm) == (case[0] != case[1] and case[3] in (2, 3, 7)), case
                    continue  # Execute via native only where the CPU and OS support v4.
                if cpu == "generic":
                    assert "vpsadbw" not in asm and "vpmovwb" not in asm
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

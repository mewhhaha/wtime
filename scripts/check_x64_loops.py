#!/usr/bin/env python3
"""Check x64 library calls, numeric loops, scalar tails and trap side effects."""

import argparse
from pathlib import Path
import re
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
    wat, wasm = root / "calls.wat", root / "calls.wasm"
    wat.write_text("(module" + "".join(functions) + ")")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    # Force worker compilation without changing any guest instructions.
    with wasm.open("ab") as stream:
        stream.write(sec(0, bytes(131072)))
    for name, jobs, cpu in (("bootstrap", 1, "generic"), ("serial", 1, "generic"),
                            ("parallel", 2, "generic"), ("native", 4, "native")):
        tool = args.bootstrap if name == "bootstrap" else args.compiler
        library = root / f"calls-{name}.so"
        subprocess.run([tool, wasm, "--backend", "x64", "--cdylib", "--jobs", str(jobs),
                        "--target-cpu", cpu, "-o", library], check=True)
        if name != "bootstrap":
            asm = subprocess.check_output(["objdump", "-d", library], text=True)
            # The masks occur only in the inlined select. Ordinary calls
            # use ucomis and cmov, so scalar fallback alone cannot pass.
            assert "cmpltss" in asm and "cmplesd" in asm, name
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
            assert all("rc=0 " not in rows[i] for i in (0, 1, 3))
            assert all("rc=0 " in row for row in [rows[2], *rows[4:]])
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
            asm = subprocess.check_output(["objdump", "-d", "--no-show-raw-insn", lib], text=True)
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
        asm = subprocess.check_output(["objdump", "-d", library], text=True)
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


def check(args, root):
    fixture = Path('tests/fixtures/aot') / 'image_filter.wat'
    source = root / 'driver.c'
    source.write_text(DRIVER_C)
    driver = root / 'driver'
    subprocess.run(['cc', '-O2', source, '-ldl', '-o', driver], check=True)
    check_parallel(args, root, driver)
    check_scalar_calls(args, root, driver)
    check_field_guards(args, root, driver)
    check_leaf_frames(args, root, driver)
    check_repeated_guards(args, root, driver)
    check_heap(args, root, driver)
    check_axpy(args, root, driver)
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

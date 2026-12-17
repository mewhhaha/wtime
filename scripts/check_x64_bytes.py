#!/usr/bin/env python3
"""Compare byte loops, their scalar tails and trap side effects on the cdylib ABI."""

import argparse
from pathlib import Path
import subprocess
import tempfile

from check_x64_sparse import DRIVER_C, run_driver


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


def check(args, root):
    fixture = args.reference / 'tools/wtime-aot/fixtures/image_filter.wat'
    source = root / 'driver.c'
    source.write_text(DRIVER_C)
    driver = root / 'driver'
    subprocess.run(['cc', '-O2', source, '-ldl', '-o', driver], check=True)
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
        for cpu in ("oracle", "native", "generic", "x86-64-v4"):
            library = root / (cpu + ".so")
            cmd = [args.oracle] if cpu == "oracle" else [args.compiler, "--target-cpu", cpu]
            subprocess.run([cmd[0], wasm, "--backend", "x64", "--cdylib", *cmd[1:], "-o", library], check=True)
            if cpu != "oracle":
                asm = subprocess.check_output(["objdump", "-d", library], text=True)
                if cpu == "x86-64-v4":
                    assert "vpsadbw" in asm, case
                    assert ("vpmovwb" in asm) == (case[0] != case[1] and case[3] in (2, 3, 7)), case
                    continue  # Execute via native only where the CPU and OS support v4.
                if cpu == "generic":
                    assert "vpsadbw" not in asm and "vpmovwb" not in asm
            lines = run_driver(driver, library, commands)
            assert len(lines) == len(widths)
            if cpu == "oracle":
                expected = lines
            else:
                for left, right in zip(expected, lines):
                    assert left == right, (case, cpu, left, right)
    print(f"Matched {len(widths)*len(cases)} byte-loop results, traps and memory hashes per CPU profile")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--reference", type=Path, required=True)
    with tempfile.TemporaryDirectory() as temp:
        check(parser.parse_args(), Path(temp))

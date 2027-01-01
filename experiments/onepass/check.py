#!/usr/bin/env python3
"""Compares random programs built by onepass and by wtime-aot.

check.py [--kind module|distant|checked|loops|leaves|calls|straight|updates|throws|vectors|arrays|offsets|pieces|signatures] [--first SEED] [--count N] [--functions N]
Needs wat2wasm (for throws, vectors and arrays wasm-tools) and wtime-aot in PATH, and build/onepass from build.sh.
The programs come from here and from three of the scripts of wtime. The checked ones trap,
and run again after each trap from the next function on.
"""
import argparse
import os
import random
import re
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "../../scripts"))
import check_x64_optimize as programs
import check_x64_signatures as signatures
import check_x64_straight as straight
sys.path.insert(0, HERE)
import calls
import leaves
import throws
import vectors
import arrays
import offsets
import pieces
import updates
import loops


def without_shuffles(text):
    # i8x16.shuffle is not supported here.
    return re.sub(
        r"\(i64x2\.extract_lane 0 \(i8x16\.shuffle [\d ]+ \((local\.get \$r\d+)\) \(local\.get \$r\d+\)\)\)",
        r"(i64.xor (i64x2.extract_lane 0 (\1)) (i64.rotl (i64x2.extract_lane 1 (\1)) (i64.const 7)))",
        text,
    )


def run(program, skip):
    try:
        done = subprocess.run([program] + ["x"] * skip, capture_output=True, timeout=5)
        return done.returncode, done.stdout
    except subprocess.TimeoutExpired:
        return "timeout", b""


def compare(work, checked, functions, marked):
    skip = 0
    while True:
        want, got = run(work + "/wtime", skip), run(work + "/onepass", skip)
        if want != got:
            return f"differs after skipping {skip} functions: exit {want[0]} and {got[0]}"
        if not checked or want[0] == 0:
            return None
        out = want[1].split()
        if marked:
            skip = max(int(x) for x in out if x.startswith(b"1000000")) - 1000000000 + 1
            if skip >= 3 * functions:
                return None
            continue
        skip = int(out[-1 if len(out) % 3 == 1 else -3]) + 1
        if skip >= 3 * functions:
            return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kind", choices=["module", "distant", "checked", "loops", "leaves", "calls", "straight", "updates", "throws", "vectors", "arrays", "offsets", "pieces", "signatures"], default="module")
    parser.add_argument("--first", type=int, default=0)
    parser.add_argument("--count", type=int, default=50)
    parser.add_argument("--functions", type=int, default=6)
    args = parser.parse_args()
    bad = 0
    with tempfile.TemporaryDirectory() as work:
        for seed in range(args.first, args.first + args.count):
            rng = random.Random(seed)
            if args.kind == "checked":
                text = without_shuffles(programs.checked(rng, args.functions, seed % 3 != 0))
            elif args.kind == "loops":
                text = loops.module(rng, args.functions)
            elif args.kind == "leaves":
                text = leaves.module(rng, args.functions)
            elif args.kind == "calls":
                text = calls.module(rng, args.functions)
            elif args.kind == "updates":
                text = updates.module(rng, args.functions)
            elif args.kind == "throws":
                text = throws.module(rng, args.functions)
            elif args.kind == "vectors":
                text = vectors.module(rng, args.functions)
            elif args.kind == "arrays":
                text = arrays.module(rng, args.functions)
            elif args.kind == "offsets":
                text = offsets.module(rng, args.functions)
            elif args.kind == "pieces":
                text = pieces.module(rng, args.functions)
            elif args.kind == "signatures":
                text = signatures.module(rng)
            elif args.kind == "straight":
                text = straight.module(rng, args.functions)
            else:
                text = programs.module(rng, args.functions)
                if args.kind == "distant":
                    text = programs.distant(rng, text)
            with open(work + "/program.wat", "w") as file:
                file.write(text)
            wasm = work + "/program.wasm"
            assemble = ["wasm-tools", "parse"] if args.kind in ("throws", "vectors", "arrays") else ["wat2wasm", "--enable-memory64"]
            subprocess.run([*assemble, file.name, "-o", wasm], check=True)
            subprocess.run(["wtime-aot", wasm, "--opt-size", "-o", work + "/wtime"], check=True)
            jobs = "1" if seed % 4 else "3"
            built = subprocess.run([HERE + "/build/onepass", wasm, "-o", work + "/onepass", "--jobs", jobs])
            fault = "does not compile" if built.returncode else compare(work, args.kind in ("checked", "pieces"), args.functions, args.kind == "pieces")
            if fault:
                bad += 1
                print(f"{args.kind} {seed}: {fault}")
    print(f"{args.count - bad} of {args.count} programs agree")
    sys.exit(bad != 0)


main()

#!/usr/bin/env python3
"""Compare Rust and Goose control maps across module handles and executions."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


PROBE = r"""
use wtime_runtime::*;
fn main() {
    for fuel in [Some(64), None] {
        let mut cfg = Config::default();
        cfg.limits.fuel = fuel;
        let engine = Engine::new(cfg).unwrap();
        for (index,path) in std::env::args_os().skip(1).enumerate() {
            if index == 0 && fuel.is_none() { continue; }
            let bytes = std::fs::read(path).unwrap();
            let m = engine.compile(&bytes).unwrap();
            let copy = m.clone();
            assert_eq!(copy.lowered_control_bytes(),0);
            let plan = copy.function_plan_bytes();
            let mut s = Store::new(&engine);
            let i = Linker::new(&engine).instantiate(&mut s,&m).unwrap();
            let External::Func(f) = i.export(&s,"f").unwrap() else { panic!() };
            print!("{} {} {}",index,m.source_bytes(),m.lowered_control_bytes());
            for _ in 0..2 {
                let r = s.invoke(f,&[]);
                if index==0 { assert_eq!(r.unwrap_err().kind,ErrorKind::ResourceLimit); }
                else { assert!(matches!(r.unwrap(),RunOutcome::Returned(_))); }
                assert_eq!(copy.lowered_control_bytes(),m.lowered_control_bytes());
                print!(" {}",copy.lowered_control_bytes());
            }
            assert_eq!(plan,m.function_plan_bytes());
            println!(" {}",plan);
        }
    }
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    reference = args.reference.resolve()
    root = reference / "crates/wtime-runtime"
    encoder = reference / "target/debug/wtime-conformance"
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--", "t044_retained_"],
                                    cwd=root, text=True)
    if "test result: ok. 1 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        cases = []
        for i, body in enumerate([
            '(func (export "f") (loop (br 0)))',
            '(func (export "f") (result i32) i32.const 5)',
            '(func (export "f") (block (br 0)))',
            '(func (export "f") (loop nop))',
            '(func (export "f") i32.const 0 if nop else nop end)',
            '(func (export "f") block loop nop end end) (func block nop end)',
            '(func (export "f") call 1) (func block nop end)',
            '(func (export "f") call 1) (func (loop nop))',
            '(func (export "f") i32.const 1 if return end loop nop end)',
            '(func (export "f") return block nop end)',
            '(func (export "f") nop) (global i32 (i32.const 42))',
            '(func (export "f") i32.const 0 if call 1 end) (func block nop end)',
            '(func (export "f") i32.const 1 if call 1 end) (func block nop end)',
            '(func (export "f") return loop nop end)',
            '(func (export "f") try_table nop end)',
            '(func (export "f") call 1) (func call 2 block nop end) (func loop nop end)',
            '(func (export "f") block br 0 call 1 end) (func loop nop end)',
            '(func (export "f") i32.const 1 if nop else call 1 end) (func loop nop end)',
            '(func (export "f") block nop end) (func (loop nop)) (start 1)',
        ]):
            wat = tmp / f"{i}.wat"
            wasm = wat.with_suffix(".wasm")
            wat.write_text(f"(module {body})")
            subprocess.run([encoder, "encode", wat, "-o", wasm], check=True)
            cases.append(wasm)
        # Exercise the original T044 bytes through public invocation. Fuel
        # terminates its infinite loop after the first control lookup.
        t044 = bytes.fromhex("0061736d01000000 010401600000 03020100 07050101660000 0a0901070003400c000b0b")
        if cases[0].read_bytes() != t044:
            raise AssertionError("T044 input changed")
        probe = compile_probe(root, tmp, PROBE, all_features=False)
        rust = subprocess.check_output([probe, *cases], text=True, timeout=30).splitlines()
        exe = build_test(tmp, "control_maps", build.find_goosew(args.goosew),
                         build.find_prev_wtime_aot(args.wtime_aot))
        goose = subprocess.check_output([exe, "--allow-files", tmp, "--", *cases],
                                        text=True, timeout=30).splitlines()
        if len(rust) != 2 * len(cases) - 1 or len(rust) != len(goose):
            raise AssertionError(f"{len(cases)} modules, {len(rust)} Rust and {len(goose)} Goose results")
        failures = [f"row {i}: Rust {r} | Goose {g}"
                    for i, (r, g) in enumerate(zip(rust, goose, strict=True)) if r != g]
        if failures:
            raise AssertionError("\n".join(failures))
        print(f"T044 passed and {len(rust)} module retention comparisons matched")


if __name__ == "__main__":
    main()

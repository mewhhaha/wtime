#!/usr/bin/env python3
"""Compare Store-local diagnostic event snapshots with Rust Decoded."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


PROBE = r"""
use wtime_runtime::*;
fn main() {
    for fuel in [None, Some(2), Some(64)] {
        let mut cfg = Config::default();
        cfg.limits.fuel = fuel;
        let engine = Engine::new(cfg).unwrap();
        let mut host = Store::new(&engine);
        let ty = FuncType::new(vec![ValType::I32], vec![ValType::I32]);
        let id = host.create_host_func(ty,|args| Ok(args.to_vec())).unwrap();
        host.reset_performance_counters();
        host.invoke(id,&[Value::I32(42)]).unwrap();
        let c = host.performance_counters();
        assert_eq!((c.root_snapshot_allocations,c.frame_entries,c.source_dispatches),(1,0,0));
        for path in std::env::args_os().skip(1) {
            let bytes = std::fs::read(path).unwrap();
            let module = engine.compile(&bytes).unwrap();
            let mut s = Store::new(&engine);
            let i = Linker::new(&engine).instantiate(&mut s,&module).unwrap();
            let External::Func(f) = i.export(&s,"run").unwrap() else { panic!() };
            s.reset_performance_counters();
            for a in [0,1] {
                let r = s.invoke(f,&[Value::I32(a)]);
                match r {
                    Ok(RunOutcome::Returned(values)) => {
                        let [Value::I32(v)] = values.as_slice() else { panic!() };
                        print!("{} ", v);
                    }
                    Err(e) => print!("{:?} ",e.kind),
                    _ => panic!(),
                }
                println!("{}",s.performance_counters().to_json());
            }
            s.reset_performance_counters();
            assert_eq!(s.performance_counters(),CounterSnapshot::default());
        }
    }
}
"""


def fixtures(tmp, encoder):
    header = bytes.fromhex("0061736d01000000 01060160017f017f 03020100")
    export = bytes.fromhex("0707010372756e0000")
    # Use the exact P006 inputs, including their original section layout.
    cases = []
    for name, raw in [
        ("p006-add", header + export + bytes.fromhex("0a09010700200041016a0b")),
        ("p006-load", header + bytes.fromhex("0503010001") + export + bytes.fromhex("0a0901070020002802000b")),
    ]:
        path = tmp / f"{name}.wasm"
        path.write_bytes(raw)
        cases.append(path)
    for name, decl, body in [
        ("empty", "", "i32.const 0"),
        ("return", "", "local.get 0 return"),
        ("branch", "", "local.get 0 br 0"),
        ("block", "", "block (result i32) local.get 0 end"),
        ("if", "", "local.get 0 if (result i32) i32.const 1 else i32.const 2 end"),
        ("trap", "", "unreachable"),
        ("table", "", "local.get 0 local.get 0 br_table 0 0 0"),
        ("select", "", "i32.const 1 i32.const 2 local.get 0 select (result i32)"),
        ("call", "(func (param i32) (result i32) local.get 0)", "local.get 0 call 0"),
        ("no-args", "(func (result i32) i32.const 4)", "call 0"),
        ("load-oob", "(memory 1)", "i32.const 65533 i32.load"),
        ("store", "(memory 1)", "i32.const 0 local.get 0 i32.store i32.const 0 i32.load"),
        ("v128", "(memory 1)", "local.get 0 v128.load i32x4.extract_lane 0"),
        ("fill", "(memory 2)", "local.get 0 i32.const 7 i32.const 65537 memory.fill local.get 0 i32.load8_u"),
        ("copy", "(memory 2)", "local.get 0 i32.const 4 i32.const 65537 memory.copy local.get 0"),
        ("table-copy", "(table 4098 funcref) (table 4098 funcref)",
         "local.get 0 i32.const 0 i32.const 4097 table.copy 1 0 local.get 0"),
        ("try", "", "try_table nop end local.get 0"),
        ("catch", "", "block try_table (catch_all 0) nop end end local.get 0"),
        ("constant", "", "v128.const i32x4 1 2 3 4 i32x4.extract_lane 1"),
        ("simd-oob", "(memory 1)", "i32.const 65532 v128.load i32x4.extract_lane 0"),
        ("multi", "(func (param i32) (result i32) local.get 0)", "local.get 0 call 0 call 0"),
        ("tail", "(func (param i32) (result i32) local.get 0)", "local.get 0 return_call 0"),
        ("result-loop", "", "loop (result i32) local.get 0 end"),
        ("ref-test", "", "local.get 0 ref.i31 ref.test (ref i31)"),
        ("loop", "", "loop i32.const 0 br_if 0 end local.get 0"),
    ]:
        path = tmp / f"{name}.wasm"
        wat = path.with_suffix(".wat")
        wat.write_text(f'(module {decl} (func (export "run") (param i32) (result i32) {body}))')
        subprocess.run([encoder, "encode", wat, "-o", path], check=True)
        cases.append(path)
    return cases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    reference = args.reference.resolve()
    root = reference / "crates/wtime-runtime"
    tests = subprocess.check_output(["cargo", "test", "--locked", "--all-features", "--lib",
                                     "--", "perf::tests::p006_"], cwd=root, text=True)
    if "test result: ok. 3 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        cases = fixtures(tmp, reference / "target/debug/wtime-conformance")
        probe = compile_probe(root, tmp, PROBE)
        rust = subprocess.check_output([probe, *cases], text=True, timeout=30).splitlines()
        exe = build_test(tmp, "counters", build.find_goosew(args.goosew),
                         build.find_prev_wtime_aot(args.wtime_aot))
        goose = subprocess.check_output([exe, "--allow-files", tmp, "--", *cases],
                                        text=True, timeout=30).splitlines()
        if len(rust) != len(cases) * 6 or len(rust) != len(goose):
            raise AssertionError(f"{len(cases)} modules, {len(rust)} Rust and {len(goose)} Goose results")
        failures = []
        for i, (r, g) in enumerate(zip(rust, goose, strict=True)):
            if r == g:
                continue
            rv, rjson = r.split(" ", 1)
            gv, gjson = g.split(" ", 1)
            a, b = json.loads(rjson), json.loads(gjson)
            delta = {k: (a.get(k), b.get(k)) for k in a.keys() | b.keys() if a.get(k) != b.get(k)}
            fuel, case = divmod(i // 2, len(cases))
            failures.append(f"{cases[case].stem} fuel={('none', 2, 64)[fuel]} arg={i%2} "
                            f"Rust {rv} Goose {gv} {delta or 'JSON format differs'}")
        if failures:
            raise AssertionError(f"{len(failures)} mismatches\n" + "\n".join(failures[:20]))
        print(f"3 P006 tests passed and {len(rust)} results and counter snapshots matched")


if __name__ == "__main__":
    main()

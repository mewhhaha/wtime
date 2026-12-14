#!/usr/bin/env python3
"""Compare failed starts, observable rollback budgets and original binary fixtures."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


def fixture_code(source):
    """Reuse the locked tests' Wasm constructors and verify the checked-in copies."""
    private = source.split("fn failed_instantiation_pre_escape_", 1)[1]
    code = ["fn leb(" + private.split("fn leb(", 1)[1].split("// Populate store", 1)[0]]
    code.append("let mut failing =" + private.split("let mut failing =", 1)[1].split("let failing_mod =", 1)[0])
    for name, prefix, variables in [
        ("continuation", "failed_start_escaping_continuation_", ["prov", "mod2"]),
        ("exception", "failed_start_escaping_exnref_", ["prov", "mod2"]),
        ("passive", "failed_start_escaping_via_passive_", ["prov", "mod2"]),
        ("callback", "failed_start_escaping_via_active_", ["outer_bytes", "mod2_bytes"]),
        ("extern", "extern_convert_any_gc_", ["wasm"]),
    ]:
        body = source.split("fn " + prefix, 1)[1].split("#[test]", 1)[0]
        for part, var in zip(["provider", "start"], variables):
            start = body.index("let mut " + var + " =")
            end = body.rindex("let ", start, body.index(f"engine.compile(&{var})"))
            code.append(body[start:end])
            code.append(f'assert_eq!({var}, std::fs::read("tests/fixtures/rollback/{name}-{part}.wasm").unwrap());')
    return "\n".join(code)


PROBE = r"""
use wtime_runtime::*;
fn main() {
    // constructors
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let e = Linker::new(&engine).instantiate(&mut store, &engine.compile(&failing).unwrap()).unwrap_err();
    println!("TrapCode.{:?} {}", e.trap_code.unwrap(), e.message);
    let roots = std::fs::read(std::env::args_os().nth(1).unwrap()).unwrap();
    let suspend = std::fs::read("tests/fixtures/continuations/unhandled.wasm").unwrap();
    let start = [0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,5,3,1,0,1,8,1,0,10,5,1,3,0,0,11];
    for work in 0..=10 {
        let mut cfg = Config::default();
        cfg.limits.max_gc_mark_work = work;
        cfg.limits.max_store_memory_bytes = 65536 + 8192;
        let engine = Engine::new(cfg).unwrap();
        let linker = Linker::new(&engine);
        let start = engine.compile(&start).unwrap();
        let roots = engine.compile(&roots).unwrap();
        let suspend = engine.compile(&suspend).unwrap();
        for case in 0..=12 {
            let mut s = Store::new(&engine);
            let mut tokens = Vec::new();
            let mut objects = Vec::new();
            match case {
                0 => (),
                1 => for _ in 0..3 {
                    s.create_global(GlobalType {value:ValType::I32,mutable:false},Value::I32(1)).unwrap();
                },
                2 => {
                    let tag = s.create_tag(FuncType::new(vec![ValType::I32],vec![])).unwrap();
                    s.create_exception(tag,&[Value::I32(42)]).unwrap();
                }
                3 => { s.create_extern_ref(17).unwrap(); }
                4..=8 => {
                    let i = linker.instantiate(&mut s,&roots).unwrap();
                    let name = if case == 4 { "leaf" } else { "pair" };
                    let External::Func(f) = i.export(&s,name).unwrap() else { panic!() };
                    let RunOutcome::Returned(values) = s.invoke(f,&[]).unwrap() else { panic!() };
                    let v = values[0];
                    let Value::Ref(RefValue::Gc(r)) = v else { panic!() };
                    if case == 6 { objects.push(s.root(r).unwrap()); s.release_published(&values); }
                    if case == 7 { objects.push(s.root(r).unwrap()); }
                    if case == 8 && work > 0 { tokens.push(s.root_value(v).unwrap()); }
                }
                9 | 10 => {
                    let (module, name) = if case == 9 { (&suspend,"run") } else { (&roots,"park") };
                    let i = linker.instantiate(&mut s,module).unwrap();
                    let External::Func(f) = i.export(&s,name).unwrap() else { panic!() };
                    assert!(matches!(s.invoke(f,&[]).unwrap(),RunOutcome::Suspended { .. }));
                }
                11 => {
                    let engine = engine.clone();
                    let module = start.clone();
                    let f = s.create_host_func_with_caller(
                        FuncType::new(vec![ValType::I32,ValType::I32],vec![]),
                        move |caller,_| {
                            let e = Linker::new(&engine).instantiate(caller.store(),&module).unwrap_err();
                            assert_eq!(e.kind,ErrorKind::Trap);
                            Ok(vec![])
                        }).unwrap();
                    s.invoke(f,&[Value::I32(1),Value::I32(2)]).unwrap();
                }
                12 => {
                    if work > 0 { tokens.push(s.root_value(Value::I32(7)).unwrap()); }
                    s.create_extern_ref(17).unwrap();
                }
                _ => unreachable!(),
            }
            if case != 11 {
                let e = linker.instantiate(&mut s,&start).unwrap_err();
                assert_eq!(e.kind,ErrorKind::Trap);
            }
            let result = s.create_memory(MemoryType {limits:Limits::new(1,None),..Default::default()});
            match result {
                Ok(_) => println!("{case} {work} ok"),
                Err(e) => println!("{case} {work} {:?} {}",e.kind,e.message),
            }
        }
    }
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-conformance"))
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    filters = ["t043_start_", "t043_earlier_", "t043_failed_", "failed_instantiation_",
               "failed_start_escaping_", "extern_convert_any_gc_object_survives_collect"]
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--", *filters], cwd=root, text=True)
    if "test result: ok. 10 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        growth, roots = tmp / "growth.wasm", tmp / "roots.wasm"
        for path in (growth, roots):
            subprocess.run([args.runner, "encode", f"tests/fixtures/rollback/{path.stem}.wat", "-o", path], check=True)
        src = fixture_code((root / "src/lib.rs").read_text())
        probe = compile_probe(root, tmp, PROBE.replace("// constructors", src), all_features=False)
        rust = subprocess.check_output([probe, roots], text=True, timeout=30).splitlines()
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        exe = build_test(tmp, "rollback", goosew, bootstrap)
        goose = subprocess.check_output([exe, "--allow-files", "/", "--", growth, roots],
                                        text=True, timeout=30).splitlines()
        errors = [(r, g) for r, g in zip(rust, goose, strict=True) if r != g]
        if errors:
            raise AssertionError(f"{len(errors)}/{len(rust)} mismatches: {errors}")
        print(f"10 Rust controls passed, 9 binary fixtures and {len(rust)} rollback results matched")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Compare structured guest trap frames and complete diagnostics across host reentry."""
import argparse
import difflib
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


PROBE = r"""
use wtime_runtime::*;
fn run(s: &mut Store, inst: Instance, name: &str) -> Error {
    let External::Func(f) = inst.export(s,name).unwrap() else { panic!() };
    s.invoke(f,&[]).unwrap_err()
}
fn report(e: Error) {
    println!("TrapCode.{:?} {}\n{}",e.trap_code.unwrap_or(TrapCode::Other),e.backtrace().len(),e);
}
fn main() {
    let (named,callee,caller,bad) = inputs();
    let after = wasm_module(&[
        section(1,&[1,0x60,0,1,0x7f]),
        section(2,&[1,3,b'e',b'n',b'v',2,b'c',b'b',0,0]),
        section(3,&[1,0]),
        section(7,&[1,5,b'o',b'u',b't',b'e',b'r',0,1]),
        section(10,&[1,6,0,0x10,0,0x1a,0,0x0b]),
    ]);
    for (name,bytes) in [("named",&named),("callee",&callee),("caller",&caller),("bad",&bad),("after",&after)] {
        std::fs::write(name,bytes).unwrap();
    }
    for fuel in [None,Some(1)] {
        let mut cfg = Config::default();
        cfg.limits.fuel = fuel;
        let e = Engine::new(cfg).unwrap();
        let mut s = Store::new(&e);
        let i = Linker::new(&e).instantiate(&mut s,&e.compile(&named).unwrap()).unwrap();
        let entry = run(&mut s,i,"entry");
        if fuel.is_none() {
            let tail = run(&mut s,i,"tail_entry");
            report(entry);
            report(tail);
        } else { report(entry); }
    }
    let e = Engine::new(Config::default()).unwrap();
    let mut s = Store::new(&e);
    let load = |s: &mut Store, b: &[u8]| Linker::new(&e).instantiate(s,&e.compile(b).unwrap()).unwrap();
    let i = load(&mut s,&callee);
    let External::Func(leaf) = i.export(&s,"leaf").unwrap() else { panic!() };
    let outer = e.compile(&caller).unwrap();
    let mut direct = Linker::new(&e);
    direct.define("env","cb",External::Func(leaf)).unwrap();
    let j = direct.instantiate(&mut s,&outer).unwrap();
    report(run(&mut s,j,"outer"));
    let bad_module = e.compile(&bad).unwrap();
    for mode in 0..5 {
        let bad_module = bad_module.clone();
        let engine = e.clone();
        let host = s.create_host_func_with_caller(FuncType::new(vec![],vec![ValType::I32]),move |caller,_| {
            let store = caller.store();
            let inner = store.invoke(leaf,&[]).unwrap_err();
            if mode == 1 { return Ok(vec![Value::I32(42)]); }
            if mode == 2 {
                let b = Linker::new(&engine).instantiate(store,&bad_module)?;
                let _ = run(store,b,"trap");
            }
            if mode == 3 { return Err(Error::trap(TrapCode::Unreachable,"new host trap")); }
            Err(inner)
        }).unwrap();
        let mut l = Linker::new(&e);
        l.define("env","cb",External::Func(host)).unwrap();
        let m = if mode == 1 { e.compile(&after).unwrap() } else { outer.clone() };
        let j = l.instantiate(&mut s,&m).unwrap();
        report(run(&mut s,j,"outer"));
    }
    let bad_inst = load(&mut s,&bad);
    report(run(&mut s,bad_inst,"trap"));
}
"""


def fixtures(root):
    original = (root / "src/backtrace.rs").read_text()
    helpers = original[original.index("    fn leb_u32"):original.index("    #[test]")]
    # Keep the byte-building statements from the pinned Rust tests.
    pieces = [original.split("fn " + name, 1)[1].split("() {", 1)[1].split("let engine =", 1)[0]
              for name in ("trap_backtrace_captures_innermost", "trap_backtrace_spans_cross_instance",
                           "malformed_name_section_falls_back")]
    return (helpers + "fn inputs() -> (Vec<u8>,Vec<u8>,Vec<u8>,Vec<u8>) {\n"
            + pieces[0] + "let named = wasm;\n" + pieces[1] + pieces[2]
            + "(named,callee_wasm,caller_wasm,wasm)\n}\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "backtrace::tests::"],
                                    cwd=root, text=True)
    print(tests, end="")
    if "3 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError("unexpected number of backtrace tests")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        rust = compile_probe(root, tmp, fixtures(root) + PROBE, all_features=False)
        expected = subprocess.check_output([rust], cwd=tmp, text=True, timeout=30)
        goose = build_test(tmp, "backtraces", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        actual = subprocess.check_output([goose, "--allow-files", tmp, "--", tmp], text=True, timeout=30)
        if expected != actual:
            raise AssertionError("".join(difflib.unified_diff(expected.splitlines(True), actual.splitlines(True),
                                                              "Rust", "Goose")))
        print("Matched ten diagnostics with tail calls, host reentry, malformed names and fuel exhaustion")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Replay guest reference reflection, GC arena charges and exception lifetimes."""
import argparse
import difflib
import json
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import ROOT, build_test


PROBE = r"""
use wtime_runtime::*;
fn inspect(s: &Store, name: &str, value: Value) {
    use HeapType::*;
    print!("{name} ");
    match s.extern_identity(value) {
        Ok(Some(id)) => print!("{id}"),
        Ok(std::option::Option::None) => print!("-"),
        Err(e) => print!("{e}"),
    }
    for heap in [Func, Extern, Any, Eq, I31, Struct, Array, None, NoFunc, NoExtern,
                 Exn, NoExn, Cont, NoCont, Defined(TypeIdx(0)), ExactDefined(TypeIdx(0))] {
        match s.reference_matches(value,heap) {
            Ok(b) => print!(" {}", u8::from(b)),
            Err(e) => print!(" [{e}]"),
        }
    }
    println!();
}
fn run(s: &mut Store, i: Instance, name: &str, args: &[Value]) -> Result<Value> {
    let External::Func(f) = i.export(s,name)? else { panic!() };
    let RunOutcome::Returned(v) = s.invoke(f,args)? else { panic!() };
    assert_eq!(v.len(),1);
    Ok(v[0])
}
fn main() {
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let s = &mut store;
    let bytes = std::fs::read(std::env::args().nth(1).unwrap()).unwrap();
    let i = Linker::new(&engine).instantiate(s,&engine.compile(&bytes).unwrap()).unwrap();
    let foreign = Store::new(&engine);
    let External::Func(f) = i.export(s,"struct").unwrap() else { panic!() };
    let func = Value::Ref(RefValue::Func(f));
    let st = run(s,i,"struct",&[]).unwrap();
    let Value::Ref(RefValue::Gc(h)) = st else { panic!() };
    let root = s.root(h).unwrap();
    s.release_published(&[st]);
    assert_eq!(s.collect().unwrap().live,1);
    assert_eq!(root.reference(),h);
    assert_eq!(run(s,i,"read",&[st]).unwrap(),Value::I32(-1));
    let arr = run(s,i,"array",&[]).unwrap();
    assert_eq!(run(s,i,"index",&[arr,Value::I32(2)]).unwrap(),Value::I32(2));
    let bad = run(s,i,"index",&[arr,Value::I32(3)]).unwrap_err();
    println!("index {:?} TrapCode.{:?} {}",bad.kind,bad.trap_code.unwrap(),bad.message);
    for name in ["bad-set","bad-fill","bad-src","bad-dst","bad-init","bad-data","bad-elem",
                 "null-len","null-get","null-field","null-i31","null-desc","bad-cast"] {
        let args = if matches!(name,"bad-set"|"bad-fill"|"bad-src"|"bad-dst"|"bad-init"|"bad-data") {
            vec![arr]
        } else { vec![] };
        let e = run(s,i,name,&args).unwrap_err();
        println!("{name} {:?} TrapCode.{:?} {}",e.kind,e.trap_code.unwrap(),e.message);
    }
    assert_eq!(run(s,i,"index",&[arr,Value::I32(2)]).unwrap(),Value::I32(2));
    let v = run(s,i,"i31",&[]).unwrap();
    let token = s.root_value(Value::I32(-42)).unwrap();
    let clone = token.clone();
    drop(token);
    assert_eq!(clone.value(),Value::I32(-42));
    drop(clone);
    assert_eq!(run(s,i,"signed",&[v]).unwrap(),Value::I32(-1));
    assert_eq!(run(s,i,"unsigned",&[v]).unwrap(),Value::I32(i32::MAX));
    let ext = s.create_extern_ref(37).unwrap();
    let internal = run(s,i,"internal",&[ext]).unwrap();
    assert_eq!(run(s,i,"external",&[internal]).unwrap(),ext);
    let external = run(s,i,"external",&[st]).unwrap();
    let number = run(s,i,"external",&[v]).unwrap();
    let one = run(s,i,"descriptor",&[]).unwrap();
    let object = run(s,i,"object",&[one]).unwrap();
    let two = run(s,i,"descriptor",&[]).unwrap();
    assert_ne!(one,two);
    assert_eq!(run(s,i,"get",&[object]).unwrap(),one);
    assert_eq!(run(s,i,"cast",&[object,one]).unwrap(),object);
    let fail = run(s,i,"cast",&[object,two]).unwrap_err();
    println!("cast {:?} TrapCode.{:?} {}",fail.kind,fail.trap_code.unwrap(),fail.message);
    let tag = s.create_tag(FuncType::new(vec![],vec![])).unwrap();
    let ex = Value::Ref(RefValue::Exn(s.create_exception(tag,&[]).unwrap()));
    for (name,value) in [("scalar",Value::I32(3)),("null",Value::Ref(RefValue::Null(HeapType::Any))),
                         ("func",func),("struct",st),("array",arr),("i31",v),("host",ext),
                         ("internal",internal),("external",external),("number",number),("exn",ex),
                         ("descriptor",one),("object",object)] {
        inspect(s,name,value);
        inspect(&foreign,name,value);
    }
    drop(root);
    s.release_published(&[ex,arr,external,ext,ext,internal,one,one,two,object,object]);
    let stats = s.collect().unwrap();
    println!("collected {} {} {}",stats.live,stats.reclaimed,s.gc_payload_bytes());
    for x in [st,arr,external,ext,internal,ex] { inspect(s,"stale",x); }
}
"""


def snapshots(output):
    result = []
    for line in output.splitlines():
        if "P079_METRIC " not in line:
            continue
        case = json.loads(line.split("P079_METRIC ", 1)[1])
        for stage in ("before", "large", "cleared", "small", "final"):
            if stage in case:
                values = case[stage]
                result.append(" ".join([case["case"], stage, *(str(values[k]) for k in
                              ("live", "payload_charge_bytes", "field_capacity_bytes", "slot_count"))]))
    if len(result) != 7:
        raise AssertionError("missing Rust heap metrics")
    return sorted(result)


def compare(expected, actual):
    if expected != actual:
        raise AssertionError("\n".join(difflib.unified_diff(expected, actual, "Rust", "Goose", lineterm="")))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    base = args.reference.resolve()
    root = base / "crates/wtime-runtime"
    tests = subprocess.run(
        ["cargo", "test", "--locked", "--lib", "--", "gc::tests::", "gc::p079::",
         "gc_exec::tests::", "exceptions::tests::", "--nocapture", "--test-threads=1"],
        cwd=root, text=True, capture_output=True)
    if tests.returncode or "22 passed; 0 failed; 0 ignored;" not in tests.stdout:
        raise AssertionError(tests.stdout + tests.stderr)
    print("22 Rust GC, guest instruction and exception tests passed")
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        module = tmp / "reflection.wasm"
        encoder = base / "target/debug/wtime-conformance"
        subprocess.run([encoder, "encode", ROOT / "tests/fixtures/runtime/gc-reflection.wat", "-o", module], check=True)
        reference = compile_probe(root, tmp, PROBE, all_features=False)
        expected = subprocess.check_output([reference, module], text=True, timeout=30)
        client = build_test(tmp, "gc_reflection", goosew, bootstrap)
        actual = subprocess.check_output([client, "--allow-files", tmp, "--", module], text=True, timeout=30)
        compare(expected.splitlines(), actual.splitlines())
        print("Matched 32 identity queries, 512 type queries and 15 GC trap codes and messages")
        fixture = (ROOT / "tests/fixtures/interactions/captured-descriptor.wast").read_text()
        wat = tmp / "captured.wat"
        wat.write_text(fixture[fixture.index("(module\n"):fixture.index("(assert_return")])
        captured = tmp / "captured.wasm"
        subprocess.run([encoder, "encode", wat, "-o", captured], check=True)
        gc = build_test(tmp, "gc", goosew, bootstrap)
        output = subprocess.check_output([gc, "--allow-files", tmp, "--", captured], text=True, timeout=60)
        compare(snapshots(tests.stderr), sorted(output.splitlines()))
        hosts = build_test(tmp, "hosts", goosew, bootstrap)
        subprocess.run([hosts, "--"], check=True, timeout=60)
        print("Matched seven P079 snapshots and passed the Goose arena, host and exception checks")


if __name__ == "__main__":
    main()

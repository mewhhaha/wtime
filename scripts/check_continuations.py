#!/usr/bin/env python3
"""Compare cross-module and throwing continuation behavior and retained bytes."""
import argparse
import difflib
import json
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


# Reuse the Rust tests' loaders, Wasm, invocation helpers and rooting protocol.
# The optional compact executor changes the size of Frame. Measure charges
# with the default library used by embedders, separately from the policy tests.
MEASURE = r"""
fn main() {
    use wtime_runtime::*;
    let policy = ExecutionPolicy::Decoded;
    let (mut s, i, tag) = cross::load(policy, None, usize::MAX);
    let (_old, value, bytes) = cross::capture(&mut s, i, tag);
    let object = cross::scalar_ref(&mut s, i);
    let RunOutcome::Returned(v) = cross::call(&mut s, i, "bind", &[value,object]).unwrap() else { panic!() };
    let both = s.continuation_bytes();
    drop(_old);
    s.collect().unwrap();
    let bound = s.continuation_bytes();
    assert_eq!(cross::call(&mut s, i, "resume_bound", &v).unwrap(), RunOutcome::Returned(vec![object]));
    let used = s.continuation_bytes();
    println!("{bytes} {both} {bound} {used}");
    for cap in [bytes - 1, bytes] {
        let (mut probe, instance, _) = cross::load(policy, None, cap);
        let captured = cross::call(&mut probe, instance, "run", &[]);
        if cap < bytes {
            assert_eq!(captured.unwrap_err().message, "continuation byte budget");
            assert_eq!(probe.continuation_bytes(), 0);
        } else {
            assert!(matches!(captured, Ok(RunOutcome::Suspended { .. })));
            assert_eq!(probe.continuation_bytes(), bytes);
        }
    }
    for (depth, bytes, action, message) in [
        (2, 4096, "resume_throw", "continuation frame budget"),
        (3, 128, "resume_throw_caught_here", "active control labels limit"),
    ] {
        let mut cfg = Config::default();
        cfg.limits.max_call_depth = depth;
        cfg.limits.max_store_memory_bytes = bytes;
        let engine = Engine::new(cfg).unwrap();
        let m = engine.compile(throwing::BYTES).unwrap();
        let mut s = Store::new(&engine);
        let i = Linker::new(&engine).instantiate(&mut s,&m).unwrap();
        let (_token, value, saved) = throwing::captured(&mut s, i, "run_caught");
        let mut attempt = || throwing::call(&mut s, i, action, &[value,Value::I32(29)]).unwrap_err();
        let first = attempt();
        assert_eq!((first.kind, first.message.as_str()), (ErrorKind::ResourceLimit,message));
        let retry = attempt();
        if depth == 2 {
            assert_eq!(retry.message, message);
            assert_eq!(s.continuation_bytes(), saved);
        } else {
            assert_eq!(retry.kind, ErrorKind::Trap);
            assert!(s.continuation_bytes() < saved);
        }
    }
    for name in ["run_plain","run_caught"] {
        let (mut s, i) = throwing::load(policy, None);
        let (_token, value, saved) = throwing::captured(&mut s, i, name);
        let action = if name == "run_plain" { "resume" } else { "resume_throw" };
        assert_eq!(throwing::call(&mut s, i, action, &[value,Value::I32(29)]).unwrap(),
                   RunOutcome::Returned(vec![Value::I32(29)]));
        println!("{saved} {}", s.continuation_bytes());
    }
    let e = Engine::new(Config::default()).unwrap();
    let m = e.compile(&std::fs::read(std::env::args_os().nth(1).unwrap()).unwrap()).unwrap();
    for inject in [false, true] {
        let mut s = Store::new(&e);
        let inst = Linker::new(&e).instantiate(&mut s,&m).unwrap();
        let mut args = vec![];
        for action in ["new", "first", "second", "resume"] {
            let result = cross::call(&mut s, inst, action, &args).unwrap();
            let RunOutcome::Returned(values) = result else { panic!() };
            args = values;
            s.collect().unwrap();
            println!("{}", s.continuation_bytes());
            if inject && action == "first" {
                let tag = s.create_tag(FuncType::default()).unwrap();
                let ex = s.create_exception(tag,&[]).unwrap();
                let values = [Value::Ref(RefValue::Exn(ex)), args[0]];
                assert_eq!(cross::call(&mut s, inst, "inject", &values).unwrap(), RunOutcome::Exception(ex));
                s.collect().unwrap();
                println!("{}", s.continuation_bytes());
                break;
            }
        }
        if !inject { assert_eq!(args,[Value::I32(-11)]); }
    }
    // Keep the module context alive through the instance, then collect
    // before resume and again after consuming the continuation.
    let engine = Engine::new(Config { features: FeatureSet::all_phase3_core(), ..Config::default() }).unwrap();
    let dir = std::path::PathBuf::from(std::env::args_os().nth(2).unwrap());
    for name in ["branch/captured_try_table_one", "branch/captured_try_table_four",
                 "branch/try_table_depth_1", "branch/try_table_depth_4", "branch/try_table_depth_5",
                 "bench_wasm/integration/cross_module_consumer"] {
        let mut s = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let cross_module = name.ends_with("consumer");
        if cross_module {
            let bytes = std::fs::read(dir.join("bench_wasm/integration/cross_module_provider.wasm")).unwrap();
            let provider = linker.instantiate(&mut s,&engine.compile(&bytes).unwrap()).unwrap();
            linker.define("provider","yield",provider.export(&s,"yield").unwrap()).unwrap();
        }
        let bytes = std::fs::read(dir.join(format!("{name}.wasm"))).unwrap();
        let i = linker.instantiate(&mut s,&engine.compile(&bytes).unwrap()).unwrap();
        let RunOutcome::Suspended { continuation,.. } = cross::call(&mut s,i,"run",&[]).unwrap() else { panic!() };
        let root = s.root(continuation).unwrap();
        let v = Value::Ref(RefValue::Gc(root.reference()));
        s.release_published(&[v]);
        s.collect().unwrap();
        let charge = s.continuation_bytes();
        let answer = if cross_module { 77 } else { 29 };
        assert_eq!(cross::call(&mut s,i,"resume",&[v]).unwrap(), RunOutcome::Returned(vec![Value::I32(answer)]));
        s.collect().unwrap();
        println!("{charge} {}",s.continuation_bytes());
        assert_eq!(cross::call(&mut s,i,"resume",&[v]).unwrap_err().kind, ErrorKind::Trap);
        drop(root);
        s.collect().unwrap();
        assert_eq!((s.continuation_bytes(),s.gc_payload_bytes()),(0,0));
    }
    let bytes = std::fs::read(dir.join("p120/switch.wasm")).unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine).instantiate(&mut store, &engine.compile(&bytes).unwrap()).unwrap();
    assert_eq!(cross::call(&mut store,inst,"run",&[]).unwrap(), RunOutcome::Returned(vec![Value::I32(9)]));
    println!("{}", store.continuation_bytes());
    assert_eq!(store.collect().unwrap().live, 0);
    assert_eq!(store.continuation_bytes(), 0);
    for exact in [false,true] {
        let (mut s, inst, tag) = numeric::loaded_capture(policy,None,usize::MAX,16,exact);
        let (root,cont,bytes) = numeric::captured(&mut s,inst,tag);
        let obj = numeric::scalar(&mut s,inst,"make");
        assert_eq!(numeric::call(&mut s,inst,"resume",&[cont,obj]).unwrap(),
                   RunOutcome::Returned(vec![Value::I32(112)]));
        println!("{bytes} {}",s.continuation_bytes());
        numeric::clean(&mut s,root,&[obj]);
    }
}
"""


def measure(root, tmp):
    (tmp / "api").mkdir()
    parts = []
    for module, case in (("cross", "p118"), ("throwing", "p119"), ("numeric", "p065")):
        path = root / f"tests/performance/{case}.rs"
        source = path.read_text().split("#[test]", 1)[0].split("use wtime_runtime::*;", 1)[1]
        if case == "p065":
            # The policy list and snapshot API are all-feature only.
            source = source[source.index("const CAPTURE:"):source.index("fn snapshot(")] + source[source.index("fn clean("):]
        source = source.replace("\nfn ", "\npub fn ").replace("const BYTES:", "pub const BYTES:")
        parts.append(f"#[allow(dead_code)] mod {module} {{use wtime_runtime::*;\n{source}\n}}")
    text = "\n".join(parts) + MEASURE
    binary = compile_probe(root, tmp / "api", text, all_features=False)
    numbers = subprocess.check_output([binary, tmp / "boundary.wasm", root / "tests/fixtures/performance"], text=True, timeout=30).split()
    if len(numbers) != 32 or not all(0 < int(n) < 1 << 32 for n in numbers):
        raise AssertionError(f"unexpected continuation charges: {numbers}")
    print("Rust continuation charges", *numbers, flush=True)
    return numbers


# Keep the public API probe separate from the private Rust state scan in p079.
ROOTS = r"""
use wtime_runtime::*;

fn rejected(s: &Store, r: GcRef) {
    let v = Value::Ref(RefValue::Gc(r));
    let err = s.root(r).err().unwrap();
    assert_eq!(err.kind, ErrorKind::Host);
    for other in [s.reference_matches(v,HeapType::Cont).unwrap_err(), s.extern_identity(v).unwrap_err(),
                  s.root_value(v).err().unwrap()] {
        assert_eq!((&other.kind,&other.message),(&err.kind,&err.message));
    }
    println!("{}",err.message);
}

fn snapshot(s: &mut Store, phase: &str) {
    let stats = s.collect().unwrap();
    println!("{phase} {} {} {} {}", stats.live, stats.reclaimed, s.continuation_bytes(), s.gc_payload_bytes());
}

fn main() {
    let dir = std::path::PathBuf::from(std::env::args_os().nth(1).unwrap());
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let foreign = Store::new(&engine);
    let [large, small] = [32,0].map(|n| {
        let bytes = std::fs::read(dir.join(format!("depth_{n}.wasm"))).unwrap();
        Linker::new(&engine).instantiate(&mut store, &engine.compile(&bytes).unwrap()).unwrap()
    });
    let mut previous = None;
    for inst in [large,small,large,small] {
        let External::Func(run) = inst.export(&store,"run").unwrap() else { panic!() };
        let External::Func(resume) = inst.export(&store,"resume").unwrap() else { panic!() };
        let RunOutcome::Suspended { continuation, payload, tag } = store.invoke(run,&[]).unwrap() else { panic!() };
        assert_eq!(payload,[Value::I32(7)]);
        snapshot(&mut store,"published");
        rejected(&foreign,continuation);
        if let Some(old) = previous {
            rejected(&store,old);
            let bad = Value::Ref(RefValue::Gc(old));
            let ty = FuncType::new(vec![],vec![ValType::I32]);
            let result = store.create_host_func_with_outcome(ty.clone(),move |_,_|
                Ok(RunOutcome::Returned(vec![bad]))).unwrap();
            let suspend = store.create_host_func_with_outcome(ty,move |_,_|
                Ok(RunOutcome::Suspended { continuation, payload: vec![bad], tag })).unwrap();
            let exception = store.create_tag(FuncType::new(vec![ValType::I32],vec![])).unwrap();
            let global_ty = GlobalType { value: ValType::I32, mutable: true };
            let global = store.create_global(global_ty,Value::I32(1)).unwrap();
            let table = store.create_table(TableType { element: RefType::new(true,HeapType::Any),
                limits: Limits::new(1,Some(1)), index_type: IndexType::I32 }).unwrap();
            // Stale identities take precedence even over a type or arity error.
            for err in [store.invoke(resume,&[bad]).unwrap_err(),store.invoke(resume,&[bad,bad]).unwrap_err(),
                        store.invoke(result,&[]).unwrap_err(),store.invoke(suspend,&[]).unwrap_err(),
                        store.create_exception(exception,&[bad]).unwrap_err(),
                        store.create_global(global_ty,bad).unwrap_err(),store.set_global(global,bad).unwrap_err(),
                        store.write_table(table,0,bad).unwrap_err()] {
                assert_eq!(err.kind,ErrorKind::Host);
                println!("rejected {}",err.message);
            }
        }
        let root = store.root(continuation).unwrap();
        let other = root.clone();
        let v = Value::Ref(RefValue::Gc(continuation));
        store.release_published(&payload);
        store.release_published(&[v]);
        drop(root);
        snapshot(&mut store,"cloned");
        assert_eq!(other.reference(),continuation);
        let RunOutcome::Returned(values) = store.invoke(resume,&[v]).unwrap() else { panic!() };
        let [Value::I32(n)] = values[..] else { panic!() };
        println!("returned {n}");
        snapshot(&mut store,"consumed");
        assert!(store.reference_matches(v,HeapType::Cont).unwrap());
        assert!(!store.reference_matches(v,HeapType::Any).unwrap());
        assert!(store.extern_identity(v).unwrap().is_none());
        drop(other);
        snapshot(&mut store,"released");
        rejected(&store,continuation);
        previous = Some(continuation);
    }
}
"""


def library(root, tmp, boundary, goosew, bootstrap):
    original = (root / "src/continuation.rs").read_text()
    for name in ("generator", "nested", "throw", "gc", "switch", "unhandled"):
        data = original.split(f"const {name.upper()}: &[u8] = &[", 1)[1].split("];", 1)[0]
        if bytes(int(n, 0) for n in data.split(",") if n.strip()) != Path(
                f"tests/fixtures/continuations/{name}.wasm").read_bytes():
            raise AssertionError(f"Rust continuation fixture changed: {name}")
    controls = subprocess.run(
        ["cargo", "test", "--locked", "--lib", "continuation::", "--", "--nocapture", "--test-threads=1"],
        cwd=root, text=True, capture_output=True, check=True)
    if "18 passed; 0 failed; 0 ignored;" not in controls.stdout:
        raise AssertionError(controls.stdout)
    metric, = [json.loads(line.split(" ", 1)[1]) for line in controls.stderr.splitlines()
               if line.startswith("P079_METRIC ")]
    directory = root / "tests/fixtures/performance/bench_wasm/continuations"
    probe = compile_probe(root, tmp, ROOTS, all_features=False)
    reference = subprocess.check_output([probe, directory], text=True, timeout=30)
    charges = [int(line.split()[3]) for line in reference.splitlines() if line.startswith("cloned ")]
    if not metric["physical_scan_matches"] or metric["capture_bytes"] != charges:
        raise AssertionError((metric, charges))
    exe = build_test(tmp, "continuations", goosew, bootstrap)
    goose = subprocess.run([exe, "--allow-files", "/", "--", boundary, directory],
                           text=True, stdout=subprocess.PIPE, timeout=60)
    if goose.returncode or goose.stdout != reference:
        raise AssertionError("".join(difflib.unified_diff(
            reference.splitlines(True), goose.stdout.splitlines(True), "Rust", "Goose")))
    print(f"18 Rust continuation library tests, 6 byte fixtures and 4 root lifecycles matched ({charges})")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-conformance"))
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    rust = subprocess.run(["cargo", "test", "--locked", "--all-features", "--test", "performance",
                           "--", "p024::", "p065::", "p116::", "p117::", "p118::", "p119::", "p120::"], cwd=root, text=True, stdout=subprocess.PIPE, check=True)
    print(rust.stdout, end="")
    if "28 passed; 0 failed; 0 ignored;" not in rust.stdout:
        raise AssertionError("unexpected number of continuation tests")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        boundary = tmp / "boundary.wasm"
        subprocess.run([args.runner, "encode", "tests/fixtures/continuations/boundary.wat",
                        "-o", boundary], check=True)
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        library(root, tmp, boundary, goosew, bootstrap)
        charges = measure(root, tmp)
        exe = build_test(tmp, "continuation_api", goosew, bootstrap)
        subprocess.run([exe, "--allow-files", "/", "--", root / "tests/fixtures/performance", *charges, boundary],
                       check=True, timeout=60)


if __name__ == "__main__":
    main()

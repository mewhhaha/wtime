#!/usr/bin/env python3
"""Compare charged source boundaries and their observable effects with Rust."""
import argparse
import difflib
import json
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


# Compile this probe only against the reference tree. Emit every field of the
# public diagnostic view, including the normalized identities and prefix caps.
PROBE = r"""
use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
use wtime_runtime::*;

fn pc(c: ExecutionCursor) {
    println!("pc {} {} {} {}",c.instance,c.function_body,c.source_pc,c.prepared_pc);
}

fn vector(v: [u8;16]) {
    println!("ValKind.V128 {} {}",u64::from_le_bytes(v[..8].try_into().unwrap()),
                                  u64::from_le_bytes(v[8..].try_into().unwrap()));
}

fn values(vs: &[DiagnosticValue]) {
    use DiagnosticValue::*;
    for v in vs {
        match v {
            I32(n) => println!("ValKind.I32 {} 0",*n as u32),
            I64(n) => println!("ValKind.I64 {} 0",*n as u64),
            F32(n) => println!("ValKind.F32 {n} 0"),
            F64(n) => println!("ValKind.F64 {n} 0"),
            V128(n) => vector(*n),
            Reference {category,identity} => println!("{category} {}",identity.map_or(-1,|i| i as i64)),
        }
    }
}

fn report(d: &DiagnosticSnapshot) {
    pc(d.cursor);
    println!("snapshot {} {} {} {} {} {} {}",d.frame_count,d.operand_count,d.prompt_count,
             d.active_root_groups,d.published_value_count,d.truncated,d.pending_boundary_charged);
    if let Some(n) = d.remaining_fuel { println!("fuel {n}"); }
    for f in &d.frames {
        pc(f.cursor);
        println!("frame {} {} {} {}",f.base,f.local_count,f.label_count,f.module_fingerprint);
        values(&f.locals);
        for (start,end,height,params,results,is_loop,catches) in &f.labels {
            println!("label {start} {end} {height} {params} {results} {is_loop} {catches}");
        }
    }
    for (f,v) in &d.prompt_depths { println!("prompt {f} {v}"); }
    values(&d.operands);
    for n in &d.memory_lengths { println!("memory {n}"); }
    for b in d.memory_prefixes.iter().flatten() { println!("{b}"); }
    values(&d.globals);
    for t in &d.table_prefixes { println!("table {}",t.len()); }
    for t in &d.table_prefixes { values(t); }
}

fn func(s: &Store, i: Instance, name: &str) -> Func {
    let External::Func(f) = i.export(s,name).unwrap() else { panic!() };
    f
}

fn main() {
    let a: Vec<_> = std::env::args().collect();
    let mode = a[2].as_str();
    let mut cfg = Config { features: FeatureSet::all_phase3_core(), ..Config::default() };
    if mode == "generated" { cfg.features = FeatureSet::mvp(); }
    cfg.limits.fuel = if a[7] == "-1" { None } else { Some(a[7].parse().unwrap()) };
    if let Some(n) = mode.strip_prefix("depth") { cfg.limits.max_call_depth = n.parse().unwrap(); }
    if let Some(n) = mode.strip_prefix("stack") { cfg.limits.max_stack_height = n.parse().unwrap(); }
    let e = Engine::new(cfg).unwrap();
    let mut s = Store::new(&e);
    let mut linker = Linker::new(&e);
    let load = |name| e.compile(&std::fs::read(name).unwrap()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut provider = None;
    let mut inputs = vec![];
    if mode == "tick" || mode == "collect" {
        let n = calls.clone();
        let collect = mode == "collect";
        let host = s.create_host_func_with_caller(FuncType::default(),move |caller,_| {
            n.fetch_add(1,Ordering::SeqCst);
            if collect { assert_eq!(caller.collect()?.live,1); }
            Ok(vec![])
        }).unwrap();
        linker.define("host",mode,External::Func(host)).unwrap();
    } else if mode == "cross" {
        let p = linker.instantiate(&mut s,&load(&a[8])).unwrap();
        linker.define("other","step",p.export(&s,"step").unwrap()).unwrap();
        provider = Some(p);
    } else if mode == "mixed" {
        inputs.extend([Value::I32(-21), Value::I64(i64::MIN),
                       Value::F32(0xff812345), Value::F64(0x8000000000000000)]);
    } else if mode == "wide" {
        inputs.extend([Value::I64(17), Value::I64(-91)]);
    } else if mode == "i64" {
        inputs.extend(a[8..].iter().map(|n| Value::I64(n.parse().unwrap())));
    } else if a[3] == "store_kinds" {
        inputs.extend([Value::I32(-2), Value::I64(0x01020304800180ff),
                       Value::F32(0x80000000), Value::F64(0xfff8000000012345)]);
    } else {
        inputs.extend(a[8..].iter().map(|n| Value::I32(n.parse().unwrap())));
    }
    let i = linker.instantiate(&mut s,&load(&a[1])).unwrap();
    let run = func(&s,i,&a[3]);
    let target = func(&s,if mode=="cross" && a[4]=="step" { provider.unwrap() } else { i },&a[4]);
    if mode == "resume" {
        let RunOutcome::Suspended { continuation,.. } = s.invoke(target,&[]).unwrap() else { panic!() };
        s.collect().unwrap();
        inputs.push(Value::Ref(RefValue::Gc(continuation)));
    }
    if mode == "repeat" {
        s.request_materialization_roundtrip(target,0).unwrap();
        s.invoke(run,&inputs).unwrap();
        assert_eq!(s.execution_snapshot().unwrap().cursor.source_pc,0);
        s.request_materialization_roundtrip_after_visits(target,1,1).unwrap();
        assert!(s.execution_snapshot().is_none());
        s.invoke(run,&inputs).unwrap();
        assert!(s.execution_snapshot().is_none());
        s.invoke(run,&inputs).unwrap();
        assert_eq!(s.execution_snapshot().unwrap().cursor.source_pc,1);
    }
    if mode == "warm" { s.invoke(run,&inputs).unwrap(); }
    if mode == "fill" {
        let External::Memory(m) = i.export(&s,"memory").unwrap() else { panic!() };
        s.write_memory(m,0,&vec![0x5a;65536]).unwrap();
    }
    if mode == "cancel" { s.cancellation_token().cancel(); }
    if mode == "first" {
        s.request_materialization_roundtrip(target,a[5].parse().unwrap()).unwrap();
    } else {
        s.request_materialization_roundtrip_after_visits(target,a[5].parse().unwrap(),a[6].parse().unwrap()).unwrap();
    }
    if mode == "other" {
        let j = linker.instantiate(&mut s,&load(&a[1])).unwrap();
        assert_eq!(s.invoke(func(&s,j,"run"),&[]).unwrap(), RunOutcome::Returned(vec![Value::I32(32)]));
        assert!(s.execution_snapshot().is_none());
    }
    match s.invoke(run,&inputs) {
        Ok(RunOutcome::Returned(vs)) => for v in vs {
            print!("returned ");
            match v {
                Value::I32(n) => println!("ValKind.I32 {} 0",n as u32),
                Value::I64(n) => println!("ValKind.I64 {} 0",n as u64),
                Value::F32(n) => println!("ValKind.F32 {n} 0"),
                Value::F64(n) => println!("ValKind.F64 {n} 0"),
                Value::V128(v) => vector(v.0),
                _ => panic!(),
            }
        },
        Err(err) => println!("error ErrorKind.{:?} {}",err.kind,err.message),
        _ => panic!(),
    }
    if matches!(mode,"prefix"|"fill"|"small") ||
       (matches!(mode,"cancel"|"generated") && i.export(&s,"memory").is_ok()) {
        if mode != "generated" {
            let gc = s.collect().unwrap();
            println!("gc {} {}",gc.live,gc.reclaimed);
        }
        if let Ok(External::Global(g)) = i.export(&s,"state") {
            let Value::I32(n) = s.get_global(g).unwrap() else { panic!() };
            println!("state {n}");
        }
        let External::Memory(m) = i.export(&s,"memory").unwrap() else { panic!() };
        let n = if mode == "small" { 256 } else { 65536 };
        let initial = if mode == "fill" { 0x5a } else { 0 };
        for (j,b) in s.read_memory(m,0,n).unwrap().iter().enumerate() {
            if *b != initial { println!("byte {j} {b}"); }
        }
    }
    println!("counts {} {}",calls.load(Ordering::SeqCst),s.materialization_roundtrips());
    if let Some(d) = s.execution_snapshot() { report(d); }
}
"""


def reference(root, tmp):
    groups = ["p018", "p037", "p038", "p039", "p040", "p041", "p042", "p043", "p047", "p050", "p060", "p064",
              "p115", "p121", "p129", "p134", "p138", "p144"]
    targets = [*(f"{group}::" for group in groups), "p061_cancel_before_entry",
               "p061_control_edges_and_repeated_visits", "p061_every_source_prefix_and_logical_limits",
               "p062_mixed_numeric_prefixes_and_vector_fallback", "p061_whole_function_fallback_and_owner_guards"]
    tests = subprocess.check_output(
        ["cargo", "test", "--locked", "--all-features", "--test", "performance", "--", *targets],
        cwd=root, text=True)
    print(tests, end="")
    if "89 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError("unexpected number of Rust tests")
    return compile_probe(root, tmp, PROBE)


def cases(root, stress):
    fixtures = root / "tests/fixtures/performance"

    def case(name, pc, *inputs, mode="plain", caller="run", hook=None, skip=0, fuel=20):
        wasm = fixtures / f"{name}.wasm" if isinstance(name, str) else name
        return [wasm, mode, caller, hook or caller, str(pc), str(skip), str(fuel), *map(str, inputs)]

    yield case("cursor/store_successor", 3, mode="invalid")
    yield case("cursor/multivalue_branch", 3)
    yield case("cursor/multivalue_branch", 3, mode="repeat", fuel=-1)
    yield case(stress, 0, 68, caller="deep", skip=65, fuel=-1)
    yield case(stress, 130, caller="wide", fuel=-1)
    yield case(stress, 2, caller="catch", fuel=-1)
    yield case("cursor/host_prefix", 1, mode="tick")
    yield case("cursor/root_after_restore", 3, mode="collect")
    yield case(root / "examples/suspension.wasm", 2, mode="resume", caller="resume", hook="run")
    for hook in ("step", "run"):
        yield case("cursor/cross_caller", 1, fixtures / "cursor/cross_callee.wasm", mode="cross", hook=hook)
    for pc in range(14):
        yield case("p038/scalar32", pc, -2147483648, 1, fuel=14)
    for name in ("f32_negative_zero", "f64_negative_zero", "f32_payload", "f64_payload"):
        yield case("p039/constant-bits", 1, caller=name)
    for pc in range(4):
        yield case("p039/shuffle", pc)
    for name in ("division_zero", "division_overflow", "division_success"):
        yield case("p039/traps", 2, caller=name, fuel=4)
    for name, count, args in [
        ("br_if_taken_untaken", 8, [(0,), (1,)]),
        ("br_table_three_paths", 12, [(0,), (1,), (2,)]),
        ("nested_if_results", 15, [(0, 0), (1, 0), (1, 1)]),
        ("unreachable_local_prefix", 5, [()]),
    ]:
        for inputs in args:
            for pc in range(count):
                yield case(f"p040/{name}", pc, *inputs)
    for skip in range(4):
        for pc in range(4, 13):
            yield case("p040/multivalue_loop", pc, skip=skip, fuel=27)
    for hook in ("sum2", "sum2_run"):
        for pc in range(4):
            yield case("p041/direct-numeric", pc, -17, 42, caller="sum2_run", hook=hook, fuel=8)
    for pc in range(3):
        yield case("p042/invalid-indirect", pc, 0, mode="warm", fuel=5)
    for slot in (1, 2, 3):
        for fuel in range(4):
            yield case("p042/invalid-indirect", 0, slot, fuel=fuel)
    for name in ("call_null", "tail_null"):
        for fuel in range(5):
            yield case("p042/call-ref", 0, 7, caller=name, fuel=fuel)
    for op in ("call_inc", "tail_inc"):
        for pc in range(4):
            yield case("p042/call-ref", pc, 7, caller=op, hook="inc", fuel=-1)
    for pc in range(4):
        yield case("p042/table-mutations", pc, 1, caller="set_a")
    for pc in range(6):
        yield case(root / "tests/fixtures/memory-proposals.wasm", pc, caller="write-read", mode="wide", fuel=6)
    for name, count in (("run", 29), ("store_kinds", 28)):
        for fuel in range(count+2):
            yield case("p043/scalar-widths", max(0, min(fuel, count)-1), caller=name, mode="prefix", fuel=fuel)
    for fuel in range(13):
        yield case("p043/memory64-overflow", 4, caller="effective_address_overflow", mode="prefix", fuel=fuel)
    for fuel in range(8):
        yield case("p043/custom-page-one-byte", 2, caller="write_last_byte", mode="small", fuel=fuel)
    for name in ("first_bytes", "last_valid_byte", "last_valid_unaligned_i32", "last_valid_i64",
                 "oob_i16_at_last_byte", "oob_i32_crossing_end", "oob_i64_crossing_end"):
        yield case("p043/access-boundaries", 1, caller=name, mode="prefix", fuel=-1)
    yield case("simd/extension_loads", 1, caller="v128.load8x8_u", fuel=-1)
    for name, arg in [("store_after_prefix", 8), ("branch_over_complex", 0), ("branch_over_complex", 3)]:
        for fuel in range(16):
            yield case("p115/handoff", 6, arg, caller=name, mode="prefix", fuel=fuel)
    yield case("p115/handoff", 0, 8, caller="store_after_prefix", mode="cancel", fuel=0)

    # p121, p134 and p138. Compare public outcomes, independent of
    # the optional optimized executors' preparation and cache statistics.
    for name in ("numeric_control", "gc_prefix", "ref_entry_control"):
        yield case(f"bench_wasm/integration_p113/integration_{name}", 0, 32, fuel=-1)
    yield case("compact/long_metadata", 0, fuel=-1)
    for fuel in range(4):
        yield case("p061/integer_ops", 0, 0, caller="i32_eqz", fuel=fuel)
    for fuel in range(5):
        yield case("p138/uniform66", 3, 2147483647, caller="f65", fuel=fuel)

    # p129 first and later visits, an unvisited sixth iteration, and
    # another instance executing the same instructions before the target.
    branch = "p047/p047_branch_loop"
    yield case(branch, 8, mode="first", fuel=9)
    yield case(branch, 8, skip=5, fuel=-1)
    yield case(branch, 8, mode="other", skip=1, fuel=-1)

    # p047 integer operations and p050 call boundaries. Check both every
    # fuel cutoff and every captured frame with enough fuel to finish.
    for name, events, args in [("p047/p047_local_add", 4, (2147483647, 1)),
                               ("p047/p047_const_local_set", 6, (2147483647,)),
                               ("p047/p047_effects_prefix", 14, (2147483647,)),
                               ("p050/stack_calls", 11, (5,))]:
        mode = "prefix" if events == 14 else "plain"
        for fuel in range(events+2):
            yield case(name, 0, *args, mode=mode, fuel=fuel)
        for pc in range(6 if events == 11 else events):
            yield case(name, pc, *args, hook="step" if events == 11 else "run", mode=mode, fuel=events)
    yield case("p047/p047_effects_prefix", 0, 37, mode="cancel", fuel=-1)
    for name, events, args in [("p047/p047_retained_value_call_peak", 9, (5, 7)),
                               ("p050/stack_calls", 11, (5,))]:
        for fuel in (5, 6):
            yield case(name, 0, *args, mode="stack2", fuel=fuel)
        yield case(name, 0, *args, mode="stack3", fuel=events)
    for fuel in (2, 3, 12):
        yield case("p050/stack_calls", 0, 5, mode="depth1", fuel=fuel)

    # p060-p061 retain live caller operands while the callee reaches
    # its peak. A fuel error must win at the preceding instruction.
    for selector in (0, 1, 2, -1):
        for limit in (3, 4):
            for fuel in range(13):
                yield case("p040/br_table_three_paths", 0, selector, mode=f"stack{limit}", fuel=fuel)
    for limit, fuel in ((3, 8), (3, 9), (4, 18)):
        yield case("p060/table_caller", 0, 0, mode=f"stack{limit}", fuel=fuel)
    yield case("p060/multivalue_table", 0, 0, mode="cancel", fuel=-1)
    yield case("p060/multivalue_caller", 0, 17, fuel=-1)
    for limit, fuel in ((2, 4), (2, 5), (3, 8)):
        yield case("accounting/transient_stack", 0, mode=f"stack{limit}", fuel=fuel)
    yield case(branch, 0, mode="cancel", fuel=-1)
    yield case(branch, 0, mode="foreign", fuel=-1)
    yield case("p058/numeric_slots", 0, 21, 4, fuel=-1)
    yield case("p047/p047_mixed_externref_local", 0, 21, fuel=-1)

    # Capture both operands before a division trap and the original
    # float bits at the trapping conversion instruction.
    for name, a, b in (("i32_div_s", -(1 << 31), -1), ("i64_div_s", -(1 << 63), -1),
                       ("i32_div_u", 7, 0), ("i64_rem_s", 7, 0)):
        yield case("p061/integer_ops", 2, a, b, mode=name[:3], caller=name, fuel=3)
    for name in ("minimum_zero", "maximum_zero", "copy_nan_sign", "minimum_nan", "maximum_signaling_nan"):
        yield case("p039/float-rules", 2, caller=name, fuel=5)
    for name, events in (("conversion_nan", 2), ("conversion_overflow", 2), ("conversion_success", 3)):
        for fuel in range(events+2):
            yield case("p039/traps", 1, caller=name, fuel=fuel)

    # p063 compare each load at its initial address, at the end of
    # memory and across the boundary. All stores use the original bits.
    for name, address, width in (
        ("i32_load8_s", 0, 1), ("i32_load8_u", 0, 1), ("i32_load16_s", 1, 2),
        ("i32_load16_u", 1, 2), ("i32_load", 3, 4), ("i64_load8_s", 7, 1),
        ("i64_load8_u", 7, 1), ("i64_load16_s", 8, 2), ("i64_load16_u", 8, 2),
        ("i64_load32_s", 10, 4), ("i64_load32_u", 10, 4), ("i64_load", 14, 8),
        ("f32_load", 22, 4), ("f64_load", 26, 8),
    ):
        for fuel in range(5):
            yield case("p063/scalar_loads", max(0, min(fuel, 3)-1), address,
                       caller=name, mode="prefix", fuel=fuel)
        for end in (65536-width, 65537-width, -1):
            yield case("p063/scalar_loads", 1, end, caller=name, mode="prefix", fuel=-1)
    for fuel in range(30):
        yield case("p063/scalar_stores", max(0, min(fuel, 28)-1), caller="store_kinds",
                   mode="prefix", fuel=fuel)
    for fuel in range(9):
        yield case("p063/prior-effects", max(0, min(fuel, 5)-1), mode="prefix", fuel=fuel)
    yield case("p063/prior-effects", 0, mode="cancel", fuel=-1)
    for kernel in ("predictable", "shuffled", "read_scan"):
        for n in (0, 17, 1024):
            yield case(f"p063/benchmark_{kernel}", 0, n, mode="prefix", fuel=-1)

    # p064 writes its argument before entering the leaf. The caller
    # resumes four charged instructions later.
    direct = "p064/direct_call"
    for arg in (21, 2147483647):
        for fuel in range(17):
            yield case(direct, 0, arg, mode="fill", fuel=fuel)
    for pc in range(11):
        yield case(direct, pc, 21, mode="prefix", fuel=pc+1 if pc < 8 else pc+5)
    yield case(direct, 0, 21, mode="cancel", fuel=-1)
    for fuel in range(10):
        for slot in (0, 1, 2, 3, -1):
            yield case("p064/calls", 0, slot, caller="run_indirect", fuel=fuel)
        yield case("p064/calls", 0, 20, mode="depth1", caller="tail", fuel=fuel)
        yield case("p064/calls", 0, mode="depth10", caller="run_ref", fuel=fuel)
    for depth in (1, 2, 4):
        for n in (0, 1, 3):
            yield case("p064/calls", 0, n, mode=f"depth{depth}", caller="recursive", fuel=-1)

    # p060-p062 stop on the last unit of fuel at each dynamic visit. In
    # loops, a static PC alone would repeatedly observe the first iteration.
    def trace(name, path, *inputs, mode="trace"):
        visits = {}
        for budget, pc in enumerate(path, start=1):
            skip = visits.get(pc, 0)
            yield case(name, pc, *inputs, mode=mode, skip=skip, fuel=budget)
            visits[pc] = skip + 1

    for selector in (0, 1, 2, -1, 2147483647):
        tail = {0: range(6, 12), 1: range(9, 12)}.get(selector, ())
        yield from trace("p040/br_table_three_paths", [*range(5), *tail], selector)
        if selector != 2147483647:
            tail = {0: [8, 9], 1: [9]}.get(selector, ())
            yield from trace("p060/multivalue_table", [*range(7), *tail], selector)

    def loop(entry, end, iterations, exit_pc, last_pc):
        return list(range(entry)) + list(range(entry, end)) * iterations + [
            *range(entry, entry + 4), *range(exit_pc, last_pc + 1)]

    yield from trace("p047/p047_branch_loop", loop(8, 21, 4, 23, 24))
    yield from trace("p040/multivalue_loop", loop(4, 13, 2, 15, 15))
    yield from trace("p058/edge_values", [0, 1, 2, 3, 4, 6])
    yield from trace("p040/nested_if_results", [*range(7), 9, 10, 13, 14], 1, 1)
    yield from trace("p040/nested_if_results", [*range(4), 7, 8, 9, 10, 13, 14], 1, 0)
    yield from trace("p040/nested_if_results", [0, 1, 11, 12, 13, 14], 0, 0)
    yield from trace("p047/p047_local_add", range(4), 2147483647, 1)
    yield from trace("p062/mixed_slots", range(14), mode="mixed")
    yield from trace("p062/float_loop", loop(10, 43, 2, 45, 56), 2)
    yield from trace("p062/double_loop", loop(6, 27, 2, 29, 34), 2)


def stress_module(tmp, runner):
    wat = tmp / "limits.wat"
    wasm = tmp / "limits.wasm"
    wat.write_text(f"""(module
      (tag $exception)
      {'(global i32 (i32.const 5)) ' * 65}
      {'(table 65 funcref) ' * 9}
      {'(memory 0) ' * 9}
      (func $deep (export "deep") (param i32)
        local.get 0 if local.get 0 i32.const 1 i32.sub call $deep end)
      (func (export "wide") (local {'i32 ' * 65})
        {'block ' * 65} {'i32.const 3 ' * 65} {'drop ' * 65} {'end ' * 65})
      (func (export "catch")
        block try_table (catch $exception 0) nop throw $exception end end))""")
    subprocess.run([runner, "encode", wat, "-o", wasm], check=True)
    return wasm


def generated(root, tmp, rust, goose):
    # The original generator checks three Rust policies against independent
    # arithmetic and memory expectations before emitting each replay record.
    output = subprocess.check_output(
        ["cargo", "test", "--locked", "--all-features", "--test", "performance", "--",
         "p045::", "--nocapture", "--test-threads=1"], cwd=root, text=True)
    records = [json.loads(line.split(" ", 1)[1]) for line in output.splitlines() if line.startswith("P045_CASE ")]
    if "3 passed; 0 failed; 0 ignored;" not in output or len(records) != 1000:
        raise AssertionError("incomplete p045 replay")
    # p045.rs selects one observation point per family but omits it from the JSON.
    pcs = {"scalar": 2, "local": 3, "if": 5, "branch": 4, "memory": 4, "trap": 4}
    probes = 0
    wasm = tmp / "generated.wasm"
    for index, case in enumerate(records):
        if case["seed"] != 20445 or case["case_index"] != index or case["policy_count"] != 3:
            raise AssertionError(f"unexpected p045 record {index}")
        wasm.write_bytes(bytes.fromhex(case["module_hex"]))
        pc = pcs[case["family"]]
        name = case["export"]
        events = case["events"]
        argv = [wasm, "generated", name, name, str(pc), "0", str(events + 1), str(case["input_i32"])]
        # Compare full snapshots at events+1. Lower budgets have no pending
        # request and use the exact outcome and bytes from the Rust generator.
        full = subprocess.check_output([rust, *argv], text=True, timeout=10)
        if "snapshot " not in full:
            raise AssertionError(f"p045 case {index} missed PC {pc}")
        written = ""
        if "expected_memory" in case:
            write, = case["expected_memory"]["writes"]
            written = "".join(f"byte {write['offset']+j} {b}\n"
                              for j, b in enumerate(bytes.fromhex(write["data_hex"])) if b)
        result = ("error ErrorKind.Trap unreachable" if case["expected_kind"] == "trap"
                  else f"returned ValKind.I32 {case['expected_i32'] & 0xffffffff} 0")
        expected = ""
        for fuel in range(events + 1):
            value = "error ErrorKind.ResourceLimit fuel exhausted" if fuel < events else result
            expected += f"{value}\nprefix {fuel}\n"
            if fuel >= 5:
                expected += written
        actual = subprocess.check_output([goose, "--allow-files", "/", "--", *argv], text=True, timeout=15)
        compare(argv, expected + full, actual)
        probes += events + 2
    if probes != 9189:
        raise AssertionError(f"unexpected p045 fuel probe count {probes}")
    print(f"Matched {len(records)} p045 snapshots and {probes} fuel probes using seed 20445")


def compare(argv, expected, actual):
    if actual != expected:
        diff = difflib.unified_diff(expected.splitlines(), actual.splitlines(), "Rust", "Goose", lineterm="")
        raise AssertionError(f"{argv}\n" + "\n".join(diff))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-conformance"))
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        rust = reference(root, tmp)
        goose = build_test(tmp, "cursors", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        captured = 0
        for count, argv in enumerate(cases(root, stress_module(tmp, args.runner)), start=1):
            expected = subprocess.check_output([rust, *argv], text=True, timeout=10)
            actual = subprocess.check_output([goose, "--allow-files", "/", "--", *argv], text=True, timeout=10)
            compare(argv, expected, actual)
            if argv[1] in ("trace", "mixed") and "fuel 0\n" not in actual:
                raise AssertionError(f"unvisited dynamic boundary {argv}")
            captured += "snapshot " in expected
        if (count, captured) != (1246, 1105):
            raise AssertionError(f"unexpected cursor coverage {count} cases, {captured} captures")
        print(f"Matched {count} cursor cases with {captured} captures and {count-captured} unvisited boundaries")
        subprocess.run([goose, "--allow-files", "/", "--", root / "tests/fixtures/performance/p064/host_call.wasm",
                        "reentry"], check=True, timeout=10)
        fixtures = root / "tests/fixtures/performance"
        subprocess.run([goose, "--allow-files", fixtures, "--", fixtures / "p138/uniform66.wasm",
                        "sequence", fixtures / "p064/direct_call.wasm", fixtures / "p061/integer_ops.wasm"],
                       check=True, timeout=15)
        print("p064, p134, p138 and p144 call sequences, reentry and cancellation passed")
        generated(root, tmp, rust, goose)


if __name__ == "__main__":
    main()

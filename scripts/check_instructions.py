#!/usr/bin/env python3
"""Replay scalar, vector, wide arithmetic and fused expression library tests."""
import argparse
from collections import Counter
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


# Send the exact compiled input, limits and calls to Goose. Preserve both
# halves of every vector and the first 128 memory bytes even after a trap.
PROBE = r"""
use wtime_runtime::*;
use std::io::Write;
use std::fs::File;

// module constructor

fn value(v: Value) -> (u64,u64,u64) {
    match v {
        Value::I32(n) => (0,n as u32 as u64,0),
        Value::I64(n) => (1,n as u64,0),
        Value::F32(n) => (2,n as u64,0),
        Value::F64(n) => (3,n,0),
        Value::V128(v) => {
            let bits = u128::from_le_bytes(v.0);
            (4,bits as u64,(bits>>64) as u64)
        }
        _ => panic!(),
    }
}

fn record(wasm: &[u8], name: &str, calls: &[&[Value]], limits: ResourceLimits, memory: bool)
    -> (std::result::Result<Vec<Value>, String>,Vec<u8>) {
    let mut batch = File::options().create(true).append(true).open(std::env::args_os().nth(1).unwrap()).unwrap();
    let mut number = |v:u64| batch.write_all(&v.to_le_bytes()).unwrap();
    number(limits.fuel.unwrap_or(u64::MAX));
    number(limits.max_stack_height as u64);
    number(limits.max_call_depth as u64);
    number(memory as u64);
    number(calls.len() as u64);
    number(name.len() as u64);
    number(wasm.len() as u64);
    batch.write_all(name.as_bytes()).unwrap();
    batch.write_all(wasm).unwrap();
    for args in calls {
        batch.write_all(&(args.len() as u64).to_le_bytes()).unwrap();
        for v in *args {
            let (k,l,h) = value(*v);
            for n in [k,l,h] { batch.write_all(&n.to_le_bytes()).unwrap(); }
        }
    }
    let engine = Engine::new(Config { limits,..Config::default() }).unwrap();
    let m = match engine.compile(wasm) {
        Ok(m) => m,
        Err(e) => {
            assert_eq!(calls.len(),1);
            let offset = e.offset.map_or(-1,|n|n as i64);
            println!("compile {:?} {offset} {}",e.kind,e.message);
            return (Err(e.message),vec![])
        }
    };
    let mut s = Store::new(&engine);
    let i = Linker::new(&engine).instantiate(&mut s,&m).unwrap();
    let External::Func(f) = i.export(&s,name).unwrap() else { panic!() };
    let mut last = None;
    for args in calls {
        let result = match s.invoke(f,args) {
            Ok(RunOutcome::Returned(values)) => {
                print!("returned");
                for v in &values {
                    let (k,l,h) = value(*v);
                    print!(" ValKind.{} {l} {h}",["I32","I64","F32","F64","V128"][k as usize]);
                }
                Ok(values)
            }
            Err(e) => {
                let trap = e.trap_code.map(|t|format!("{t:?}")).unwrap_or("None".to_string());
                print!("{:?} TrapCode.{} {}",e.kind,trap,e.message);
                Err(format!("{:?}: {}",e.kind,e.message))
            }
            _ => panic!(),
        };
        let mut bytes = vec![];
        if memory {
            let External::Memory(mem) = i.export(&s,"mem").unwrap() else { panic!() };
            bytes = s.read_memory(mem,0,128).unwrap();
            for chunk in bytes.chunks_exact(8) { print!(" {}",u64::from_le_bytes(chunk.try_into().unwrap())); }
        }
        println!();
        last = Some((result,bytes));
    }
    last.unwrap()
}

fn run(bytes: &[u8],name: &str,args: &[Value],fuel: Option<u64>,height: Option<usize>)
    -> (std::result::Result<Vec<Value>,String>,Vec<u8>) {
    let mut limits = ResourceLimits { fuel,..Default::default() };
    if let Some(h) = height { limits.max_stack_height = h; }
    record(bytes,name,&[args],limits,true)
}

fn fused() {
    // fused fixture and calls
}

fn scalar() {
    let normal = ResourceLimits::default;
    let single = |code: &[u8], params: &[u8],results: &[u8],args: &[Value]| {
        let _ = record(&module(code,params,results),"f",&[args],normal(),false);
    };
    single(&[0x41,1,11],&[],&[127],&[]);
    single(&[32,0,65,1,0x6a,11],&[127],&[127],&[Value::I32(i32::MAX)]);
    single(&[2,127,65,7,12,0,65,9,11,11],&[],&[127],&[]);
    single(&[65,1,65,0,0x6d,11],&[],&[127],&[]);
    single(&[32,0,32,1,0x96,11],&[125,125],&[125],&[Value::F32(0),Value::F32(0x80000000)]);
    single(&[32,0,0x8d,11],&[125],&[125],&[Value::F32(0x7f800001)]);
    single(&[32,0,0x9d,11],&[124],&[124],&[Value::F64(0x7ff0000000000001)]);
    let limits = ResourceLimits { max_call_depth:32,..normal() };
    let _ = record(&module(&[16,0,11],&[],&[]),"f",&[&[]],limits,false);

    // counting loop
    for extra in [0, (1<<16)+100] {
        let mut body = vec![1;extra];
        body.extend(code);
        let wasm = module(&body,&[127],&[127]);
        let [a,b,c] = if extra==0 { [5,100,3] } else { [3,(4*body.len()/8+1) as i32,5] };
        let _ = record(&wasm,"f",&[&[Value::I32(a)],&[Value::I32(b)],&[Value::I32(c)]],normal(),false);
        for n in [0,1,5,8,9,20,200] {
            if extra>0 && n!=5 { continue; }
            let need = extra as u64 + 8*n + 7;
            for fuel in need-3..=need+2 {
                let limits = ResourceLimits {fuel:Some(fuel),..normal()};
                let _ = record(&wasm,"f",&[&[Value::I32(n as i32)]],limits,false);
            }
        }
    }
}

fn lanes() {
    let v = |x| Value::V128(V128([x;16]));
    let f = |x:f32| Value::V128(V128(x.to_le_bytes().repeat(4).try_into().unwrap()));
    let simd = |op:u16,args:&[Value]| {
        let mut code = vec![];
        for j in 0..args.len() { code.extend([32,j as u8]); }
        code.push(0xfd);
        if op<128 { code.push(op as u8); } else { code.extend([op as u8|128,(op>>7) as u8]); }
        code.push(11);
        let wasm = module(&code,&vec![123;args.len()],&[123]);
        let _ = record(&wasm,"f",&[args],Default::default(),false);
    };
    for op in [0x6e,0x70,0x25] { simd(op,&[v(255),v(1)]); }
    simd(0x88,&[Value::V128(V128((u128::MAX<<64).to_le_bytes()))]);
    for op in [0xe8,0xe9] { simd(op,&[f(0.),f(-0.)]); }
    simd(0xe8,&[f(0.),f(f32::NAN)]);
    simd(0x105,&[f(1.),f(2.),f(1.)]);
    simd(0x109,&[v(17),v(34),v(255)]);
    // Exercise every high bit in every byte of both halves of the mask.
    let mut masks = vec![[32;16], [31;16], [0,15,16,31,1,14,17,30,2,13,18,29,3,12,19,28]];
    for pos in 0..16 {
        for lane in [32,64,128] {
            let mut mask = [31;16];
            mask[pos]=lane;
            masks.push(mask);
        }
    }
    for mask in masks {
        let mut code = vec![32,0,32,1,0xfd,13];
        code.extend(mask);
        code.push(11);
        let wasm = module(&code,&[123,123],&[123]);
        let _ = record(&wasm,"f",&[&[v(0),v(1)]],Default::default(),false);
    }
    // Check each diagnostic on its own and then its precedence over
    // invalid lanes, memory indices, offsets and missing operands.
    for op in (0..=11).chain(84..=93) {
        let align = match op {
            0|11 => 4, 1..=6|10|93 => 3, 7 => 0, 8 => 1, 9|92 => 2,
            _ => (op-84)%4,
        };
        let lane = (84..=91).contains(&op);
        let store = op==11 || (88..=91).contains(&op);
        for case in 0..if lane {9} else {6} {
            let mut code = vec![65,0];
            if (store || lane) && case!=5 { code.extend([32,0]); }
            let bad_index = matches!(case,2|4|8);
            let flags = (align + u8::from(matches!(case,1|4|7))) | if bad_index {64} else {0};
            code.extend([0xfd,op,flags]);
            if bad_index { code.push(1); }
            if matches!(case,3|5) { code.extend([128,128,128,128,16]); } else { code.push(0); }
            if lane { code.push((16>>align)-u8::from(case<6)); }
            code.push(11);
            let mut wasm = module(&code,&[123],if store { &[] } else { &[123] });
            // The Rust helper emits type, function and export sections.
            let export = 8+2+wasm[9] as usize+4;
            assert_eq!(wasm[export],7);
            wasm.splice(export..export,[5,3,1,0,1]);
            let _ = record(&wasm,"f",&[&[v(17)]],Default::default(),false);
        }
    }
}

fn wide() {
    let eval = |op:u8,nums:&[i64]| {
        let mut code = vec![];
        for i in 0..nums.len() { code.extend([32,i as u8]); }
        code.extend([0xfc,op,11]);
        let args = nums.iter().copied().map(Value::I64).collect::<Vec<_>>();
        let wasm = module(&code,&vec![126;args.len()],&[126,126]);
        let _ = record(&wasm,"f",&[&args],Default::default(),false);
    };
    eval(19,&[-1,0,1,0]);
    eval(20,&[0,1,1,0]);
    eval(19,&[-1,-1,1,0]);
    eval(21,&[i64::MIN,-1]);
    eval(21,&[i64::MIN,2]);
    eval(22,&[-1,-1]);
}

fn main() {
    scalar();
    wide();
    lanes();
    fused();
}
"""

def probe_source(lib):
    constructor = lib[lib.index("fn module(code:"):lib.index("fn run(bytes:")]
    count = lib.split("fn straight_line_runs_charge_fuel_per_instruction()", 1)[1]
    loop = count.split("let bytes = module(", 1)[0].split("{", 1)[1]
    fused = lib.split("fn fused_expressions_match(lowered: bool) {", 1)[1]
    fixtures = fused.split("let run =", 1)[0].replace("../tests/fixtures/", "../fixtures/")
    checks = fused[fused.index("let args = [Value::I32(5)"):].split("\n    }", 1)[0]
    return (PROBE.replace("// module constructor", constructor)
            .replace("// counting loop", loop)
            .replace("// fused fixture and calls", fixtures + checks))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    filters = ["wide::tests::", "simd::tests::", "t050_", "t052_", "t054_calls_use_explicit_frames",
               "t045_branch_preserves_results", "straight_line_runs_charge_fuel_per_instruction",
               "fused_expressions_match_unfused_instructions", "cold_bodies_are_lowered_once_warm",
               "long_cold_bodies_run_and_warm", "default_compile_skips_eager_function_plans"]
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--", *filters], cwd=root, text=True)
    if "test result: ok. 19 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        probe = compile_probe(root, tmp, probe_source((root / "src/lib.rs").read_text()), all_features=False)
        batch = tmp / "cases.bin"
        rust = subprocess.check_output([probe, batch], text=True, timeout=30).splitlines()
        if len(rust) != 624:
            raise AssertionError(f"captured {len(rust)} of 624 instruction results")
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        exe = build_test(tmp, "instructions", goosew, bootstrap)
        for mode in [[], ["--warm"]]:
            goose = subprocess.check_output([exe, "--allow-files", tmp, "--", batch, *mode],
                                            text=True, timeout=30).splitlines()
            errors = [(i, r, g) for i, (r, g) in enumerate(zip(rust, goose, strict=True)) if r != g]
            if errors:
                for (r,g),count in Counter((r,g) for _,r,g in errors).most_common(10):
                    print(count,r,"vs",g)
                raise AssertionError(f"{len(errors)}/{len(rust)} mismatches, first at {errors[0]}")
        print(f"19 Rust controls passed, {len(rust)} instruction results matched in both normal and warmed execution")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Compare scalar compact memory plans and live accesses against Rust P043."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from test import build_test


OBSERVER = r"""
fn observe_memory(out: &mut impl std::io::Write, m:&Module, engine:&Engine, ops:&[MemoryOp], promote:bool) {
    let mut s=Store::new(engine);
    let mut l=Linker::new(engine);
    for import in &m.data.inner.decoded().imports {
        let item=match import.kind {
            ImportKind::Memory(ty) => External::Memory(s.create_memory(ty).unwrap()),
            ImportKind::Func(ty) => External::Func(s.create_module_host_func(m,ty,|_,_| unreachable!()).unwrap()),
            _=>unreachable!(),
        };
        l.define(&import.module,&import.name,item).unwrap();
    }
    let i=l.instantiate(&mut s,m).unwrap().0.index;
    let mems=s.instances[i].mems.clone();
    let plan=MemoryBindings::prepare(&s,m,&mems).unwrap();
    write!(out," | {} {}",plan.work,plan.bytes).unwrap();
    s.instances[i].memory_bindings=Some(Arc::new(plan));
    if promote {
        let memory=mems[0];
        let ins=Instruction{opcode:0xfe12,immediate:Immediate::MemArg{align:0,offset:0,memory:0}};
        let mut stack=vec![Value::I32(0)];
        s.atomic(i,&ins,&mut stack).unwrap();
        assert_eq!(stack,[Value::I32(128)]);
        write!(out," [{}]",s.read_memory(memory,65536,1).unwrap_err().message).unwrap();
    }
    s.reset_performance_counters();
    for &op in ops {
        let mem=mems[op.memory as usize];
        let len=s.mems[mem.0.index].len().unwrap() as u64;
        let width=op.width as usize;
        let last=len.saturating_sub(width as u64).saturating_sub(op.offset);
        for at in [0,1,7,128,last,last+1,u64::MAX] {
            let addr=if op.index_type==IndexType::I64 { Value::I64(at as i64) } else { Value::I32(at as i32) };
            let mut stack=vec![addr];
            if op.kind.store() {
                stack.push(match op.kind {
                    ScalarKind::StoreF32 => Value::F32(0xff801234),
                    ScalarKind::StoreF64 => Value::F64(0xfff0000000004321),
                    ScalarKind::Store32|ScalarKind::Store32U8|ScalarKind::Store32U16 => Value::I32(-1234567),
                    _=>Value::I64(-123456789012345),
                });
            }
            match s.compact_memory_access(i,op,&mut stack) {
                Err(e) => {assert!(stack.is_empty());write!(out," [{}]",e.message).unwrap();}
                Ok(()) if op.kind.store() => {
                    assert!(stack.is_empty());
                    let dst=address(addr).unwrap()+op.offset;
                    let mut b=[0;8];
                    s.mems[mem.0.index].read_into(dst,&mut b[..width]).unwrap();
                    write!(out," S{}",u64::from_le_bytes(b)).unwrap();
                }
                Ok(()) => {
                    let (kind,bits)=match stack.as_slice() {
                        [Value::I32(x)] => (0,*x as u32 as u64),
                        [Value::I64(x)] => (1,*x as u64),
                        [Value::F32(x)] => (2,*x as u64),
                        [Value::F64(x)] => (3,*x),
                        _=>unreachable!(),
                    };
                    write!(out," {kind}.{bits}").unwrap();
                }
            }
        }
    }
    let c=s.performance_counters();
    write!(out," /{} {} {} {}",c.compact_memory_accesses,c.compact_shared_memory_accesses,
           c.read_fixed_operations,c.read_vec_operations).unwrap();
}

#[test]
fn p043_observe() {
    use std::{io::Write,mem::size_of};
    let base=std::path::PathBuf::from(std::env::var_os("WTIME_CASES").unwrap());
    let mut out=std::io::BufWriter::new(std::fs::File::create(base.join("reference")).unwrap());
    writeln!(out,"{} {} {} {} {} {}",size_of::<MemoryTypes>(),size_of::<MemoryType>(),
             size_of::<MemoryAccesses>(),size_of::<Option<MemoryOp>>(),
             size_of::<MemoryBindings>(),size_of::<Binding>()).unwrap();
    for path in std::fs::read_to_string(base.join("paths")).unwrap().lines() {
        let mut config=Config {features:FeatureSet::all_phase3_core(),..Default::default()};
        config.limits.max_locals=70_001;
        let engine=Engine::with_execution_policy(config,ExecutionPolicy::Compact).unwrap();
        let m=engine.compile(&std::fs::read(path).unwrap()).unwrap();
        let types=MemoryTypes::prepare(&m,MAX_WORK,MAX_BYTES).unwrap();
        write!(out,"{} {}",types.work,types.bytes).unwrap();
        for t in &types.entries {
            write!(out," {}.{}.{}",(t.index_type==IndexType::I64) as u8,t.shared as u8,t.page_size_log2).unwrap();
        }
        let mut ops=vec![];
        for body in 0..m.data.inner.decoded().code.len() {
            write!(out," ;").unwrap();
            let c=match CompactFunction::from_module(&m,body,MAX_WORK,MAX_BYTES) {
                Err(e)=>{write!(out," {e:?}").unwrap(); continue;}
                Ok(c)=>c,
            };
            match MemoryAccesses::prepare(&c,&m,&types,MAX_WORK,MAX_BYTES) {
                Ok(None)=>(),
                Err(e)=>write!(out," {e:?}").unwrap(),
                Ok(Some(map))=>{
                    write!(out," {} {}",map.work,map.bytes).unwrap();
                    for (pc,entry) in map.entries.iter().enumerate() {
                        if let Some(op)=entry {
                            write!(out," {}.{}.{}.{}.{}.{}",pc,op.kind as u8,op.width,op.memory,
                                   op.offset,(op.index_type==IndexType::I64) as u8).unwrap();
                            ops.push(*op);
                        }
                    }
                }
            }
        }
        if path.contains("/p043/") {
            observe_memory(&mut out,&m,&engine,&ops,false);
            if path.ends_with("/scalar-widths.wasm") { observe_memory(&mut out,&m,&engine,&ops,true); }
        }
        writeln!(out).unwrap();
    }
}
"""


def collect(root, tmp):
    work = tmp / "rust"
    work.mkdir()
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copyfile(root / name, work / name)
    for name in ["crates", "tools/wtime-conformance"]:
        shutil.copytree(root / name, work / name, ignore=shutil.ignore_patterns("target"))
    crate = work / "crates/wtime-runtime"
    with (crate / "tests/performance/p043_private.rs").open("a") as f:
        f.write(OBSERVER)
    paths = sorted((root / "crates/wtime-runtime/tests/fixtures/performance").rglob("*.wasm"))
    (tmp / "paths").write_text("".join(f"{p}\n" for p in paths))
    env = dict(os.environ, WTIME_CASES=str(tmp), CARGO_TARGET_DIR=str(work / "target"))
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--all-features",
                                     "--", "execution::compact::ir::memory::p043_private"],
                                    text=True, cwd=crate, env=env)
    if "4 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    return paths


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        paths = collect(root, tmp)
        sizes, *rust = (tmp / "reference").read_text().splitlines()
        if sizes != "64 32 40 16 72 32":
            raise AssertionError(f"unexpected Rust layout {sizes}")
        exe = build_test(tmp, "compact_memory", build.find_goosew(args.goosew),
                         build.find_prev_wtime_aot(args.wtime_aot))
        fixtures = root / "crates/wtime-runtime/tests/fixtures"
        goose = subprocess.check_output([exe, "--allow-files", fixtures, "--", *paths],
                                        text=True, timeout=60).splitlines()
        if len(paths) != 160 or len(goose) != len(paths) or len(rust) != len(paths):
            raise AssertionError(f"expected 160 modules, got {len(paths)}, {len(rust)}, {len(goose)}")
        bodies = maps = ops = successes = traps = shared = stores = 0
        for path, r, g in zip(paths, rust, goose, strict=True):
            if r != g:
                i = next((i for i, (a, b) in enumerate(zip(r, g)) if a != b), min(len(r), len(g)))
                raise AssertionError(f"{path} differs at {i}, Rust {r[i:i+100]} and Goose {g[i:i+100]}")
            plans, *runs = r.split("|")
            for body in plans.split(";")[1:]:
                bodies += 1
                fields = body.split()
                if len(fields) > 2:
                    maps += 1
                    ops += len(fields) - 2
            for run in runs:
                access, synchronized, fixed, vector = map(int, run.split("/")[-1].split())
                writes = run.count(" S")
                if access != fixed + vector + writes:
                    raise AssertionError(f"inconsistent memory counters for {path}")
                successes += access
                stores += writes
                shared += synchronized
                traps += run.count("[out of bounds]") + run.count("[address overflow]")
        if (bodies, maps, ops, successes, traps, shared, stores) != (626, 88, 225, 395, 165, 170, 125):
            raise AssertionError("unexpected memory plan or access coverage")
        print(f"3 Rust controls passed, {bodies} bodies matched with {maps} maps and {ops} scalar operands")
        print(f"{successes - stores} loads, {stores} stores and {traps} traps matched, "
              f"including {shared} successful accesses to shared or promoted memory")


if __name__ == "__main__":
    main()

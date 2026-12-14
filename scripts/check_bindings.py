#!/usr/bin/env python3
"""Compare compact call bindings and indirect call-site caches against P041 and P042."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from test import build_test


DIRECT = r"""
#[test]
fn p041_observe() {
    use std::{io::Write, mem::size_of};
    let base=std::path::PathBuf::from(std::env::var_os("WTIME_CASES").unwrap());
    let mut out=std::io::BufWriter::new(std::fs::File::create(base.join("reference")).unwrap());
    writeln!(out,"{} {} {} {} {} {}",size_of::<CallTypes>(),size_of::<CallType>(),
             size_of::<CallBindings>(),size_of::<Option<Binding>>(),size_of::<CallSites>(),
             super::super::indirect::site_size()).unwrap();
    for path in std::fs::read_to_string(base.join("paths")).unwrap().lines() {
        let mut config=Config {features:FeatureSet::all_phase3_core(),..Default::default()};
        config.limits.max_locals=70_001;
        let engine=Engine::with_execution_policy(config,ExecutionPolicy::Compact).unwrap();
        let m=engine.compile(&std::fs::read(path).unwrap()).unwrap();
        let mut s=Store::new(&engine);
        if let Some(types)=CallTypes::prepare(&m,usize::MAX,usize::MAX) {
            write!(out,"{} {}",types.work,types.bytes).unwrap();
            for (i,t) in types.entries.iter().enumerate() {
                write!(out," {}.{}", t.type_index, types.supports(i as u32) as u8).unwrap();
            }
        } else { write!(out,"-").unwrap(); }
        write!(out," |").unwrap();
        super::super::indirect::observe_sites(&mut out,&s,&m);
        write!(out," |").unwrap();
        if (path.contains("/p041/") || path.contains("/p042/")) &&
            !path.ends_with("/start-failure.wasm") && !path.ends_with("/table-alias-consumer.wasm") {
            let mut l=Linker::new(&engine);
            for (group,name,ty,_) in m.function_imports() {
                let f=s.create_module_host_func(&m,ty,|_,_| unreachable!()).unwrap();
                l.define(group,name,External::Func(f)).unwrap();
            }
            let inst=l.instantiate(&mut s,&m).unwrap();
            let record=&s.instances[inst.0.index];
            let plan=CallBindings::prepare(&s,&m,&record.funcs).unwrap();
            write!(out," {} {}",plan.work,plan.retained_bytes).unwrap();
            for (i,item) in plan.entries.iter().enumerate() {
                match item {
                    None => { assert!(plan.resolve(&s,record,i as u32).is_err()); write!(out," -").unwrap(); }
                    Some(b) => {
                        let (func,n)=plan.resolve(&s,record,i as u32).unwrap();
                        assert_eq!(func,record.funcs[i]);
                        write!(out," {}.{}.{}.{}",b.expected_type,n,b.results,b.host as u8).unwrap();
                    }
                }
            }
            super::super::indirect::observe_queries(&mut out,&mut s,inst,&m);
        }
        writeln!(out).unwrap();
    }
}
"""


INDIRECT = r"""
#[cfg(test)]
pub(super) fn observe_queries(out: &mut impl std::io::Write, s:&mut Store, inst:Instance, m:&Module) {
    write!(out," |").unwrap();
    let i=inst.0.index;
    let funcs=s.instances[i].funcs.clone();
    if let Some(cache)=CallSites::prepare(s,m) {
        for site in cache.sites {
            for &f in funcs.iter().chain(funcs.iter().rev()) {
                for _ in 0..2 {
                    let before=s.compact_indirect_hits;
                    let ok=s.compact_indirect_compatible(i,m,site.body,site.pc,site.opcode,site.type_index,f).unwrap();
                    write!(out,"{}",if !ok { "N" } else if s.compact_indirect_hits!=before { "H" } else { "M" }).unwrap();
                }
            }
        }
    }
    write!(out," {} {} {}",s.compact_indirect_hits,s.compact_indirect_misses,s.compact_indirect_evictions).unwrap();
}
#[cfg(test)]
pub(super) fn site_size() -> usize { std::mem::size_of::<Site>() }
#[cfg(test)]
pub(super) fn observe_sites(out: &mut impl std::io::Write, s:&Store, m:&Module) {
    if let Some(cache)=CallSites::prepare(s,m) {
        write!(out," {} {}",cache.work,cache.bytes).unwrap();
        for site in cache.sites {
            write!(out," {}.{}.{}.{}",site.body,site.pc,site.opcode,site.type_index).unwrap();
        }
    }
}
"""


def uleb(n):
    return bytes([n]) if n < 128 else bytes([128 | (n & 127)]) + uleb(n >> 7)


def repeated_sites(count):
    # One void function and one funcref table. Each site calls table slot zero.
    body = b"\0" + b"\x41\0\x11\0\0" * count + b"\x0b"
    code = b"\x01" + uleb(len(body)) + body
    return (bytes.fromhex("0061736d01000000 010401600000 03020100 040401700000 0a")
            + uleb(len(code)) + code)


def collect(root, tmp):
    work = tmp / "rust"
    work.mkdir()
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copyfile(root / name, work / name)
    for name in ["crates", "tools/wtime-conformance"]:
        shutil.copytree(root / name, work / name, ignore=shutil.ignore_patterns("target"))
    crate = work / "crates/wtime-runtime"
    with (crate / "tests/performance/p041_private.rs").open("a") as f:
        f.write(DIRECT)
    with (crate / "src/execution/compact/indirect.rs").open("a") as f:
        f.write(INDIRECT)
    paths = sorted((root / "crates/wtime-runtime/tests/fixtures/performance").rglob("*.wasm"))
    for count in (256, 257):
        paths.append(tmp / f"sites{count}.wasm")
        paths[-1].write_bytes(repeated_sites(count))
    (tmp / "paths").write_text("".join(f"{p}\n" for p in paths))
    env = dict(os.environ, WTIME_CASES=str(tmp), CARGO_TARGET_DIR=str(work / "target"))
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--all-features",
                                     "--", "execution::compact::calls::tests::p041_",
                                     "execution::compact::indirect::tests::p042_"],
                                    text=True, cwd=crate, env=env)
    if "7 passed; 0 failed; 0 ignored;" not in tests:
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
        if sizes != "40 32 72 88 72 184":
            raise AssertionError(f"unexpected Rust layout {sizes}")
        exe = build_test(tmp, "bindings", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        fixtures = root / "crates/wtime-runtime/tests/fixtures"
        goose = subprocess.check_output([exe, "--allow-files", fixtures, "--allow-files", tmp, "--", *paths],
                                        text=True, timeout=60).splitlines()
        if len(paths) != 162 or len(goose) != len(paths) or len(rust) != len(paths):
            raise AssertionError(f"expected 162 modules, got {len(paths)}, {len(rust)}, {len(goose)}")
        types = sites = instances = bindings = hits = misses = negative = evictions = 0
        for path, r, g in zip(paths, rust, goose, strict=True):
            if r != g:
                raise AssertionError(f"{path} differs, Rust {r[:320]} and Goose {g[:320]}")
            signatures, cache, direct, *queries = r.split("|")
            types += max(0, len(signatures.split()) - 2)
            sites += max(0, len(cache.split()) - 2)
            if direct.strip():
                instances += 1
                bindings += len(direct.split()) - 2
                trace, = queries
                hits += trace.count("H")
                misses += trace.count("M")
                negative += trace.count("N")
                evictions += int(trace.split()[-1])
        if (types, sites, instances, bindings, hits, misses, negative, evictions) != (650, 279, 12, 55, 154, 98, 168, 70):
            raise AssertionError("unexpected call signature, binding or cache coverage")
        print(f"6 Rust controls passed, {types} signatures and {sites} sites matched across {len(paths)} modules")
        print(f"{bindings} slots in {instances} instances, {hits} hits, {misses} accepted misses, "
              f"{negative} rejections and {evictions} evictions matched")


if __name__ == "__main__":
    main()

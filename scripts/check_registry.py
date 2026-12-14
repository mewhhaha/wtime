#!/usr/bin/env python3
"""Compare canonical type budgets, host handles and Store limits with Rust."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


PROBE = r"""
use wtime_runtime::*;
fn report<T>(value: Result<T>) {
    match value {
        Ok(_) => println!("ok"),
        Err(e) if e.kind == ErrorKind::Trap => println!("TrapCode.{:?} {}",e.trap_code.unwrap(),e.message),
        Err(e) => println!("{:?} {}",e.kind,e.message),
    }
}
fn hosts() {
    let mut cfg = Config::default();
    cfg.features.simd = false;
    cfg.features.relaxed_simd = true;
    report(Engine::new(cfg));
    let engine = Engine::new(Config::default()).unwrap();
    let mut s = Store::new(&engine);
    for shared in [false,true] {
        let m = s.create_memory(MemoryType {
            shared, limits: Limits::new(1,Some(1)), ..Default::default()
        }).unwrap();
        for (off,n) in [(65535,1),(65536,0),(65535,2),(65537,0),(u64::MAX,0),(u64::MAX,2)] {
            report(s.write_memory(m,off,&[42,43][..n]));
            report(s.read_memory(m,off,n));
        }
        assert_eq!(s.read_memory(m,65535,1).unwrap(),[42]);
    }
    for (shift,max) in [(16,(1u64<<48)-1),(16,1<<48),(16,u64::MAX),(0,u64::MAX)] {
        report(s.create_memory(MemoryType { shared:true, index_type: IndexType::I64,
            limits: Limits::new(0,Some(max)), page_size_log2:shift }));
    }
    let mut cfg = Config::default();
    cfg.limits.max_store_objects = 2;
    let engine = Engine::new(cfg).unwrap();
    let mut s = Store::new(&engine);
    let first = s.create_extern_ref(7).unwrap();
    let second = s.create_extern_ref(8).unwrap();
    let ty = GlobalType { value: ValType::I32, mutable: false };
    report(s.create_global(ty,Value::I32(1)));
    s.release_published(&[first]);
    s.collect().unwrap();
    report(s.extern_identity(first));
    assert_eq!(s.extern_identity(second).unwrap(),Some(8));
    let next = s.create_extern_ref(9).unwrap();
    report(s.extern_identity(first));
    assert_eq!(s.extern_identity(next).unwrap(),Some(9));
    s.release_published(&[next]);
    s.collect().unwrap();
    report(s.create_global(ty,Value::I32(2)));
}
fn memory(path: std::ffi::OsString) {
    let data = std::fs::read(path).unwrap();
    let mut rest = data.as_slice();
    fn number(bytes: &mut &[u8]) -> u64 {
        let (part,tail) = bytes.split_at(8);
        *bytes = tail;
        u64::from_le_bytes(part.try_into().unwrap())
    }
    while !rest.is_empty() {
        let mut cfg = Config::default();
        cfg.limits.max_memory_pages = number(&mut rest);
        cfg.limits.max_memory_bytes = number(&mut rest);
        cfg.limits.max_store_memory_bytes = number(&mut rest);
        let first = number(&mut rest) as i64;
        let size = number(&mut rest) as usize;
        let (wasm,tail) = rest.split_at(size);
        rest = tail;
        let engine = Engine::new(cfg).unwrap();
        let module = engine.compile(wasm).unwrap();
        let mut s = Store::new(&engine);
        match Linker::new(&engine).instantiate(&mut s,&module) {
            Err(e) => report::<()>(Err(e)),
            Ok(inst) => {
                let External::Func(grow) = inst.export(&s,"grow").unwrap() else { panic!() };
                let mut results = Vec::new();
                for delta in [first,1,0] {
                    let RunOutcome::Returned(v) = s.invoke(grow,&[Value::I64(delta)]).unwrap() else { panic!() };
                    let [Value::I64(old)] = v[..] else { panic!() };
                    results.push(old);
                }
                println!("grow {} {} {}",results[0],results[1],results[2]);
            }
        }
    }
}
fn main() {
    if let Some(path) = std::env::args_os().nth(2) {
        hosts();
        return memory(path);
    }
    let data = std::fs::read(std::env::args_os().nth(1).unwrap()).unwrap();
    let mut rest = data.as_slice();
    fn word(bytes: &mut &[u8]) -> usize {
        let (pair,tail) = bytes.split_at(2);
        *bytes = tail;
        u16::from_le_bytes(pair.try_into().unwrap()) as usize
    }
    while !rest.is_empty() {
        let mut cfg = Config::default();
        cfg.limits.max_type_work = word(&mut rest);
        cfg.limits.max_canonical_type_bytes = word(&mut rest);
        cfg.limits.max_canonical_types = word(&mut rest);
        let engine = Engine::new(cfg).unwrap();
        for _ in 0..word(&mut rest) {
            let len = word(&mut rest);
            let (module,tail) = rest.split_at(len);
            rest = tail;
            match engine.compile(module) {
                Ok(_) => println!("ok"),
                Err(err) => println!("{:?} {}",err.kind,err.message),
            }
        }
    }
}
"""


def cases():
    # Type sections only. All of these modules must compile with ample budgets.
    types = {
        "empty": "01 4e00",
        "func": "01 600000",
        "explicit": "01 4e01 600000",
        "scalar": "01 60017f017e",
        "array": "01 5e7801",
        "self": "01 4e01 5f01630000",
        "mutable": "01 4e01 5f01630001",
        "exact": "01 4e01 5f0163620000",
        "shift": "02 600000 4e01 5f01630100",
        "mutual": "01 4e02 5f01630100 5f01630000",
        "separate": "02 5f01630000 5f01630000",
        "sub": "02 5000600000 4f0100600000",
        "together": "01 4e02 5000600000 4f0100600000",
        "cont": "02 600000 5d00",
        "desc": "01 4e04 4d025f00 4d035f00 4c005f00 4c015f00",
        "swap": "01 4e04 4d035f00 4d025f00 4c015f00 4c005f00",
        "moved": "02 600000 4e04 4d035f00 4d045f00 4c015f00 4c025f00",
    }
    modules = {}
    for name, hex_bytes in types.items():
        section = bytes.fromhex(hex_bytes)
        modules[name] = b"\0asm\1\0\0\0\1" + bytes([len(section)]) + section

    def scenarios():
        for name in modules:
            for work in range(14):
                yield work, 4096, 32, [name, name]
        # An earlier group may remain interned when a later group is rejected.
        # Retry it, then observe whether a distinct definition still fits.
        for names in ("empty func explicit scalar array func", "shift self func shift mutable exact self",
                      "mutual separate self mutual", "sub together sub", "cont func cont",
                      "desc moved swap desc func moved"):
            for count in range(10):
                yield 128, 4096, count, names.split()
            for limit in (0, 120, 136, 144, 240, 256, 264, 272, 360, 480, 600, 960, 1080):
                for cap in range(max(0, limit - 1), limit + 1):
                    yield 128, cap, 32, names.split()

    data = bytearray()
    labels = []
    for work, cap, count, names in scenarios():
        data.extend(struct.pack("<4H", work, cap, count, len(names)))
        for index, name in enumerate(names):
            module = modules[name]
            data.extend(struct.pack("<H", len(module)))
            data.extend(module)
            labels.append((work, cap, count, " ".join(names[:index + 1])))
    return data, labels


def memory_cases():
    def leb(n):
        return bytes([n]) if n < 128 else bytes([128 | (n & 127)]) + leb(n >> 7)

    data = bytearray()

    def add(flags, low, high, pages=4, per_memory=1 << 32, total=1 << 32, delta=1):
        # A memory64 module exporting grow(i64) -> i64.
        memory = bytes([1, flags]) + leb(low) + leb(high) + (b"\0" if flags & 8 else b"")
        module = (b"\0asm\1\0\0\0" + bytes.fromhex("0106 0160017e017e 0302 0100 05")
                  + leb(len(memory)) + memory + bytes.fromhex("0708 010467726f770000 0a08 010600200040000b"))
        data.extend(struct.pack("<5Q", pages, per_memory, total, delta, len(module)))
        data.extend(module)

    for flags in (5, 7, 13, 15):  # private/shared, standard/one-byte pages
        add(flags, 3, 6)
    for flags in (5, 13):
        add(flags, 5, 6)
    add(7, 0, 1 << 48)
    add(5, 1 << 48, 1 << 48)
    beyond = (1 << 26) + 1  # first 64 KiB page past the shared directory
    add(7, 0, beyond, 1 << 27, 1 << 43, 1 << 43, delta=beyond)
    add(7, beyond, beyond, 1 << 27, 1 << 43, 1 << 43)
    # Leave room for the grow function's frame in the Store budget.
    for flags, width, limit in ((5, 65536, 3), (15, 1, 4096)):
        for low in (limit, limit + 1):
            add(flags, low, limit + 3, pages=limit + 3, per_memory=limit * width)
            add(flags, low, limit + 3, pages=limit + 3, total=limit * width)
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    filters = ["canonical::", "t005_feature_", "t036_", "t038_", "t043_memory_", "t152_exact_", "t162_host_",
               "memory32_growth_stops_at_the_address_space"]
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--", *filters], cwd=root, text=True)
    if "test result: ok. 17 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        data, labels = cases()
        batch = tmp / "registry.bin"
        batch.write_bytes(data)
        probe = compile_probe(root, tmp, PROBE, all_features=False)
        rust = subprocess.check_output([probe, batch], text=True, timeout=30).splitlines()
        for case, expected in zip(labels, rust, strict=True):
            if case[0] == 13 and expected != "ok":
                raise AssertionError((case, expected))
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        exe = build_test(tmp, "canonical", goosew, bootstrap)
        goose = subprocess.check_output([exe, "--allow-files", "/", "--", batch], text=True, timeout=30).splitlines()
        diffs = [(case, r, g) for case, r, g in zip(labels, rust, goose, strict=True) if r != g]
        if diffs:
            raise AssertionError(f"{len(diffs)}/{len(labels)} different results, first cases {diffs[:10]}")
        hosts = build_test(tmp, "hosts", goosew, bootstrap)
        memories = tmp / "memory.bin"
        memories.write_bytes(memory_cases())
        expected = subprocess.check_output([probe, "hosts", memories], text=True, timeout=30).splitlines()
        actual = subprocess.check_output([hosts, "--allow-files", tmp, "--", memories], text=True, timeout=30).splitlines()
        errors = [(i, r, g) for i, (r, g) in enumerate(zip(expected, actual, strict=True)) if r != g]
        if errors:
            raise AssertionError(errors)
        print(f"17 Rust controls passed, {len(labels)} compilation and {len(actual)} host and guest results matched")


if __name__ == "__main__":
    main()

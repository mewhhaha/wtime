"""Run original Store interruption and recovery assertions on Rust and Goose images."""
import argparse
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile

CASES = (
    ("store_suite", "host_import_preserves_callee_saved_xmm8_13_across_c_abi"),
    ("store_suite", "wide_dynamic_callbacks_keep_simd_words_and_recover_after_a_trap"),
    ("store_suite", "snapshot_restore_preserves_grown_imports_without_replaying_start"),
    ("store_suite", "interrupt_finite_compute_and_reuse_store"),
    ("store_suite", "interrupt_handle_preempts_infinite_wasm_loop_and_recovers"),
    ("security_host_boundary", "epoch_interruption_preempts_live_native_loop_and_blocks_until_raised"),
    ("security_host_boundary", "stack_guard_overflow_recovers_with_single_frame_fault_pc_backtrace"),
    ("short_trap_guards", "short_guards_keep_the_first_trap_and_resume_cleanly"),
)


def functions(reference):
    root = reference / "tools/wtime-aot/host/tests"
    for source, name in CASES:
        text = (root / f"{source}.rs").read_text()
        start = text.index(f"fn {name}()")
        body = text[start:text.index("\n}", start)+2]
        if name.startswith("wide_dynamic"):
            # Wrap the original host callback in a real guest call. The ninth
            # vector arrives on the stack, after the eight argument registers.
            params = " ".join(["v128"]*9)
            results = " ".join(["v128"]*5)
            loads = " ".join(f"local.get {i}" for i in range(9))
            wat = f"""(module
              (type $sig (func (param {params}) (result {results})))
              (import "host" "wide" (func $callback (type $sig)))
              (func (export "wide") (type $sig) {loads} call $callback))"""
            yield name, body, wat
            continue
        wat, = re.findall(r'r#"(.*?)"#', body, re.S)
        if source == "short_trap_guards":
            # Use its execution assertions on ARM. The JNE check is x64-only.
            step, = re.findall(r'let step =\s*"([^"]+)";', body)
            count = int(re.search(r'const STEPS: usize = (\d+);', body)[1])
            wat = wat.replace("{}", step * count)
        yield name, body, wat
        if name.startswith("stack_guard_"):
            # Keep the original assertion on the faulting PC and post-trap
            # recovery. Exercise an additional 20 KiB frame in the compiler.
            expanded = wat.replace("(type $fn1)\n", "(type $fn1) (local " + "i64 " * 2500 + ")\n", 1)
            assert expanded != wat
            yield name + "_large_frame", body.replace(name, name + "_large_frame"), expanded


    # The budget test constructs three modules in the same Store. Keep the
    # original assertions, using a distinct compiled image for each module.
    text = (root / "store_suite.rs").read_text()
    name = "aggregate_linear_memory_budget_tracks_guest_growth_and_last_owner"
    start = text.index(f"fn {name}()")
    body = text[start:text.index("\n}", start)+2]
    modules = re.findall(r'let (\w+) = Module::new\(.*?parse_wat\(\s*(?:r#)?"(.*?)"#?\s*,?\s*\),\s*\)\s*.unwrap\(\);', body, re.S)
    assert [key for key, _ in modules] == ["failed", "owner", "guest"]
    for key, wat in modules:
        body = re.sub(rf'let {key} = Module::new\(.*?\.unwrap\(\);',
                      f'let {key} = load(&engine, "{name}_{key}");', body, count=1, flags=re.S)
        yield name + "_" + key, body if key == "guest" else "", wat

    yield "second_memory", """fn second_memory() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "second_memory");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let grow = inst.get_typed_func::<i32, i32>(&mut store, "grow").unwrap();
        assert_eq!(grow.call(&mut store, 1).unwrap(), 1);
        assert_eq!(grow.call(&mut store, 1).unwrap(), -1);
        let run = inst.get_typed_func::<(), i32>(&mut store, "run").unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), 44);
    }""", """(module (memory $a 1) (memory $b 1 2)
        (data (memory $b) (i32.const 0) "*")
        (func (export "grow") (param i32) (result i32) local.get 0 memory.grow $b)
        (func (export "run") (result i32)
          (memory.copy $a $b (i32.const 0) (i32.const 0) (i32.const 1))
          (i32.store $b (i32.const 65536) (memory.size $b))
          (i32.add (i32.load $a (i32.const 0)) (i32.load $b (i32.const 65536)))))"""

    yield "global_owner", "", """(module
        (global $n (export "n") (mut i64) (i64.const 2))
        (global $v (export "v") (mut v128) (v128.const i64x2 7 11))
        (table (export "table") 1 funcref) (elem (i32.const 0) $read)
        (func $read (result i64)
          (i64.add (global.get $n) (i64x2.extract_lane 1 (global.get $v))))
        (func (export "init") (global.set $n (i64.add (global.get $n) (i64.const 1)))))"""
    yield "global_peer", """fn global_peer() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let owner = load(&engine, "global_owner");
        let peer = load(&engine, "global_peer");
        let inst = Instance::new(&mut store, &owner, &[]).unwrap();
        let imports = ["n", "v", "table", "init"].map(|name| inst.get_export(&mut store, name).unwrap());
        let client = Instance::new(&mut store, &peer, &imports).unwrap();
        let run = client.get_typed_func::<(), i64>(&mut store, "run").unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), 14);
        assert_eq!(run.call(&mut store, ()).unwrap(), 18);
    }""", """(module
        (type $read (func (result i64)))
        (import "o" "n" (global $n (mut i64)))
        (import "o" "v" (global $v (mut v128)))
        (import "o" "table" (table 1 funcref))
        (import "o" "init" (func $start))
        (start $start)
        (func (export "run") (result i64)
          (call_indirect (type $read) (i32.const 0))
          (global.set $n (i64.add (global.get $n) (i64.const 1)))
          (global.set $v (i64x2.add (global.get $v) (v128.const i64x2 0 3)))))"""

    kinds = ["i32", "f32", "v128", "i64", "f64"] * 5
    types = " ".join(kinds)
    loads = " ".join(f"local.get {i}" for i in range(len(kinds)))
    wat = f"""(module
       (type $sig (func (param {types}) (result {types})))
       (table 1 funcref) (elem (i32.const 0) $echo)
       (func $echo (type $sig) {loads})
       (func (export "run") (type $sig) {loads} i32.const 0 call_indirect (type $sig)))"""
    yield "mixed_spills", """fn mixed_spills() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "mixed_spills");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let f = inst.get_func(&mut store, "run").unwrap();
        let mut inputs = Vec::new();
        for n in 1..=5 {
            inputs.extend([Val::I32(-n), Val::F32(0x7fc00000 + n as u32),
                Val::V128(u128::MAX / 7 + n as u128), Val::I64(-(n as i64) << 45),
                Val::F64(0x8000000000000000 + n as u64)]);
        }
        let mut out = vec![Val::I32(0); inputs.len()];
        f.call(&mut store, &inputs, &mut out).unwrap();
        assert_eq!(format!("{inputs:?}"), format!("{out:?}"));
    }""", wat


def prepare(compiler, reference, folder):
    folder.mkdir(exist_ok=True, parents=True)
    flags = ["--enable-threads"]
    if "--enable-multi-memory" in subprocess.check_output(["wat2wasm", "--help"], text=True):
        flags.append("--enable-multi-memory")
    for name, _, wat in functions(reference):
        src = folder / f"{name}.wasm"
        subprocess.run(["wat2wasm", *flags, "-", "-o", src], input=wat.encode(), check=True)
        for target in ("aarch64-linux", "aarch64-macos"):
            image = folder / f"{name}.{target}.cwasm"
            option = "epoch" if name.startswith("epoch_") else "default"
            subprocess.run([compiler, "--allow-files", "/", "--", src, image, target, option], check=True)


def adapter(reference):
    text = (reference / "tools/wtime-aot/host/tests/store_suite.rs").read_text()
    result = """#![allow(unused_imports)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wtime_aot_host::{Engine, Config, Instance, Caller, Collector, Store, Memory, MemoryType, OptLevel, Module, Trap, Linker, Extern, Val, ValType, StoreLimitsBuilder, Rooted, EqRef};

fn load(engine: &Engine, name: &str) -> Module {
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    if std::env::var("EXT").unwrap() == "wasm" {
        return Module::new(engine, std::fs::read(dir.join(format!("{name}.wasm"))).unwrap()).unwrap();
    }
    let os = std::env::consts::OS;
    let bytes = std::fs::read(dir.join(format!("{name}.aarch64-{os}.cwasm"))).unwrap();
    // Only the companion compiler job in this workflow supplies images.
    unsafe { Module::deserialize(engine, &bytes) }.unwrap()
}
"""
    start = text.index("fn default_engine()")
    result += text[start:text.index("\n}", start)+2]
    for name, body, _ in functions(reference):
        if not body:
            continue
        load = f'let module = load(&engine, "{name}");'
        if name.startswith("wide_dynamic"):
            body = body.replace("    let args =", f"""
    {load}
    let mut linker = Linker::new(&engine);
    linker.define(&store, "host", "wide", callback).unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let callback = inst.get_func(&mut store, "wide").unwrap();
    let args =""")
        elif "let module = load(" in body or name.startswith("aggregate_linear_") or name == "global_peer":
            pass
        elif name.startswith("short_guards"):
            body = body[:body.index("let step =")] + body[body.index("let mut config"):]
            body = body[:body.index("let module =")] + load + "\n    " + body[body.index("#[derive(Default)]"):]
        elif "let wasm = parse_wat(" in body:
            body = body[:body.index("let wasm = parse_wat(")] + load + body.split("Module::new(&engine, &wasm).unwrap();", 1)[1]
        else:
            start = body.index("let module = Module::new(")
            end = body.index(".unwrap();", start)+len(".unwrap();")
            body = body[:start] + load + body[end:]
        result += "\n#[test]\n" + body + "\n"
    return result


def execute(deps, reference, folder):
    assert platform.machine().lower() in {"aarch64", "arm64"}
    with tempfile.TemporaryDirectory() as td:
        src = Path(td) / "original.rs"
        src.write_text(adapter(reference))
        binary = src.with_suffix("")
        lib, = deps.glob("libwtime_aot_host-*.rlib")
        subprocess.run(["rustc", "+1.99.0", "--edition=2024", "--test", src, "-o", binary,
                        "-L", f"dependency={deps}", "--extern", f"wtime_aot_host={lib}"], check=True)
        for ext in ("wasm", "cwasm"):
            subprocess.run([binary, "--test-threads=1"], timeout=60, check=True,
                           env=dict(os.environ, IMAGE_DIR=str(folder.resolve()), EXT=ext))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", type=Path, help="Goose test_arm_store compiler")
    mode.add_argument("--execute", type=Path, help="Rust debug/deps for the native ARM64 runner")
    parser.add_argument("reference", type=Path)
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    if args.prepare:
        prepare(args.prepare.resolve(), args.reference, args.folder)
    else:
        execute(args.execute.resolve(), args.reference, args.folder)

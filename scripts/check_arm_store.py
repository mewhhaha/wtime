"""Run original Store interruption and recovery assertions on Rust and Goose images."""
import argparse
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile

CASES = (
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


def prepare(compiler, reference, folder):
    folder.mkdir(exist_ok=True, parents=True)
    for name, _, wat in functions(reference):
        src = folder / f"{name}.wasm"
        subprocess.run(["wat2wasm", "-", "-o", src], input=wat.encode(), check=True)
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
use wtime_aot_host::{Engine, Config, Instance, Caller, Collector, Store, Memory, MemoryType, OptLevel, Module, Trap, Linker, Extern};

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
        load = f'let module = load(&engine, "{name}");'
        if name.startswith("short_guards"):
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

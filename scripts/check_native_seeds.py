"""Add Goose image execution to Rust's original seven seeded AOT differential tests."""
import argparse
from collections import Counter
import os
from pathlib import Path
import re
import subprocess
import tempfile

from check_run_original import dependencies

# The Rust tests still run their full comparison first. The same decoded
# state, GC stress logic and snapshot comparator also check a Goose image.
COMPILE = r'''
    let dir = PathBuf::from(env::var_os("IMAGE_DIR").unwrap());
    let src = dir.join("seed.wasm");
    let dst = dir.join("seed.cwasm");
    fs::write(&src, wasm).unwrap();
    if dst.exists() { fs::remove_file(&dst).unwrap(); }
    let output = Command::new(env::var_os("GOOSE_RUN").unwrap())
        .arg("compile").arg(&src).arg("-o").arg(&dst).output().unwrap();
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(1) && msg.trim_end().ends_with(": unsupported x64 Store module") {
            println!("GOOSE unsupported {label}");
            return Ok(());
        }
        return Err(format!("[{label}] Goose compiler failed: {output:?}"));
    }
    // Only deserialize a fresh image produced by our local compiler.
    let image = fs::read(&dst).unwrap();
    let snap_none = run_goose_host(&image, OptLevel::None, false, None)?;
    if !snap_none.state_matches(&oracle.decoded) {
        return Err(format!("[{label}] mismatch Decoded vs Goose: decoded={:?} goose={:?}",
                           oracle.decoded, snap_none));
    }
'''


def add_goose(source):
    start = source.index("fn run_aot_host(")
    end = source.index("\n}", start) + 2
    run = source[start:end]
    assert run.count("Module::new(&engine, wasm)") == 1
    run = run.replace("fn run_aot_host(", "fn run_goose_host(").replace(
        "Module::new(&engine, wasm)", "unsafe { Module::deserialize(&engine, wasm) }")
    start = source.index("    if run_inc_gc {", source.index("fn evaluate_case("))
    end = source.index("    if let Some(ref prof)", start)
    stress = source[start:end]
    assert stress.count("run_aot_host(wasm,") == 1
    stress = stress.replace("run_aot_host(wasm,", "run_goose_host(&image,")
    stress = stress.replace("AOT(None)", "Goose").replace("AOT(IncrementalGC)", "Goose(IncrementalGC)")
    marker = "    verify_aarch64_compile(wasm, pgo)?;\n"
    assert source.count(marker) == 1
    return source.replace(marker, marker + COMPILE + stress + '    println!("GOOSE passed {label}");\n') + "\n" + run


def check(host, runner, tmp, allow_known):
    libs = dependencies(host)
    test = tmp / "seeds.rs"
    test.write_text(add_goose((host / "tests/aot_diff_fuzz.rs").read_text()))
    binary = tmp / "seeds"
    cmd = ["rustc", "--edition", "2024", "--test", test, "-L",
           f"dependency={libs['wtime_aot'].parent}", "-o", binary]
    for name in ("wtime_aot_host", "wtime_aot", "wtime_types", "wtime_validate"):
        cmd += ["--extern", f"{name}={libs[name]}"]
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(host), IMAGE_DIR=str(tmp), GOOSE_RUN=str(runner))
    subprocess.run(cmd, env=env, check=True, cwd=host)
    result = subprocess.run([binary, "--test-threads=1", "--nocapture"], cwd=host, env=env,
                            timeout=300, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    print(result.stdout, flush=True)
    result.check_returncode()
    rows = re.findall(r"GOOSE (passed|unsupported) (\S+)", result.stdout)
    families = ("scalar", "multi_memory", "simd", "gc_descriptors", "exceptions", "atomics", "indirect_cont")
    expected = {f"{family}:seed={i*0x1001}:round={r}" for i, family in enumerate(families, 1)
                for r in range(8)}
    expected.update(("state_return", "state_trap", "state_exn"))
    seen = Counter(label for _, label in rows)
    assert seen == Counter(expected), (seen.keys() ^ expected, seen)
    blocked = {label for status, label in rows if status == "unsupported"}
    known = {label for label in expected if label.startswith("indirect_cont:")}
    for label in sorted(blocked):
        print(f"UNSUPPORTED: {label}")
    passed = {label for status, label in rows if status == "passed"}
    states = sum(label.startswith("state_") for label in passed)
    print(f"{len(passed)-states}/56 generated Goose images and {states}/3 state checks matched")
    if blocked and (not allow_known or not blocked <= known):
        raise SystemExit("Goose did not compile every required seed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_store", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--allow-known", action="store_true", help="allow the listed compile gaps")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        check(args.rust_store.resolve() / "tools/wtime-aot/host", args.runner.resolve(strict=True),
              Path(work).resolve(), args.allow_known)

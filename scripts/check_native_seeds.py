"""Add Goose image and Store execution to Rust's original seven seeded AOT differential tests."""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

import build
from check_run_original import dependencies
from test import build_linux_test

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
        return Err(format!("[{label}] Goose compiler failed: {output:?}"));
    }
    // Only deserialize a fresh image produced by our local compiler.
    let image = fs::read(&dst).unwrap();
    let rust_dst = dir.join("rust.cwasm");
    let engine = Engine::new(&build_host_config(OptLevel::Speed, false, None)).unwrap();
    let module = Module::new(&engine, wasm).unwrap();
    fs::write(&rust_dst, module.serialize().unwrap()).unwrap();
    for path in [&rust_dst, &dst] {
        let actual = goose_snapshot(path);
        if !actual.state_matches(&oracle.decoded) {
            return Err(format!("[{label}] {} on Goose Store: decoded={:?} goose={actual:?}",
                               path.display(), oracle.decoded));
        }
    }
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


def check(host, runner, tmp, goosew, bootstrap):
    libs = dependencies(host)
    test = tmp / "seeds.rs"
    client = build_linux_test(tmp, "memory_links", goosew, bootstrap)
    adapter = Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/seed_store.rs.in"
    test.write_text(add_goose((host / "tests/aot_diff_fuzz.rs").read_text()) + "\n" + adapter.read_text())
    binary = tmp / "seeds"
    cmd = ["rustc", "--edition", "2024", "--test", test, "-L",
           f"dependency={libs['wtime_aot'].parent}", "-o", binary]
    for name in ("wtime_aot_host", "wtime_aot", "wtime_types", "wtime_validate"):
        cmd += ["--extern", f"{name}={libs[name]}"]
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(host), IMAGE_DIR=str(tmp),
               GOOSE_RUN=str(runner), GOOSE_STORE=str(client))
    subprocess.run(cmd, env=env, check=True, cwd=host)
    result = subprocess.run([binary, "--test-threads=1", "--nocapture"], cwd=host, env=env,
                            timeout=300, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    print(result.stdout, flush=True)
    result.check_returncode()
    rows = re.findall(r"GOOSE passed (\S+)", result.stdout)
    families = ("scalar", "multi_memory", "simd", "gc_descriptors", "exceptions", "atomics", "indirect_cont")
    expected = {f"{family}:seed={i*0x1001}:round={r}" for i, family in enumerate(families, 1)
                for r in range(8)}
    expected.update(("state_return", "state_trap", "state_exn"))
    seen = Counter(rows)
    assert seen == Counter(expected), (seen.keys() ^ expected, seen)
    print("56/56 generated cases and 3/3 state checks matched on both Stores with both compilers")

    # The ignored libtest entrypoint is the original Python suite's batch
    # driver. Its five rounds use a separate generator and seed.
    batch = host.parents[2] / "tools/checks/fuzz_aot.py"
    result = subprocess.run([sys.executable, "-B", batch, "--runner", binary, "--timeout", "300"],
                            cwd=host, env=env, stdout=subprocess.PIPE, text=True, timeout=330)
    print(result.stdout, flush=True)
    result.check_returncode()
    report = json.loads(result.stdout)
    assert report["families"] == list(families) and report["seed"] == 500 and report["rounds"] == 5
    assert report["ok"] == report["cases"] == 35 and not report["failures"], report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_store", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        check(args.rust_store.resolve() / "tools/wtime-aot/host", args.runner.resolve(strict=True),
              Path(work).resolve(), build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))

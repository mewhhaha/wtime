#!/usr/bin/env python3
"""Replay all 35 Rust execution::register library tests and compare register IR, lowering, move plans, prepared modules and cache budgets against Goose."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from test import build_test


REG_OBSERVER = r"""
#[test]
fn reg_capture() {
    use std::io::Write;
    let base = std::path::PathBuf::from(std::env::var_os("WTIME_CASES").unwrap());
    let mut out = std::io::BufWriter::new(std::fs::File::create(base.join("reference")).unwrap());

    // Exact P130 4096-graph aggregate checksum
    let mut seed = 0x123456789abcdef0u64;
    let (mut steps, mut cycles, mut work, mut bytes) = (0usize, 0usize, 0usize, 0usize);
    for case in 0..4096 {
        let count = 2 + case % 7;
        let mut reqs = Vec::new();
        for to in 0..count {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            reqs.push(super::lower::EdgeMove {
                from: (seed >> 32) as u32 % count as u32,
                to: to as u32,
                ty: super::ir::NumericType::I32,
            });
        }
        let mut bdg = super::ir::Budget::new(100_000, 1024 * 1024);
        let plan = super::control::MovePlan::prepare(&reqs, count as u32, &mut bdg).unwrap();
        steps += plan.steps().len();
        cycles += plan.steps().iter().filter(|s| matches!(s, super::control::MoveStep::Save { .. })).count();
        work += plan.costs().0;
        bytes += plan.costs().1;
    }
    writeln!(out, "p130_graphs {steps} {cycles} {work} {bytes}").unwrap();

    // Exact P133/P134 66-body FIFO cache accounting checksum on integer_ops.wasm
    let engine = crate::Engine::new(crate::Config {
        features: crate::FeatureSet::all_phase3_core(),
        ..crate::Config::default()
    }).unwrap();
    let int_bytes = std::fs::read(base.join("integer_ops.wasm")).unwrap();
    let int_mod = engine.compile(&int_bytes).unwrap();
    let cache = super::cache::Cache::with_threshold(&int_mod, 1).unwrap();
    let oh64 = cache.test_budget().2;
    let p0 = cache.enter(&int_mod, 0).unwrap();
    let p0_bytes = p0.retained_bytes();
    for body in 1..64 {
        assert!(cache.enter(&int_mod, body).is_some());
    }
    let a64 = cache.enter(&int_mod, 64).unwrap();
    drop(a64);
    drop(p0);
    let fin = cache.test_budget();
    writeln!(out, "cache_fifo {} {} {} {} {}", oh64, p0_bytes, fin.0, fin.1, fin.2).unwrap();

    // Whole-corpus register PreparedModule comparison across all fixtures
    let mut cfg = crate::Config {
        features: crate::FeatureSet::all_phase3_core(),
        ..crate::Config::default()
    };
    cfg.limits.max_locals = 70001;
    let corpus_eng = crate::Engine::new(cfg).unwrap();
    for path in std::fs::read_to_string(base.join("paths")).unwrap().lines() {
        let raw = std::fs::read(path).unwrap();
        let m = corpus_eng.compile(&raw).unwrap();
        write!(out, "regmod").unwrap();
        if let Some(pm) = PreparedModule::prepare(&m) {
            write!(out, " {} {}", m.data.inner.decoded().code.len(), pm.count()).unwrap();
            for body in 0..m.data.inner.decoded().code.len() {
                if let Some(f) = pm.function(body) {
                    let p = &f.lowered.program;
                    let (pw, pb) = p.costs();
                    let ec: usize = f.edges.iter().map(Vec::len).sum();
                    write!(out, " P.{}.{}.{}.{}.{}.{}.{}",
                           p.instruction_count(), p.slots(), pw, pb,
                           f.lowered.work, f.lowered.retained_bytes, ec).unwrap();
                } else {
                    write!(out, " -").unwrap();
                }
            }
        }
        writeln!(out).unwrap();
    }
}
"""


def collect(root: Path, tmp: Path) -> list[Path]:
    work = tmp / "rust"
    work.mkdir()
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copyfile(root / name, work / name)
    for name in ["crates", "tools/wtime-conformance"]:
        shutil.copytree(root / name, work / name, ignore=shutil.ignore_patterns("target"))
    crate = work / "crates/wtime-runtime"
    with (crate / "src/execution/register/execute.rs").open("a") as f:
        f.write(REG_OBSERVER)
    fixtures = root / "crates/wtime-runtime/tests/fixtures"
    shutil.copyfile(fixtures / "performance/p061/integer_ops.wasm", tmp / "integer_ops.wasm")
    paths = sorted((fixtures / "performance").rglob("*.wasm"))
    paths.append(fixtures / "feature_profiles/reference_types.wasm")
    (tmp / "paths").write_text("".join(f"{p}\n" for p in paths))
    env = dict(os.environ, WTIME_CASES=str(tmp), CARGO_TARGET_DIR=str(work / "target"))
    tests = subprocess.check_output(
        ["cargo", "test", "--locked", "--lib", "--all-features", "--",
         "execution::register::ir::tests::",
         "execution::register::lower::tests::",
         "execution::register::control::tests::",
         "execution::register::cache::tests::",
         "execution::register::execute::tests::",
         "execution::register::execute::p144_private::",
         "execution::register::execute::reg_capture"],
        text=True, cwd=crate, env=env,
    )
    if "36 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    return paths


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        paths = collect(root, tmp)
        rust = (tmp / "reference").read_text().splitlines()
        exe = build_test(tmp, "register", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        fixtures = root / "crates/wtime-runtime/tests/fixtures"
        goose = subprocess.check_output(
            [exe, "--allow-files", fixtures, "--allow-files", tmp, "--", fixtures, *paths],
            text=True, timeout=180,
        ).splitlines()
        if len(rust) != len(goose):
            raise AssertionError(f"row count mismatch: Rust {len(rust)} vs Goose {len(goose)}")
        if rust[0] != goose[0] or rust[1] != goose[1]:
            raise AssertionError(f"summary differs:\n  Rust:  {rust[:2]}\n  Goose: {goose[:2]}")
        reg_r = rust[2:]
        reg_g = goose[2:]
        if len(reg_r) != len(paths):
            raise AssertionError(f"expected {len(paths)} module rows, got {len(reg_r)}")
        mods_ok = prepared = declined = 0
        for i, (r, g) in enumerate(zip(reg_r, reg_g, strict=True)):
            if r != g:
                raise AssertionError(f"module {i} ({paths[i].name}) differs:\n  Rust:  {r[:240]}\n  Goose: {g[:240]}")
            toks = r.split()
            if len(toks) > 1:
                mods_ok += 1
                prepared += int(toks[2])
                declined += int(toks[1]) - int(toks[2])
        if (mods_ok, prepared, declined) != (161, 472, 155):
            raise AssertionError(f"unexpected prepared module coverage: {(mods_ok, prepared, declined)}")
        print(f"35 Rust register controls passed; {rust[0]}; {rust[1]}")
        print(f"{mods_ok}/{len(paths)} prepared modules matched byte-for-byte ({prepared} prepared bodies, {declined} declined)")


if __name__ == "__main__":
    main()

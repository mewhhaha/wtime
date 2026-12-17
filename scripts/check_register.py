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


# Expose the private recipe only in the temporary Rust test build.
IR_OBSERVER = r"""
#[cfg(test)]
impl RegisterFunction {
    pub(super) fn captured_draft(&self) -> &Draft { &self.draft }
}
"""

REG_OBSERVER = r"""
#[cfg(test)]
fn capture_moves(out: &mut impl std::io::Write, plan: &MovePlan) {
    use super::control::{MoveSource, MoveStep};
    let (work, bytes) = plan.costs();
    write!(out, " M.{work}.{bytes}.{}", plan.scratch_slots()).unwrap();
    for step in plan.steps() {
        match step {
            MoveStep::Save { from, ty } => write!(out, " S.{from}.{ty:?}"),
            MoveStep::Copy { from: MoveSource::Slot(src), to, ty } => write!(out, " C.{src}.{to}.{ty:?}"),
            MoveStep::Copy { from: MoveSource::Scratch, to, ty } => write!(out, " R.{to}.{ty:?}"),
        }.unwrap();
    }
}

#[cfg(test)]
fn capture_body(out: &mut impl std::io::Write, f: &PreparedFunction) {
    use super::ir::{Operation::*, Constant};
    let draft = f.lowered.program.captured_draft();
    for (pc, op) in draft.operations.iter().enumerate() {
        let e = &draft.events[pc];
        write!(out, " @{}.{}.{}.{}.{}.{}.{}.{}", e.source_pc, e.opcode, e.fuel_charge,
               u8::from(e.cancellation_checkpoint), e.stack.start, e.stack.end,
               e.successors.start, e.successors.end).unwrap();
        match op {
            ExitToDecoded => write!(out, " decoded"),
            Move { from, to, ty } => write!(out, " move.{from}.{to}.{ty:?}"),
            Const { constant, to } => write!(out, " const.{constant}.{to}"),
            Unary { opcode, from, to, input, result } =>
                write!(out, " unary.{opcode}.{from}.{to}.{input:?}.{result:?}"),
            Binary { opcode, left, right, to, input, result } =>
                write!(out, " binary.{opcode}.{left}.{right}.{to}.{input:?}.{result:?}"),
            Jump { target } => write!(out, " jump.{target}"),
            Branch { condition, yes, no } => write!(out, " branch.{condition}.{yes}.{no}"),
            Table { selector, targets } => write!(out, " table.{selector}.{}.{}", targets.start, targets.end),
            Memory { argument, address, value } => write!(out, " memory.{argument}.{address}.{value}"),
            Exit { results } => write!(out, " exit.{}.{}", results.start, results.end),
        }.unwrap();
        for edge in &f.edges[pc] {
            write!(out, " E.{}", edge.target).unwrap();
            capture_moves(out, &edge.moves);
        }
    }
    for c in &draft.constants {
        match c {
            Constant::I32(x) => write!(out, " K.I32.{x}"),
            Constant::I64(x) => write!(out, " K.I64.{x}"),
            Constant::F32(x) => write!(out, " K.F32.{x}"),
            Constant::F64(x) => write!(out, " K.F64.{x}"),
        }.unwrap();
    }
    for x in &draft.stack_slots { write!(out, " V.{}.{:?}", x.slot, x.ty).unwrap(); }
    for x in &draft.memory { write!(out, " A.{}.{}.{}", x.memory, x.offset, x.align).unwrap(); }
    for x in &draft.targets { write!(out, " T.{x}").unwrap(); }
    for x in &draft.results { write!(out, " O.{x}").unwrap(); }
}

#[test]
fn reg_capture() {
    use std::io::Write;
    let base = std::path::PathBuf::from(std::env::var_os("WTIME_CASES").unwrap());
    let mut out = std::io::BufWriter::new(std::fs::File::create(base.join("reference")).unwrap());

    // Keep individual schedules. Totals alone cannot detect reordered moves.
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
        write!(out, "graph {case}").unwrap();
        capture_moves(&mut out, &plan);
        writeln!(out).unwrap();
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
                    capture_body(&mut out, f);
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
    with (crate / "src/execution/register/ir.rs").open("a") as f:
        f.write(IR_OBSERVER)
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
        for case in range(4096):
            if not rust[case].startswith(f"graph {case} ") or rust[case] != goose[case]:
                raise AssertionError(f"graph {case} differs:\n  Rust:  {rust[case]}\n  Goose: {goose[case]}")
        rust, goose = rust[4096:], goose[4096:]
        if rust[0] != goose[0] or rust[1] != goose[1]:
            raise AssertionError(f"summary differs:\n  Rust:  {rust[:2]}\n  Goose: {goose[:2]}")
        reg_r = rust[2:]
        reg_g = goose[2:]
        if len(reg_r) != len(paths):
            raise AssertionError(f"expected {len(paths)} module rows, got {len(reg_r)}")
        mods_ok = prepared = declined = operations = edges = 0
        for i, (r, g) in enumerate(zip(reg_r, reg_g, strict=True)):
            if r != g:
                pos = next((j for j, (a, b) in enumerate(zip(r, g)) if a != b), min(len(r), len(g)))
                span = slice(max(0, pos - 100), pos + 100)
                raise AssertionError(f"module {i} ({paths[i].name}) differs at {pos}:\n"
                                     f"  Rust:  {r[span]}\n  Goose: {g[span]}")
            operations += r.count(" @")
            edges += r.count(" E.")
            toks = r.split()
            if len(toks) > 1:
                mods_ok += 1
                prepared += int(toks[2])
                declined += int(toks[1]) - int(toks[2])
        if (mods_ok, prepared, declined) != (161, 472, 155):
            raise AssertionError(f"unexpected prepared module coverage: {(mods_ok, prepared, declined)}")
        print(f"35 Rust register controls passed; {rust[0]}; {rust[1]}")
        print(f"{mods_ok}/{len(paths)} module records matched ({prepared} prepared bodies, {declined} declined, "
              f"{operations} operations, {edges} edges)")


if __name__ == "__main__":
    main()

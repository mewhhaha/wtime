#!/usr/bin/env python3
"""Replay P019 and P021 with the original modules and check optional plan charges."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


PROBE = r"""
use wtime_runtime::*;
fn main() {
    let mut cfg = Config::default();
    cfg.features = FeatureSet::all_phase3_core();
    cfg.limits.max_locals = 70_001;
    let baseline = Engine::new(cfg.clone()).unwrap();
    // In a non-test Rust build Decoded retains only bounds. Compact
    // requests the optional plans at compilation.
    let planned = Engine::with_execution_policy(cfg,ExecutionPolicy::Compact).unwrap();
    let mut args = std::env::args_os().skip(1);
    let mut keys = Vec::new();
    for op in 0..=u16::MAX {
        let e = classify(op);
        keys.push(e.family as u8 | (e.may_trap as u8) << 3 | (e.roots as u8) << 4
                  | (e.materialize as u8) << 5 | (e.logical_call as u8) << 6);
    }
    std::fs::write(args.next().unwrap(),keys).unwrap();
    for path in args {
        let bytes = std::fs::read(path).unwrap();
        let m = baseline.compile(&bytes).unwrap();
        let p = planned.compile(&bytes).unwrap();
        println!("{} {}",m.function_plan_bytes(),p.function_plan_bytes());
    }
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--", "p019_", "p021_"],
                                    cwd=root, text=True)
    if "test result: ok. 10 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    path = root / "tests/fixtures/performance"
    inputs = [path / f"{name}.wasm" for name in [
        "cursor/store_successor", "cursor/multivalue_branch", "plans/wide_local",
        "plans/nested_multivalue", "cursor/root_after_restore", "branch/try_table_normal",
        "borrow/vector_immediates", "branch/loop_params_br_table", "branch/captured_try_table_four",
    ]]
    inputs += sorted(set(path.rglob("*.wasm")) - set(inputs))
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        # classify is private. Compile the exact enum, struct and classifier
        # from the pinned checkout alongside the public Module probe.
        effects = (root / "src/execution/effects.rs").read_text()
        start = effects.index("#[derive")
        end = effects.rindex("#[derive", start, effects.index("struct SourceOrigin"))
        # No-parameter void functions cost 1 work unit plus 3 per
        # instruction including end. Empty bodies cost 64 bytes each
        # in addition to the 40-byte directory.
        fixtures = len(inputs)
        for name, body in [
            ("work-fit", "(func " + "nop " * 33_332 + ")"),
            ("work-over", "(func " + "nop " * 33_333 + ")"),
            ("bytes-fit", "(func)" * 16_383),
            ("bytes-over", "(func)" * 16_384),
        ]:
            wat = tmp / f"{name}.wat"
            wat.write_text(f"(module {body})")
            module = wat.with_suffix(".wasm")
            subprocess.run([args.reference.resolve() / "target/debug/wtime-conformance",
                            "encode", wat, "-o", module], check=True)
            inputs.append(module)
        probe = compile_probe(root, tmp, PROBE + effects[start:end])
        keys = tmp / "effects.bin"
        rust = subprocess.check_output([probe, keys, *inputs], text=True, timeout=30).splitlines()
        exe = build_test(tmp, "plans", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        goose = subprocess.check_output([exe, "--allow-files", path, "--allow-files", tmp, "--", keys, *inputs],
                                        text=True, timeout=30).splitlines()
        for module, r, g in zip(inputs, rust, goose, strict=True):
            if r != g:
                raise AssertionError(f"{module.name} plan bytes, Rust {r} and Goose {g}")
        print(f"10 Rust tests passed, 65536 effects, {fixtures} plan comparisons and four budget boundaries matched")


if __name__ == "__main__":
    main()

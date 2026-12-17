#!/usr/bin/env python3
"""Replay all 240 deterministic Rust execution cases on a Goose Store."""
import argparse
from collections import Counter
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_fixture import capture_test
from test import build_test


# Keep the generators, RNG progression, normalization and cross-tier assertions
# intact. The observation point is after evaluation on Rust's default engine.
OBSERVE = r"""
                let dir = std::path::PathBuf::from(std::env::var_os("WTIME_MODULES").unwrap());
                let name = format!("{family_name}-{round}");
                if fuel.is_none() {
                    std::fs::write(dir.join(format!("{name}.wasm")), &wasm).unwrap();
                }
                let mut fields = match &expected {
                    NormOutcome::Returned(_) => vec!["Returned".into()],
                    NormOutcome::Exception(_) => vec!["Exception".into()],
                    NormOutcome::Error(kind, trap, message, _) => vec![
                        "Error".into(), format!("{kind:?}"), format!("{trap:?}"), message.clone()
                    ],
                };
                match &expected {
                    NormOutcome::Returned(vals) | NormOutcome::Exception(vals) |
                    NormOutcome::Error(_, _, _, vals) => fields.extend_from_slice(vals),
                }
                assert!(fields.iter().all(|s| !s.contains(['\n','\t','\r'])));
                let key = format!("{name}-{}", fuel.unwrap_or_default());
                std::fs::write(dir.join(format!("{key}.out")), fields.join("\t")).unwrap();
"""


def observe(source):
    marker = "let expected = eval_policy(ExecutionPolicy::Decoded, &wasm, fuel);"
    if source.count(marker) != 1:
        raise AssertionError("Rust observation point has changed")
    return source.replace(marker, marker + OBSERVE)


def capture(reference, tmp):
    root = reference.resolve() / "crates/wtime-runtime"
    name = "multi_tier_fuzz"
    capture_test(root, tmp, name, observe)
    cases = {}
    for family in ("scalar", "simd", "multi_memory", "gc_descriptors", "exceptions", "atomics"):
        for i in range(20):
            module = f"{family}-{i}"
            if not (tmp / f"{module}.wasm").is_file():
                raise AssertionError(f"missing module {module}")
            for out in tmp.glob(f"{module}-*.out"):
                fuel = int(out.stem.rsplit("-", 1)[1])
                cases[module, fuel] = out.read_text()
            fuels = [fuel for key, fuel in cases if key == module]
            if len(fuels) != 2 or min(fuels) != 0 or not 3 <= max(fuels) <= 47:
                raise AssertionError(f"unexpected fuel cases for {module}: {fuels}")
    return cases


def compare(exe, tmp, cases):
    failures = Counter()
    sample = {}
    outcomes = Counter()
    for (name, fuel), expected in sorted(cases.items()):
        cmd = [exe, "--allow-files", "/", "--", tmp / f"{name}.wasm", str(fuel) if fuel else "-"]
        run = subprocess.run(cmd, capture_output=True, timeout=15)
        if run.returncode or run.stderr or run.stdout != (expected + "\n").encode():
            key = expected, run.returncode, run.stdout, run.stderr
            failures[key] += 1
            sample.setdefault(key, (name, fuel))
        else:
            outcomes[expected.split("\t")[0]] += 1
    print(f"Matched {sum(outcomes.values())}/{len(cases)} executions: {dict(outcomes)}")
    if failures:
        for key, count in failures.most_common(15):
            print(f"{count} mismatches including {sample[key]}: {key!r}")
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        cases = capture(args.reference, tmp)
        exe = build_test(tmp, "tiers", build.find_goosew(args.goosew),
                         build.find_prev_wtime_aot(args.wtime_aot))
        compare(exe, tmp, cases)


if __name__ == "__main__":
    main()

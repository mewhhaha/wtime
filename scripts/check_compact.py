#!/usr/bin/env python3
"""Replay P036 and compare compact operands and budget decisions for each body."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from test import build_test


# Append one observer to the private Rust test module in a temporary
# workspace. The thirteen original tests run unmodified alongside it.
CAPTURE = r"""
#[test]
fn p036_capture() {
    use std::io::Write;
    let base=std::path::PathBuf::from(std::env::var_os("WTIME_CASES").unwrap());
    let mut output=std::io::BufWriter::new(std::fs::File::create(base.join("reference")).unwrap());
    for count in [10000, 40000] {
        std::fs::write(base.join(format!("table{count}.wasm")),p036_branch_table_bytes(count)).unwrap();
    }
    writeln!(output,"{} {} {} {} {} {} {}",
        std::mem::size_of::<CompactFunction>(), std::mem::size_of::<CompactOp>(),
        std::mem::size_of::<SourceOrigin>(), std::mem::size_of::<SideImmediate>(),
        std::mem::size_of::<wtime_validate::Catch>(),std::mem::size_of::<(u32,Option<u32>)>(),
        std::mem::size_of::<ValType>()).unwrap();
    for path in std::fs::read_to_string(base.join("paths")).unwrap().lines() {
        let (_,module) = p036_module(&std::fs::read(path).unwrap());
        for body in 0..module.data.inner.decoded().code.len() {
            match CompactFunction::from_module(&module,body,usize::MAX,usize::MAX) {
                Err(e) => writeln!(output,"{body} {e:?}").unwrap(),
                Ok(c) => {
                    assert!(c.verify(&module));
                    write!(output,"{body} {} {} {} {} {}",c.type_index,c.work,c.retained_bytes,c.ops.len(),c.sides.len()).unwrap();
                    for op in &c.ops {
                        write!(output," {}.{}.{}.{}",op.opcode,op.form,op.aux,op.payload).unwrap();
                    }
                    writeln!(output).unwrap();
                }
            }
        }
    }
}
"""


def collect(root, tmp):
    work = tmp / "rust"
    work.mkdir()
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copyfile(root / name, work / name)
    for name in ["crates", "tools/wtime-conformance"]:
        shutil.copytree(root / name, work / name, ignore=shutil.ignore_patterns("target"))
    crate = work / "crates/wtime-runtime"
    with (crate / "tests/performance/p036_private.rs").open("a") as f:
        f.write(CAPTURE)
    fixtures = root / "crates/wtime-runtime/tests/fixtures"
    paths = sorted((fixtures / "performance").rglob("*.wasm"))
    paths.append(fixtures / "feature_profiles/reference_types.wasm")
    paths += [tmp / f"table{size}.wasm" for size in (10_000, 40_000)]
    (tmp / "paths").write_text("".join(f"{p}\n" for p in paths))
    env = dict(os.environ, WTIME_CASES=str(tmp), CARGO_TARGET_DIR=str(work / "target"))
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--all-features",
                                     "--", "execution::compact::ir::tests::p036_"], text=True, cwd=crate, env=env)
    if "14 passed; 0 failed; 0 ignored;" not in tests:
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
        if sizes != "128 16 24 48 16 12 12":
            raise AssertionError(f"unexpected Rust layout {sizes}")
        exe = build_test(tmp, "compact", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        fixtures = root / "crates/wtime-runtime/tests/fixtures"
        goose = subprocess.check_output([exe, "--allow-files", fixtures, "--allow-files", tmp, "--", *paths],
                                        text=True, timeout=60).splitlines()
        if len(rust) != 629 or len(goose) != len(rust) or len(paths) != 163:
            raise AssertionError(f"expected 163 modules and 629 bodies, got {len(paths)}, {len(rust)}, {len(goose)}")
        ops = sides = declines = 0
        for i, (r, g) in enumerate(zip(rust, goose, strict=True)):
            if r != g:
                raise AssertionError(f"body record {i} differs, Rust {r[:240]} and Goose {g[:240]}")
            if r.endswith(" Budget"):
                declines += 1
            else:
                fields = r.split()
                ops += int(fields[4])
                sides += int(fields[5])
        print(f"13 Rust controls passed, {len(rust)} bodies matched with {ops} instructions, "
              f"{sides} side operands and {declines} budget declines")


if __name__ == "__main__":
    main()

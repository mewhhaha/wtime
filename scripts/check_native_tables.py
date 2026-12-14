#!/usr/bin/env python3
"""Compare sequential table and segment operations from the Rust AOT oracle."""
import argparse
from pathlib import Path
import shlex
import subprocess
import tempfile


def fixtures(reference, tmp):
    root = reference / "tools/wtime-aot/src/x64"
    helpers = (root / "tests_unit/helpers.rs").read_text()
    original = (root / "tests_oracle/fixtures.rs").read_text()
    builders = ""
    for name in ("bulk_memory_and_table_ops", "table64_and_funcref",
                 "multi_memory", "exception_handling", "wide_arithmetic"):
        start = original.index(f"pub(crate) fn build_{name}_test_wasm()")
        builders += original[start:original.index("\n}", start)+2] + "\n"
    code = helpers[:helpers.index("pub(crate)")] + builders + """
fn main() {
    std::fs::write("multi.wasm", build_multi_memory_test_wasm()).unwrap();
    std::fs::write("exceptions.wasm", build_exception_handling_test_wasm()).unwrap();
    std::fs::write("wide.wasm", build_wide_arithmetic_test_wasm()).unwrap();
    std::fs::write("bulk.wasm", build_bulk_memory_and_table_ops_test_wasm()).unwrap();
    std::fs::write("table64.wasm", build_table64_and_funcref_test_wasm()).unwrap();
}
"""
    source = tmp / "builders.rs"
    source.write_text(code)
    subprocess.run(["rustc", "--edition=2024", "-o", tmp / "builders", source], check=True, timeout=60)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True, timeout=30)


SOURCES = Path(__file__).resolve().parents[1] / "tests/fixtures/aot"
CASES = {"bulk": 11, "table64": 17, "multi": 7, "exceptions": 14, "wide": 32}


def transcript(tmp, runner, library, case, count):
    proc = subprocess.run([*runner, tmp / "driver", library, case, str(count)],
                          stdout=subprocess.PIPE, text=True, timeout=30, check=True)
    lines = proc.stdout.splitlines()
    if len(lines) != 2 * count or lines[:count] != lines[count:]:
        raise AssertionError(f"{library}: incomplete or inconsistent fresh instances\n{proc.stdout}")
    return lines[:count]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="original Rust source tree")
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--backend", choices=("x64", "aarch64"), default="x64")
    parser.add_argument("--cc", default="cc")
    parser.add_argument("--qemu", help="qemu-aarch64 for cross testing")
    args = parser.parse_args()
    runner = [args.qemu] if args.qemu else []
    flags = ["", "--guard-pages", "--spectre-mitigations", "--opt-size"]
    if args.backend == "x64":
        flags.append("--baseline")
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        fixtures(args.reference, tmp)
        subprocess.run([*shlex.split(args.cc), "-Wall", "-Wextra", "-Werror",
                        SOURCES / "tables.c", "-o", tmp / "driver", "-ldl"], check=True, timeout=60)
        subprocess.run(["wat2wasm", "--enable-all", SOURCES / "tables.wat",
                        "-o", tmp / "tables.wasm"], check=True, timeout=30)
        expected = {}
        for flag in flags:
            options = ["--backend", args.backend] + ([flag] if flag else [])
            for compiler, label in ((args.oracle, "rust"), (args.aot, "goose")):
                for case, count in CASES.items():
                    library = tmp / f"{label}-{case}{flag}.so"
                    subprocess.run([compiler, tmp / f"{case}.wasm", *options, "--cdylib", "-o", library],
                                   check=True, timeout=60)
                    lines = transcript(tmp, runner, library, case, count)
                    baseline = expected.setdefault(case, lines)
                    for want, got in zip(baseline, lines, strict=True):
                        if want != got:
                            raise AssertionError(f"{library}: expected {want!r}, got {got!r}")
                exe = tmp / f"{label}{flag}.elf"
                subprocess.run([compiler, tmp / "tables.wasm", *options, "-o", exe], check=True, timeout=60)
                result = subprocess.run([*runner, exe], capture_output=True, timeout=30)
                if (result.returncode, result.stdout, result.stderr) != (17, b"", b""):
                    raise AssertionError(result)
            print(f"{args.backend} {flag or 'default'}: {sum(CASES.values())} calls on two instances "
                  "and standalone bulk operations match Rust")


if __name__ == "__main__":
    main()

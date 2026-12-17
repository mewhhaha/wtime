"""Replay the Rust source generator's public fixtures with both AOT compilers."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from aot_library import between, check_protocol, compare_rejection, source_library_probe
from check_c_backend import artifact


def fixtures(aot, tmp):
    tests = (aot / "src/codegen/tests.rs").read_text()
    helpers = (aot / "src/x64/tests_unit/helpers.rs").read_text()
    pair = between(tests, "fn generate_cdylib_emits_ci_table", "let rt =").split("{", 1)[1]
    admission = tests.split("fn rust_host_view_admission()", 1)[1]
    # Keep the original module builders and every reject call. Replace only
    # the private generate_target invocation with a handoff to the CLI.
    parts = [
        helpers[:helpers.index("pub(crate)")],
        between(tests, "fn sample_mem64_wasm()", "#[test]"),
        between(tests, "fn host_views_fixture()", "#[cfg").replace("use crate::x64::tests_unit::{", "use crate::{"),
        "fn main() {",
        'std::fs::write("views.wasm",host_views_fixture()).unwrap();',
        'std::fs::write("grow.wasm",sample_mem64_wasm()).unwrap();',
        "{", pair, 'std::fs::write("pair.wasm",wasm).unwrap(); }',
        "let mut n=0;",
        between(admission, "let reject =", "let err = generate_target").replace("let reject =", "let mut reject ="),
        '''n+=1;
            std::fs::write(format!("bad-{n}.wasm"),wasm_module(&sections)).unwrap();
            println!("{n} {error}");
        };''',
        admission[admission.index("let roles ="):],
    ]
    source = tmp / "builders.rs"
    source.write_text("\n".join(parts))
    subprocess.run(["rustc", "--edition=2024", source, "-o", tmp / "builders"], check=True, timeout=60)
    rejected = subprocess.check_output([tmp / "builders"], cwd=tmp, text=True, timeout=30)
    assert len(rejected.splitlines()) == 14, rejected
    return [line.split(" ", 1) for line in rejected.splitlines()]


def client(tmp, source, library, *args):
    binary = tmp / "client"
    subprocess.run(["cc", source, library, "-pthread", "-ldl", "-o", binary], check=True, timeout=60)
    subprocess.run([binary, *args], check=True, timeout=60)


def check(aot, tmp, compiler, goose):
    flags = ["--backend", "rust", "--rt", aot / "rt"]
    target = tmp / "target"
    for case in ("views", "pair", "grow", "flat"):
        project = tmp / case
        wasm = tmp.parent / ("grow.wasm" if case == "flat" else case + ".wasm")
        library = case in ("views", "pair")
        options = ["--cdylib"] if library else ["--flat-memory64"] if case == "flat" else []
        subprocess.run([compiler, wasm, *flags, *options, "--name", "test-" + case,
                        "--module-path", "test.wasm", "-o", project], check=True, timeout=60)
        build = ["cargo", "build", "--quiet", "--offline", "--target-dir", target,
                 "--manifest-path", project / "Cargo.toml"]
        env = dict(os.environ, RUSTFLAGS="-Dwarnings")
        # main's pair test inspects generated source but never builds it.
        # Its root crate calls zeroed_u64 without declaring the dependency.
        if case == "pair" and not goose:
            result = subprocess.run(build, timeout=180, env=env, text=True, capture_output=True)
            if result.returncode:
                if "E0433" not in result.stderr or "wtime_aot_rt::zeroed_u64" not in result.stderr:
                    raise RuntimeError(result.stderr)
                print("Reference pair build failed E0433, replaying with its missing dependency", flush=True)
                dep = next(line for line in (project / "core/Cargo.toml").read_text().splitlines()
                           if line.startswith("wtime-aot-rt ="))
                manifest = project / "Cargo.toml"
                manifest.write_text(manifest.read_text().replace("[dependencies]", "[dependencies]\n" + dep))
        subprocess.run(build, check=True, timeout=180, env=env)
        if library:
            lib = target / "debug" / f"libtest_{case}.so"
            check_protocol(lib)
            if case == "views":
                client(tmp, aot / "src/x64/tests_abi_faults/host_rw_driver.c", lib, lib, "rust")
                client(tmp, aot / "src/codegen/host_views_driver.c", lib)
            else:
                client(tmp, Path(__file__).resolve().parents[1] / "tests/fixtures/aot/pair.c", lib)
        else:
            subprocess.run([target / "debug" / ("test-" + case)], check=True, timeout=30)
    # Check status and both output streams. Use the same host as main, then
    # run the standalone guest without an external runtime.
    for runtime in (True, False) if goose else (True,):
        cmd = [compiler, "build", tmp.parent / "numbers.wasm", "--cache", tmp / "cache",
               "--jobs", "2", *(flags if runtime else flags[:2])]
        path = Path(subprocess.check_output(cmd, text=True, timeout=180).strip())
        artifact(path)
        result = subprocess.run([path], input=b"", capture_output=True, timeout=30)
        assert (result.returncode, result.stdout, result.stderr) == (
            1, b"-1\n-1\n2147483648\n1\n", b"Trap: invalid integer conversion\n"), result
    print(f"{compiler} passed Rust guest projects, both view callers, indirect pairs, memory64 and numeric traps")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    aot = args.reference.resolve() / "tools/wtime-aot"
    programs = (args.oracle.resolve(), args.aot.resolve())
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        for index, reason in fixtures(aot, tmp):
            compare_rejection(programs, [tmp / f"bad-{index}.wasm", "--backend", "rust",
                              "--cdylib", "-o", tmp / "invalid"], reason, 1)
        compare_rejection(programs, [tmp / "views.wasm", "--backend", "rust", "-o", tmp / "many"],
                          "more than one memory", 1)
        print("Matched all 14 Rust admission rejections and the standalone multiple-memory diagnostic")
        wat = Path(__file__).resolve().parents[1] / "tests/fixtures/aot/numbers.wat"
        subprocess.run(["wat2wasm", wat, "-o", tmp / "numbers.wasm"], check=True)
        for i, compiler in enumerate(programs):
            # Keep Cargo's incremental state and generated source trees separate.
            root = tmp / str(i)
            root.mkdir()
            check(aot, root, compiler, i == 1)
            source_library_probe(root, compiler, "rust", args.reference.resolve(), i == 1)


if __name__ == "__main__":
    main()

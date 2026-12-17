"""Run precompile_cwasm.rs on Goose modules via Rust's compiler-disabled public APIs.

This is an adapted suite. Run check_run_original.py separately to test direct
bundle compatibility with the unmodified Rust receiver.
"""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from check_run_original import dependencies
from test import ROOT, build_linux_test


def adapt(source):
    def replace(old, new, count):
        nonlocal source
        if source.count(old) != count:
            raise RuntimeError(f"unexpected precompile_cwasm.rs inventory for {old!r}")
        source = source.replace(old, new)

    # Keep the original compilation-disabled error case, file and memory
    # round trips, integrity failures, and all host execution assertions.
    replace("let compile_engine = Engine::default();", "let compile_engine = runtime_only();", 3)
    replace("let engine = Engine::default();", "let engine = runtime_only();", 2)
    for name, count in (("engine", 1), ("compile_engine", 3)):
        replace(f"NativeComponent::from_binary(&{name},", f"goose_component(&{name},", count)
    replace("Module::new(&engine,", "goose_module(&engine,", 4)
    # Only the last two tests load a CLI-produced bundle directly. The
    # earlier deserialize_file calls still read Rust's own serialized output.
    split = "fn cross_binary_wtime_run_compile_loads_in_separate_consumer_executable()"
    start, source = source.split(split)
    replace("unsafe { PrecompiledBundle::deserialize_file(&run_engine, &cwasm_path) }",
            "receive(&run_engine, &cwasm_path)", 2)
    adapter = ROOT / "tests/fixtures/precompiled/bundle_receiver.rs.in"
    return start + split + source + "\n" + adapter.read_text()


def check(host, runner, reader, tmp):
    libs = dependencies(host)
    src = tmp / "bundle_interop.rs"
    src.write_text(adapt((host / "tests/precompile_cwasm.rs").read_text()))
    binary = tmp / "bundle_interop"
    env = dict(os.environ, WTIME_REQUIRE_WASIP2_TESTS="1", GOOSE_READER=str(reader.resolve(strict=True)),
               **{"CARGO_BIN_EXE_wtime-run": str(runner.resolve(strict=True))})
    cmd = ["rustc", "--edition=2024", "--test", src, "-L", f"dependency={libs['wtime_aot_host'].parent}"]
    for lib in ("wtime_aot_host", "wtime_component_host"):
        cmd.extend(["--extern", f"{lib}={libs[lib]}"])
    subprocess.run([*cmd, "-o", binary], cwd=host, env=env, check=True, timeout=180)
    print("Adapted precompile_cwasm.rs with Goose core modules repacked by Rust", flush=True)
    run = subprocess.run([binary, "--nocapture"], cwd=host, env=env, timeout=180, stdout=subprocess.PIPE)
    print(run.stdout.decode())
    run.check_returncode()
    assert b"7 passed; 0 failed; 0 ignored" in run.stdout


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        reader = build_linux_test(tmp, "bundle_consumer", args.goosew, args.wtime_aot)
        check(args.rust_checkout.resolve() / "tools/wtime-component-host", args.runner, reader, tmp)

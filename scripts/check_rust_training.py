"""Replay the Rust guest training workflow against the pinned compiler."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile


PROGRAM = """(module
  (import "env" "gs_os_arg_count" (func $count (result i64)))
  (import "goose" "print_i64" (func $print (param i64)))
  (func (export "_start") call $count call $print))"""


def check(compiler, rt, toolchain, root, expect_missing):
    cache = root / "build cache"
    timing = root / "training output.json"
    wat = root / "input.wat"
    wasm = wat.with_suffix(".wasm")
    wat.write_text(PROGRAM)
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    command = [compiler, "build", wasm, "--backend", "rust", "--rt", rt, "--cache", cache,
               "--toolchain", toolchain, "--train"]
    guest = ["--", "one argument", "--backend", "--train"]
    results = []
    for _ in range(2):
        timing.unlink(missing_ok=True)
        run = subprocess.run([*command, "--timing-json", timing, *guest],
                             capture_output=True, timeout=180)
        assert json.loads(timing.read_bytes())["engine"] == "wtime-aot"
        if expect_missing:
            assert run.returncode == 1 and not run.stdout and b"llvm-profdata is missing" in run.stderr, run
            return run.stderr
        assert run.returncode == 0 and not run.stderr, run
        exe = Path(run.stdout.decode().rstrip("\n"))
        assert exe.name == "program" and exe.parent.parent == cache, exe
        result = subprocess.run([exe, *guest], capture_output=True, timeout=10)
        assert (result.returncode, result.stdout, result.stderr) == (0, b"4", b""), result
        entries = list(cache.glob("*/program"))
        assert len(entries) == 2 and exe in entries, entries
        results.append((exe, {p: p.stat().st_mtime_ns for p in entries}))
    assert results[0] == results[1], results

    # A different control path in the same instrumented executable must
    # produce a distinct profile-use entry without recompiling the trainer.
    changed = subprocess.run([*command, "--help"], capture_output=True, timeout=180)
    assert changed.returncode == 0 and not changed.stderr, changed
    alternate = Path(changed.stdout.decode().rstrip("\n"))
    assert alternate != exe and alternate.is_file(), alternate
    assert len(list(cache.glob("*/program"))) == 3
    assert all(p.stat().st_mtime_ns == t for p, t in results[0][1].items())
    assert not list(cache.rglob("*.profraw")) and not list(cache.rglob("*.profdata"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--toolchain", default="1.99.0")
    parser.add_argument("--expect-missing", action="store_true", help="compare missing llvm-tools diagnostics")
    args = parser.parse_args()
    tool = args.reference.resolve() / "tools/wtime-aot"
    results = []
    for compiler in (tool / "target/debug/wtime-aot", args.aot.resolve()):
        with tempfile.TemporaryDirectory() as work:
            results.append(check(compiler, tool / "rt", args.toolchain, Path(work).resolve(), args.expect_missing))
    assert results[0] == results[1], results
    if args.expect_missing:
        print("Matched the missing llvm-tools diagnostic")
    else:
        print("Both compilers forwarded guest arguments, reused two artifacts and separated changed profiles")


if __name__ == "__main__":
    main()

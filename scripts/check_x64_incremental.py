"""Replay edits through the Rust and Goose x64 baseline build caches."""
import argparse
import ctypes as ct
import os
from pathlib import Path
import re
import subprocess
import tempfile


def module(path, number, padding, table=0):
    # Grow a function before both its callers and the table target. The
    # caller of the changed body and the indirect dispatcher must relink.
    wat = f"""(module
      (type $get (func (result i32)))
      (table 1 funcref) (elem (i32.const 0) func $other)
      (func $changed (type $get) {'nop ' * padding} i32.const {number})
      (func $other (type $get) i32.const 5)
      (func $direct (type $get) call $changed)
      (func $indirect (type $get) i32.const {table} call_indirect (type $get))
      (func (export "_start") (type $get) call $direct call $indirect i32.add))"""
    subprocess.run(["wat2wasm", "-", "-o", path], input=wat, text=True, check=True)


def build(compiler, path, cache, *options, jobs=1):
    cmd = [compiler, "build", path, "--cache", cache, "--backend", "x64", "--jobs", str(jobs),
           "--target-cpu", "generic", *options]
    result = subprocess.run(cmd, text=True, env=dict(os.environ, WTIME_AOT_TIMINGS="1"),
                            capture_output=True, timeout=60, check=True)
    stats = re.search(r"baseline: reused=(\d+) compiled=(\d+)", result.stderr)
    return Path(result.stdout.strip()), tuple(map(int, stats.groups())) if stats else None


def library_result(path):
    lib = ct.CDLL(str(path))
    handle = ct.c_void_p
    byte = ct.c_uint8
    word = ct.c_uint64
    lib.wtime_aot_new.argtypes = [handle, handle, word, ct.POINTER(byte)]
    lib.wtime_aot_new.restype = handle
    lib.wtime_aot_drop.argtypes = [handle]
    lib.wtime_aot_drop.restype = None
    lib.wtime_aot_call_export.argtypes = [handle, ct.c_char_p, ct.c_size_t, word,
                                          ct.POINTER(word), ct.POINTER(byte)]
    trap = byte()
    ctx = lib.wtime_aot_new(None, None, 0, ct.byref(trap))
    assert ctx, trap.value
    try:
        value = word()
        status = lib.wtime_aot_call_export(ctx, b"_start", 6, 0, ct.byref(value), ct.byref(trap))
        return status, trap.value, value.value
    finally:
        lib.wtime_aot_drop(ctx)


def replay(compiler, root, goose):
    path = root / "input.wasm"
    cache = root / "cache"
    switches = ["--baseline", "--incremental"]
    transcript = []
    for i, (n, pad, slot) in enumerate([(1, 0, 0), (2, 0, 0), (559, 150, 0), (559, 150, 1), (12, 0, 1)]):
        module(path, n, pad, slot)
        program, stats = build(compiler, path, cache, *switches, jobs=i % 2 + 1)
        assert stats == ((0, 5) if i == 0 else (4, 1)), (compiler, i, stats)
        same, hit = build(compiler, path, cache, *switches)
        assert same == program and hit is None
        run = subprocess.run([program], capture_output=True, timeout=10)
        transcript.append((run.returncode, run.stdout, run.stderr))
        if slot == 0:
            assert transcript[-1] == ((n + 5) % 256, b"", b""), transcript[-1]
        else:
            assert run.returncode == 1 and b"table out of bounds" in run.stderr, transcript[-1]
        if goose:
            cold, counts = build(compiler, path, root / f"clean-{i}", *switches)
            assert counts == (0, 5) and cold.read_bytes() == program.read_bytes(), i
    default, _ = build(compiler, path, cache)
    baseline, _ = build(compiler, path, cache, "--baseline")
    assert len({program, default, baseline}) == 3, (program, default, baseline)
    if goose:
        snapshot, = cache.glob("x64-inc-*.bin")
        snapshot.write_bytes(snapshot.read_bytes()[:-7])
        module(path, 42, 4)
        program, counts = build(compiler, path, cache, *switches)
        assert counts == (0, 5) and subprocess.run([program], timeout=10).returncode == 47
        module(path, 43, 4)
        program, counts = build(compiler, path, cache, *switches)
        assert counts == (4, 1) and subprocess.run([program], timeout=10).returncode == 48
    for i, n in enumerate((17, 459, 8194)):
        module(path, n, 80*i)
        library, counts = build(compiler, path, cache, *switches, "--cdylib")
        assert counts == ((0, 5) if i == 0 else (4, 1)), (library, counts)
        result = library_result(library)
        assert result == (0, 0, n + 5), result
        transcript.append(result)
    return transcript


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        for folder in ("rust", "goose"):
            (root / folder).mkdir()
        rust = replay(args.oracle, root / "rust", False)
        goose = replay(args.aot, root / "goose", True)
        assert goose == rust, (goose, rust)
        print("Matched six 4/5 reuse counts across executables and libraries, returns, traps and cache separation, plus Goose cold links and recovery")


if __name__ == "__main__":
    main()

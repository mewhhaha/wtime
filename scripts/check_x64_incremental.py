"""Replay edits through the the previous compiler and Goose x64 baseline build caches."""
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


def build(compiler, path, cache, *options, jobs=1, dirty=None):
    cmd = [compiler, "build", path, "--cache", cache, "--backend", "x64", "--jobs", str(jobs),
           "--target-cpu", "generic", *options]
    result = subprocess.run(cmd, text=True, env=dict(os.environ, WTIME_AOT_TIMINGS="1"),
                            capture_output=True, timeout=60, check=True)
    stats = re.search(r"baseline: reused=(\d+) compiled=(\d+)", result.stderr)
    if dirty is not None:
        lanes = min(dirty, jobs, len(os.sched_getaffinity(0)))
        auxiliary = dirty - (dirty + lanes - 1) // lanes
        report = re.search(r"workers=(\d+) worker_bodies=(\d+)", result.stderr)
        assert report and tuple(map(int, report.groups())) == (lanes, auxiliary), result.stderr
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


def mixed_module(path, n, vector):
    # Grow a constant pool before a reused function and move the jump table.
    # A stale RIP-relative address will load the first function's mask.
    value = (f"i32.const {n} i8x16.splat v128.const i32x4 0 0 0 0 "
             "i8x16.swizzle i8x16.extract_lane_u 0" if vector else f"i32.const {n}")
    wat = f"""(module
      (func $changed (result i32) {value})
      (func $permute (param i32) (result i32)
        local.get 0 i32x4.splat
        local.get 0 i32x4.splat
        i8x16.shuffle 2 6 8 11 1 4 0 13 3 2 1 0 11 7 9 2
        i8x16.extract_lane_u 6)
      (func $table (param i32) (result i32)
        block $out block $in
          local.get 0 br_table $in $out $in $in $in $in $in $in $out $in $out $out $out
        end i32.const 5 return end i32.const 9)
      (func (export "_start") (result i32)
        call $changed i32.const 42 call $permute i32.add
        i32.const 2 call $table i32.add))"""
    subprocess.run(["wat2wasm", "-", "-o", path], input=wat, text=True, check=True)


def relocation_edits(compiler, root, goose):
    path = root / "relocate.wasm"
    cache = root / "relocate"
    for library in (False, True):
        switches = ["--baseline", "--incremental"] + (["--cdylib"] if library else [])
        for i, (n, vector) in enumerate(((7, False), (8, True), (9, False))):
            mixed_module(path, n, vector)
            artifact, counts = build(compiler, path, cache, *switches, jobs=2)
            assert counts == ((0, 4) if not i else (3, 1)), (compiler, library, i, counts)
            if library:
                assert library_result(artifact) == (0, 0, n + 47)
            else:
                result = subprocess.run([artifact], capture_output=True, timeout=10)
                assert (result.returncode, result.stdout, result.stderr) == (n + 47, b"", b"")
            if goose:
                cold, stats = build(compiler, path, root / f"clean-mixed-{library}-{i}", *switches)
                assert stats == (0, 4) and cold.read_bytes() == artifact.read_bytes(), (library, i)


def parallel_edits(compiler, root, goose):
    path = root / "batch.wasm"
    cache = root / "batch"
    observations = []
    for library in (False, True):
        switches = ["--baseline", "--incremental"] + (["--cdylib"] if library else [])
        for i, (n, slot, jobs, dirty) in enumerate(((15, 0, 3, 5), (21, 1, 3, 2), (37, 0, 2, 2), (47, 0, 3, 1))):
            module(path, n, 5*i, slot)
            artifact, stats = build(compiler, path, cache, *switches, jobs=jobs, dirty=dirty if goose else None)
            assert stats == (5-dirty, dirty), (compiler, i, stats)
            if goose:
                cold, stats = build(compiler, path, root / f"one-{library}-{i}", *switches, dirty=5)
                assert stats == (0, 5) and cold.read_bytes() == artifact.read_bytes(), (library, i)
            if library:
                observations.append(library_result(artifact))
            else:
                p = subprocess.run([artifact], capture_output=True, timeout=10)
                observations.append((p.returncode, p.stdout, p.stderr))
            if not slot:
                assert observations[-1] == ((0, 0, n+5) if library else (n+5, b"", b""))
    return observations


def import_ref_edit(compiler, root):
    # P1-R15-1 / P3-R16-3: Edit 1 compiles $caller with no imported funcref in
    # any body (vs_has_import_ref == false). Subsequent edits modify sibling
    # $setup to store (ref.func $clock) into table 0 (both a single-dirty-body
    # edit and a two-dirty-body multi-worker edit); $caller is reused from the
    # incremental cache and must still preserve its pinned scalar locals across
    # the indirect call to host_guest_clock (which clobbers R8/RDX/RAX).
    path = root / "import_ref.wasm"
    switches = ["--baseline", "--incremental"]

    def emit(use_import, local_val=1):
        target = "$clock" if use_import else "$local_fn"
        wat = f"""(module
          (type $tclk (func (result i64)))
          (import "env" "gs_os_clock_ns" (func $clock (type $tclk)))
          (export "c" (func $clock))
          (table 1 funcref)
          (elem declare func $local_fn)
          (func $local_fn (type $tclk) (i64.const {local_val}))
          (func $setup
            (table.set 0 (i32.const 0) (ref.func {target})))
          (func $caller (param $x i64) (result i64)
            (local $a i64) (local $b i64) (local $c i64) (local $d i64) (local $e i64)
            (local.set $a (i64.add (local.get $x) (i64.const 11)))
            (local.set $b (i64.add (local.get $x) (i64.const 23)))
            (local.set $c (i64.add (local.get $x) (i64.const 37)))
            (local.set $d (i64.add (local.get $x) (i64.const 53)))
            (local.set $e (i64.add (local.get $x) (i64.const 71)))
            (drop (call_indirect (type $tclk) (i32.const 0)))
            (i64.add (local.get $x)
              (i64.add (local.get $a)
                (i64.add (local.get $b)
                  (i64.add (local.get $c)
                    (i64.add (local.get $d) (local.get $e)))))))
          (func (export "_start") (result i32)
            (call $setup)
            (i32.wrap_i64 (call $caller (i64.const 1)))))"""
        subprocess.run(["wat2wasm", "-", "-o", path], input=wat, text=True, check=True)

    # Single-dirty-body edit (reused=3, compiled=1) at jobs=1 and jobs=2, plus
    # two-dirty-body multi-worker reuse (reused=2, compiled=2, workers=2) at jobs=2.
    cases = (
        ("seq1", 1, ((False, 1, 0, 4), (True, 1, 3, 1))),
        ("par1", 2, ((False, 1, 0, 4), (True, 1, 3, 1))),
        ("par2", 2, ((False, 1, 0, 4), (True, 2, 2, 2))),
    )
    for tag, jobs, steps in cases:
        cdir = root / f"import_ref_{tag}"
        for step, (use_import, local_val, exp_reused, exp_dirty) in enumerate(steps):
            emit(use_import, local_val)
            artifact, counts = build(compiler, path, cdir, *switches, jobs=jobs, dirty=exp_dirty)
            assert counts == (exp_reused, exp_dirty), (tag, step, counts)
            result = subprocess.run([artifact], capture_output=True, timeout=10)
            # (1 + 12 + 24 + 38 + 54 + 72) = 201
            assert (result.returncode, result.stdout, result.stderr) == (201, b"", b""), (
                f"import_ref_edit failed ({tag}, step={step}, use_import={use_import}): "
                f"rc={result.returncode} out={result.stdout!r} err={result.stderr!r}"
            )
            cold, cstats = build(compiler, path, root / f"import_ref_cold_{tag}_{step}", *switches)
            assert cstats == (0, 4) and cold.read_bytes() == artifact.read_bytes(), (tag, step)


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
    relocation_edits(compiler, root, goose)
    transcript.extend(parallel_edits(compiler, root, goose))
    if goose:
        import_ref_edit(compiler, root)
    return transcript


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        for folder in ("previous", "goose"):
            (root / folder).mkdir()
        previous = replay(args.bootstrap, root / "previous", False)
        goose = replay(args.aot, root / "goose", True)
        assert goose == previous, (goose, previous)
        print("Matched six 4/5 and four 3/4 reuse counts across executables and libraries, returns, traps and cache separation, plus eight parallel builds, worker contributions, cold links and recovery")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Exchange executable and Library Protocol profiles with bootstrap on Linux x64 and ARM64."""

import argparse
from hashlib import sha256
from pathlib import Path
import shlex
import struct
import subprocess
import tempfile


PROGRAM = """(module
  (type $t (func (param i32) (result i32)))
  (import "env" "bench_input" (func $input (result i64)))
  (import "goose" "print_i64" (func $print (param i64)))
  (table 5 funcref)
  (elem (i32.const 0) $a $b $c $wrong)
  (func $a (type $t) local.get 0 i32.const 1 i32.add)
  (func $b (type $t) local.get 0 i32.const 2 i32.add)
  (func $c (type $t) local.get 0 i32.const 3 i32.add)
  (func $wrong (result i32) i32.const 1)
  (func (export "_start") (local $slot i32) (local $i i32) (local $sum i32)
    call $input i32.wrap_i64 local.set $slot
    (loop $again
      local.get $sum local.get $slot call_indirect (type $t) local.set $sum
      local.get $i i32.const 1 i32.add local.tee $i i32.const 200 i32.lt_u br_if $again)
    local.get $sum i64.extend_i32_u call $print))"""


LIBRARY = """(module
  (type $t (func (param i32) (result i32)))
  (table 3 funcref)
  (elem (i32.const 0) $a $b $c)
  (func $a (type $t) local.get 0 i32.const 1 i32.add)
  (func $b (type $t) local.get 0 i32.const 2 i32.add)
  (func $c (type $t) local.get 0 i32.const 3 i32.add)
  (func (export "dispatch") (param $slot i32) (result i32) (local $i i32) (local $sum i32)
    i32.const 0 local.get $slot call_indirect (type $t) local.set $sum
    (loop $again
      local.get $sum call $inner local.set $sum
      local.get $i i32.const 1 i32.add local.tee $i i32.const TRIPS i32.lt_u br_if $again)
    local.get $sum)
  (func $inner (type $t)
    local.get 0 i32.const 2 call_indirect (type $t)))"""

# Keep the C caller separate from the compiler so it can also run under qemu.
CALLER = r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stddef.h>

int main(int argc, char **argv) {
    if (argc != 2) return 1;
    void *lib = dlopen(argv[1], RTLD_NOW);
    if (!lib) return 2;
    void *(*create)(void *, void *, uint64_t, uint8_t *) = dlsym(lib, "wtime_aot_new");
    int32_t (*call)(void *, const char *, size_t, uint64_t, uint64_t *, uint8_t *)
        = dlsym(lib, "wtime_aot_call_export");
    void (*drop)(void *) = dlsym(lib, "wtime_aot_drop");
    if (!create || !call || !drop) return 3;
    uint8_t trap = 0;
    void *instance = create(NULL, NULL, 0, &trap);
    if (!instance) return 4;
    for (unsigned i = 0; i < 100; ++i) {
        unsigned slot = i < 10 ? 0 : (i < 25 ? 2 : 1);
        uint64_t result = 0;
        if (call(instance, "dispatch", 8, slot, &result, &trap) || result != 1 + 3 * TRIPS + slot) return 5;
    }
    drop(instance);
    return dlclose(lib);
}
"""


def encode(build, wat, wasm):
    if (build / "wtime-conformance").exists():
        cmd = [build / "wtime-conformance", "encode"]
    else:
        cmd = ["wat2wasm"]
    subprocess.run([*cmd, wat, "-o", wasm], check=True)


def libraries(tmp, build, compilers, backend, runner, cc, trips):
    wat = tmp / "library.wat"
    wasm = tmp / "library.wasm"
    wat.write_text(LIBRARY.replace("TRIPS", str(trips)))
    encode(build, wat, wasm)
    caller = tmp / "caller.c"
    caller.write_text(CALLER.replace("TRIPS", str(trips)))
    subprocess.run([*shlex.split(cc), caller, "-ldl", "-o", tmp / "caller"], check=True, timeout=60)
    lib = tmp / "library.so"
    args = [wasm, "--backend", backend, "--cdylib", "-o", lib]
    command = [*runner, tmp / "caller", lib]
    profiles = []
    calls = 100 * trips
    for trainer, compiler in compilers.items():
        profile = tmp / f"library-{trainer}-{trips}.wtpgo"
        subprocess.run([compiler, *args, "--pgo-gen", profile], check=True, timeout=10)
        subprocess.run(command, check=True, timeout=10)
        data = profile.read_bytes()
        assert struct.unpack_from("<5Q", data, 40) == (10, 75, 15 + calls, 100, calls), (trainer, data)
        assert struct.unpack_from("<QQII", data, 80) == (100, 75, 1, 3), (trainer, data)
        assert struct.unpack_from("<QQII", data, 144) == (calls, calls, 2, 1), (trainer, data)
        profiles.append(data)
        for driver in compilers.values():
            subprocess.run([driver, *args, "--pgo-use", profile], check=True, timeout=10)
            subprocess.run(command, check=True, timeout=10)
    assert profiles[0] == profiles[1], profiles
    print(f"{backend} ({trips} iterations) matched two library profiles and four cross-compiler runs with two indirect sites")


def branches(tmp, build, compilers, backend, runner):
    cases = [
        ("call $input i32.wrap_i64 if i64.const 2 call $print else i64.const 3 call $print end",
         [b"3", b"2"]),
        ("block call $input i32.wrap_i64 br_if 0 i64.const 2 call $print end i64.const 9 call $print",
         [b"29", b"9"]),
    ]

    def cached(driver, flags):
        args = [driver, "build", wasm, "--backend", backend, "--cache", tmp / "profiles", *flags]
        return Path(subprocess.check_output(args, timeout=10).decode().rstrip("\n"))

    def run(exe, value, expected):
        result = subprocess.run([*runner, exe], input=f"{value}\n".encode(), capture_output=True, timeout=10)
        assert (result.returncode, result.stdout, result.stderr) == (0, expected, b""), result

    for index, (body, expected) in enumerate(cases):
        wat = tmp / f"branch-{index}.wat"
        wasm = wat.with_suffix(".wasm")
        wat.write_text(f"""(module
          (import "env" "bench_input" (func $input (result i64)))
          (import "goose" "print_i64" (func $print (param i64)))
          (func (export "_start") {body}))""")
        encode(build, wat, wasm)
        reference = {}
        used = {}
        for trainer, compiler in compilers.items():
            profile = tmp / f"{index}-{trainer}.wtpgo"
            train = cached(compiler, ["--pgo-gen", profile])
            for value, output in enumerate(expected):
                profile.unlink(missing_ok=True)
                run(train, value, output)
                data = profile.read_bytes()
                assert list(struct.iter_unpack("<IIIQ", data[48:])) == [
                    (0, 0, 1, value), (0, 0, 2, 1 - value)], (trainer, data)
                assert data == reference.setdefault(value, data)
                for label, consumer in compilers.items():
                    exe = cached(consumer, ["--pgo-use", profile])
                    # The cache follows the profile bytes even when another
                    # producer writes them to a different file.
                    artifact = (exe, exe.stat().st_mtime_ns)
                    assert used.setdefault((label, value), artifact) == artifact, (label, value, used)
                    assert exe != train
                    run(exe, 1 - value, expected[1 - value])
        for label in compilers:
            assert used[label, 0][0] != used[label, 1][0], (label, used)
    print(f"{backend} matched 8 cached branch profiles and 16 runs on the opposite path")



def diagnostics(tmp, wasm, compilers, backend, digest, valid):
    def v1(defs=5, sites=0, module=0, flags=0):
        return struct.pack("<8sIIQQ", b"WTPGO1", defs, sites, module, flags)

    def v2(defs=5, sites=0, module=0, edges=0, flags=0, reserved=0):
        return struct.pack("<8sIIQIIQ", b"WTPGO2", defs, sites, module, edges, flags, reserved)

    module = int.from_bytes(digest[:8], "little")
    counts = bytes(40)
    edge = struct.pack("<IIIQ", 1, 2, 3, 7)
    site = v2(sites=1) + counts
    malformed = [
        b"", bytes(8), v1()[:10], v2()[:10], valid[:-1],
        v1(flags=0xdeadbeef), v2(flags=0x1234, reserved=7),
        v1(), v2(), v1(2**32-1), v2(2**32-1), v2(edges=262145),
        site + struct.pack("<QQII", 0, 0, 0, 4) + bytes(40),
        site + bytes(36) + b"\1" + bytes(27),
        site + struct.pack("<QQII", 1, 1, 1, 1) + bytes(16) + struct.pack("<Q", 2) + bytes(16),
        v2(edges=1) + counts + struct.pack("<IIIQ", 5, 2, 3, 7),
        v2(edges=2) + counts + edge * 2,
    ]
    incompatible = [
        v1() + counts, v2() + counts, v2(defs=1, module=module) + bytes(8),
        v2(module=module) + counts,
    ]
    bad = tmp / "bad.wtpgo"
    checks = 0
    def reject(profile, source):
        nonlocal checks
        for cached in (False, True):
            results = []
            for name, driver in compilers.items():
                args = [source, "--backend", backend, "--pgo-use", profile]
                if cached:
                    args = ["build", *args, "--cache", tmp / f"cache-{name}"]
                else:
                    args.extend(["-o", tmp / "bad"])
                result = subprocess.run([driver, *args], capture_output=True, timeout=10)
                results.append((result.returncode, result.stdout, result.stderr))
            code, out, err = results[0]
            assert code == 1 and not out and b": pgo: " in err, (args, results)
            assert results[0] == results[1], (profile, args, results)
            checks += 1

    for data in malformed + incompatible:
        bad.write_bytes(data)
        reject(bad, wasm)
        if data in malformed:
            reject(bad, tmp / "absent.wasm")
    with bad.open("wb") as stream:
        stream.truncate(16777217)
    for path in (bad, tmp, "/dev/null", tmp / "missing"):
        reject(path, wasm)
    # WTPGO1 has one 24-byte record per site, with an ignored trailing word.
    bad.write_bytes(v1(sites=1, module=module) + counts + bytes(20) + b"\xff" * 4)
    for driver in compilers.values():
        subprocess.run([driver, wasm, "--backend", backend, "--pgo-use", bad, "-o", tmp / "legacy"],
                       check=True, timeout=10)
    print(f"{backend} matched {checks} profile diagnostics and accepted a legacy profile")



def invoke(exe: Path, slot: int, runner) -> None:
    result = subprocess.run([*runner, exe], input=f"{slot}\n".encode(), capture_output=True, timeout=5)
    if 0 <= slot <= 2:
        assert (result.returncode, result.stdout, result.stderr) == (
            0, str((slot + 1) * 200).encode(), b""), (exe.name, slot, result)
    else:
        message = b"indirect call type mismatch" if slot in (3, 4) else b"table out of bounds"
        assert (result.returncode, result.stdout, result.stderr) == (
            1, b"", b"Trap: " + message + b"\n"), (exe.name, slot, result)


def executable_segments(exe):
    # Compare only executable PT_LOAD bytes. Cache paths, profile names and
    # build metadata outside the text segment should not count as code changes.
    data = exe.read_bytes()
    assert data.startswith(b"\x7fELF\x02\x01")
    offset, = struct.unpack_from("<Q", data, 32)
    stride, count = struct.unpack_from("<HH", data, 54)
    segments = []
    for i in range(count):
        kind, flags, start, _, _, size = struct.unpack_from("<IIQQQQ", data, offset + i * stride)
        if kind == 1 and flags & 1:
            assert size and start + size <= len(data)
            segments.append(data[start:start + size])
    assert segments
    return segments


def target_changes(tmp, wasm, compilers, backend, runner):
    # Retrain the same module at the same path. A compiler that only includes
    # the profile in the cache key will emit identical code for both inputs.
    for trainer, compiler in compilers.items():
        profile = tmp / f"target-{trainer}.wtpgo"
        train = tmp / "target-train"
        flags = [wasm, "--backend", backend]
        subprocess.run([compiler, *flags, "--pgo-gen", profile, "-o", train], check=True, timeout=30)
        first = {}
        for hot in (0, 2):
            profile.unlink(missing_ok=True)
            invoke(train, hot, runner)
            counts = struct.unpack_from("<5Q", profile.read_bytes(), 40)
            assert counts[hot] == 200 and sum(counts) == 201, counts
            for consumer, driver in compilers.items():
                exe = tmp / "target-program"
                subprocess.run([driver, *flags, "--pgo-use", profile, "-o", exe], check=True, timeout=30)
                code = executable_segments(exe)
                if hot == 0:
                    first[consumer] = code
                else:
                    assert first[consumer] != code, (backend, trainer, consumer)
                for slot in (hot, 2 - hot, 3, -1):
                    invoke(exe, slot, runner)
    print(f"{backend} changed native code on retraining in all four pairings and passed 32 runs")


def ranked_targets(tmp, wasm, compilers, backend, runner):
    # Keep entry counts fixed so a layout change alone cannot satisfy this
    # test. Only the call-site histogram changes. Indices 2..4 are compatible
    # callees, index 5 has a different signature.
    profile = tmp / "ranked.wtpgo"
    train = tmp / "ranked-train"
    flags = [wasm, "--backend", backend]
    subprocess.run([compilers["bootstrap"], *flags, "--pgo-gen", profile, "-o", train], check=True, timeout=30)
    invoke(train, 1, runner)
    data = bytearray(profile.read_bytes())
    assert struct.unpack_from("<II", data, 8) == (5, 1)
    cases = {
        "two": [(2, 110), (3, 90)],
        "other-two": [(3, 110), (4, 90)],
        "three": [(2, 85), (3, 65), (4, 50)],
        "other-three": [(3, 85), (4, 65), (2, 50)],
        "unsorted": [(3, 90), (2, 110), (2, 80)],
        "invalid": [(5, 85), (0xffffffff, 65), (3, 50)],
    }
    for label, compiler in compilers.items():
        code = {}
        for case, targets in cases.items():
            top, hits = max(targets, key=lambda pair: pair[1])
            ids, weights = zip(*(targets + [(0, 0)] * (3 - len(targets))))
            struct.pack_into("<QQII3II3Q", data, 80, 200, hits, top, len(targets), *ids, 0, *weights)
            profile.write_bytes(data)
            exe = tmp / "ranked-program"
            subprocess.run([compiler, *flags, "--pgo-use", profile, "-o", exe], check=True, timeout=30)
            code[case] = executable_segments(exe)
            for slot in (0, 1, 2, 3, 4, 5, -1):
                invoke(exe, slot, runner)
        assert code["two"] != code["other-two"], label
        assert code["three"] != code["other-three"], label
        assert code["two"] == code["unsorted"], label
    print(f"{backend} matched two- and three-target selection, duplicate and invalid hints, 84 runs")


def clock_policy(tmp, build, compilers, backend, runner):
    wat = tmp / "clock.wat"
    wasm = wat.with_suffix(".wasm")
    # Map WASI EACCES to 42 so a host command-line error (exit 2) can't pass.
    wat.write_text("""(module
      (import "wasi_snapshot_preview1" "clock_time_get" (func $time (param i32 i64 i32) (result i32)))
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory 1)
      (func (export "_start")
        i32.const 1 i64.const 1 i32.const 0 call $time i32.const 40 i32.add call $exit))""")
    encode(build, wat, wasm)
    for name, compiler in compilers.items():
        exe = tmp / f"clock-{name}"
        subprocess.run([compiler, wasm, "--backend", backend, "-o", exe], check=True)
        for flags, status in [
            (["--no-clock"], 42),
            (["--time-limit", "15", "--stack-limit-mib", "64", "--no-clock", "--"], 42),
            (["--stack-limit-mib", "64", "--time-limit", "15", "--", "--no-clock"], 40),
            (["--clock-coarsen-ns", "1000"], 40),
        ]:
            result = subprocess.run([*runner, exe, *flags], capture_output=True, timeout=10)
            assert (result.returncode, result.stdout, result.stderr) == (status, b"", b""), result
    print(f"{backend} matched standalone clock policy and guest argument boundaries")


def compare(tmp: Path, build: Path, bootstrap: Path, backend, runner, cc) -> None:
    wat = tmp / "dispatch.wat"
    wasm = tmp / "dispatch.wasm"
    wat.write_text(PROGRAM)
    encode(build, wat, wasm)
    inputs = wasm.read_bytes()
    compilers = {"bootstrap": bootstrap, "goose": build / "wtime-aot"}
    clock_policy(tmp, build, compilers, backend, runner)
    for size in (0, 262144):
        # A custom section crosses a leaf boundary without changing execution.
        module = inputs if size == 0 else inputs + b"\x00\x80\x80\x10\x00" + bytes(size - 1)
        wasm.write_bytes(module)
        leaves = b"".join(sha256(module[i:i + 262144]).digest() for i in range(0, len(module), 262144))
        digest = sha256(b"WTIME-MERKLE256K-1" + struct.pack("<Q", len(module)) + leaves).digest()
        profiles = []
        for trainer, compiler in compilers.items():
            profile = tmp / f"{trainer}-{size}.wtpgo"
            train = tmp / f"train-{trainer}"
            subprocess.run([compiler, wasm, "--backend", backend, "--pgo-gen", profile, "-o", train], check=True)
            invoke(train, 1, runner)
            data = profile.read_bytes()
            assert data[:8] == b"WTPGO2\0\0" and data[16:24] == digest[:8]
            assert struct.unpack_from("<II", data, 8) == (5, 1)
            counts = struct.unpack_from("<5Q", data, 40)
            assert counts == (0, 200, 0, 0, 1), (trainer, counts)
            site = struct.unpack_from("<QQII", data, 80)
            assert site == (200, 200, 3, 1), (trainer, site)
            profiles.append(data)
            for consumer, driver in compilers.items():
                exe = tmp / f"{trainer}-{consumer}"
                subprocess.run([driver, wasm, "--backend", backend, "--pgo-use", profile, "-o", exe], check=True)
                for slot in (1, 0, 2, 3, 4, 5, -1):
                    invoke(exe, slot, runner)
        assert profiles[0] == profiles[1], profiles
        if not size:
            diagnostics(tmp, wasm, compilers, backend, digest, profiles[0])
            target_changes(tmp, wasm, compilers, backend, runner)
            ranked_targets(tmp, wasm, compilers, backend, runner)
    print(f"{backend} matched 4 training profiles and 56 cross-compiler runs including alternate targets and traps")
    branches(tmp, build, compilers, backend, runner)
    for trips in (4, 200):
        libraries(tmp, build, compilers, backend, runner, cc, trips)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True, help="bootstrap wtime-aot binary")
    parser.add_argument("--build", type=Path, default=Path("build"))
    parser.add_argument("--backend", choices=("x64", "aarch64"), default="x64")
    parser.add_argument("--qemu", help="qemu-aarch64 executable when cross testing")
    parser.add_argument("--cc", default="cc", help="C compiler for the library caller")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        compare(Path(tmp), args.build, args.bootstrap, args.backend, [args.qemu] if args.qemu else [], args.cc)

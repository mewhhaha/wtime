#!/usr/bin/env python3
"""Replay the Rust x64 AOT differential matrix using the original ABI driver."""
import argparse
from collections import Counter
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def capture(source, trace, work):
    """Instrument a temporary checkout without changing the original comparisons."""
    scratch = work / "reference"
    scratch.mkdir()
    trace.mkdir()
    for file in ("Cargo.toml", "Cargo.lock"):
        shutil.copyfile(source / file, scratch / file)
    ignore = shutil.ignore_patterns("target", ".git")
    shutil.copytree(source / "crates", scratch / "crates", ignore=ignore)
    crate = scratch / "tools/wtime-aot"
    shutil.copytree(source / "tools/wtime-aot", crate, ignore=ignore)
    helpers = crate / "src/x64/tests_oracle/helpers.rs"
    needle = '    let root = crate::build::create_fresh_test_root("wtime-aot-x64-oracle");'
    code = helpers.read_text()
    if code.count(needle) != 1:
        raise RuntimeError("Rust AOT oracle entry changed")
    hook = (ROOT / "tests/fixtures/aot/capture.rs.in").read_text()
    helpers.write_text(code.replace(needle, hook + "\n" + needle))
    gc = helpers.with_name("gc.rs")
    needle = '    let root_sa = crate::build::create_fresh_test_root("wtime-aot-x64-gc-standalone");'
    code = gc.read_text()
    if code.count(needle) != 1:
        raise RuntimeError("Rust standalone GC test changed")
    hook = ('    let path = std::path::PathBuf::from(std::env::var_os("WTIME_TRACE_DIR").unwrap());\n'
            '    fs::write(path.join("standalone.wasm"), &wasm_sa).unwrap();\n')
    gc.write_text(code.replace(needle, hook + needle))
    env = dict(os.environ, WTIME_TRACE_DIR=str(trace), WTIME_AOT_REQUIRE_NATIVE_TESTS="1",
               CARGO_TARGET_DIR=str(work / "target"))
    subprocess.run(["cargo", "test", "--locked", "--lib", "x64::tests_oracle::"],
                   cwd=crate, env=env, check=True, timeout=600)


def matching_value(policy, expected, actual):
    if policy == "Exact":
        return expected == actual
    bits, mantissa = {"ArithNanF32": (32, 23), "ArithNanF64": (64, 52)}[policy]
    exponent = (1 << (bits - 1)) - (1 << mantissa)
    quiet = exponent | (1 << (mantissa - 1))
    value = int(expected, 16)
    if value & exponent == exponent and value & ((1 << mantissa) - 1):
        returned = int(actual, 16)
        return returned < 1 << bits and returned & quiet == quiet
    return expected == actual


def matches(expected, actual):
    if expected[0] == "GLOBAL":
        return len(actual) == 4 and actual[:2] == ["GLOBAL", "0"] and actual[3] == expected[1]
    if expected[0] == "MEM":
        return actual[:1] == ["MEM"] and actual[2:] == expected[1:]
    if len(actual) < 5 or actual[0] != "CALL" or actual[4:] != expected[2:]:
        return False
    if expected[0] == "Trap":
        return actual[1] in ("1", "2") and actual[2:4] == ["deadbeefcafebabe", expected[1]]
    return (actual[1] == "0" and actual[3] == "0" and
            matching_value(expected[0], expected[1], actual[2]))


def replay(case, aot, flags, driver, runner, out):
    image = out / "guest.so"
    image.unlink(missing_ok=True)
    proc = subprocess.run([aot, case / "guest.wasm", *flags, "--cdylib", "-o", image],
                          capture_output=True, timeout=60)
    if proc.returncode:
        return f"compiler {proc.returncode} {proc.stderr.decode(errors='replace').strip()[:200]}"
    lines = (case / "expected").read_text().splitlines()
    script = (case / "input").read_bytes()
    return check_driver(runner, driver, image, script, lines)


def check_driver(runner, driver, image, script, lines):
    proc = subprocess.run([*runner, driver, image], input=script, capture_output=True, timeout=30)
    if proc.returncode:
        return f"driver {proc.returncode} {proc.stderr.decode(errors='replace')[:200]}"
    output = proc.stdout.decode().splitlines()
    if not output or output[0] != "NEW_OK":
        return f"instance {output[:1]}"
    if len(output) != len(lines) + 1:
        return f"expected {len(lines)} results, got {len(output)-1}"
    for i, (want, got) in enumerate(zip(lines, output[1:], strict=True)):
        if not matches(want.split(), got.split()):
            command = script.decode().splitlines()[i + int(script.startswith(b"views\n"))]
            return f"#{i} {command} expected {want[:100]}, got {got[:100]}"
    return ""


def gc_pressure(case, driver, runner, work):
    # Reuse the image and the exact recursive graph checks from the Rust
    # fixture. One handle must survive more than 256 MiB of cumulative
    # allocations, a live set over 4 MiB, a rejected allocation and reuse.
    commands = (case / "input").read_bytes().splitlines(keepends=True)
    results = (case / "expected").read_text().splitlines()
    if len(commands) != 3 or len(results) != 3 or any(
            not line.startswith(b"call stress_ring ") for line in commands[:2]):
        raise RuntimeError("Rust GC stress sequence changed")
    live = 100_000
    total = live * (live - 1) // 2 & 0xffffffff
    extra = f"call stress_growth {live:016x}\ncall stress_growth 000000007fffffff\n".encode()
    script = b"".join(commands[:2]) * 2000 + extra + b"".join(commands)
    lines = results[:2] * 2000 + [f"Exact {total:016x} 0", "Trap 12 0"] + results
    return check_driver(runner, driver, work / "guest.so", script, lines)


def compare(args, trace, work):
    driver = work / "driver"
    subprocess.run([*shlex.split(args.cc), "-O1", "-o", driver, trace / "driver.c", "-ldl", "-lm"],
                   check=True, timeout=60)
    tests, failures = Counter(), Counter()
    passed = failed = calls = matched = 0
    flags = ["--backend", args.backend]
    if args.flag:
        flags.append("--" + args.flag)
    runner = [args.qemu] if args.qemu else []
    pressure = False
    for case in sorted(trace.glob("[0-9]*")):
        name = (case / "name").read_text()
        test = (case / "test").read_text()
        if args.filter and args.filter not in name:
            continue
        tests[test] += 1
        count = (case / "input").read_bytes().count(b"call ")
        calls += count
        try:
            error = replay(case, args.aot, flags, driver, runner, work)
            if not error and args.backend == "x64" and name == "x64_wasm_gc_cheney_4kib_stress":
                failure = gc_pressure(case, driver, runner, work)
                if failure:
                    raise SystemExit(f"extended GC pressure failed: {failure}")
                pressure = True
                print("x64 GC pressure passed 4,005 additional calls on one instance")
        except subprocess.TimeoutExpired as e:
            error = str(e)
        if error:
            failed += 1
            failures[test] += 1
            print(f"FAIL {case.name} {name} {error}", flush=True)
        else:
            passed += 1
            matched += count
            if args.verbose:
                print(f"PASS {case.name} {name} {count}", flush=True)
    print(f"{args.backend}: {passed}/{passed+failed} sequences, {matched}/{calls} calls in passing sequences, "
          f"{len(tests)-len(failures)}/{len(tests)} test groups with all captured sequences passing")
    if not args.filter and (passed + failed, calls, len(tests)) != (62, 1508, 52):
        raise SystemExit("unexpected Rust v0.15.0 sequence, call or group count")
    if args.backend == "x64" and not args.filter and not failed:
        if not pressure:
            raise SystemExit("missing Rust GC stress trace")
        guest = trace / "standalone.wasm"
        if not guest.is_file():
            raise SystemExit("missing standalone GC fixture, recapture with --reference")
        executable = work / "stress"
        subprocess.run([args.aot, guest, *flags, "-o", executable], check=True, timeout=60)
        executable.chmod(0o700)
        subprocess.run([*runner, executable], check=True, timeout=30)
        print("x64 standalone GC executable matched the Rust interpreter result")
    return int(bool(failed) or not passed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--backend", choices=("x64", "aarch64"), default="x64")
    parser.add_argument("--flag", choices=("opt-size", "baseline", "guard-pages", "spectre-mitigations"))
    parser.add_argument("--cc", default="cc")
    parser.add_argument("--qemu")
    parser.add_argument("--filter")
    parser.add_argument("--verbose", action="store_true")
    sources = parser.add_mutually_exclusive_group(required=True)
    sources.add_argument("--trace", type=Path, help="existing trace directory")
    sources.add_argument("--reference", type=Path, help="Rust v0.15.0 source checkout on Linux x64")
    parser.add_argument("--save", type=Path, help="new directory for reusable reference traces")
    args = parser.parse_args()
    if args.save and not args.reference:
        parser.error("--save requires --reference")
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp).resolve()
        trace = args.trace
        if args.reference:
            trace = args.save.resolve() if args.save else work / "traces"
            capture(args.reference, trace, work)
        return compare(args, trace, work)


if __name__ == "__main__":
    raise SystemExit(main())

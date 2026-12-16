#!/usr/bin/env python3
"""Replay the Rust x64 and ARM64 AOT comparisons using the original ABI driver."""
import argparse
from collections import Counter
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def capture_arm(crate, trace, work):
    """Observe the original ARM64 simulator after each interpreter comparison."""
    tests = crate / "src/aarch64/tests_aarch64"
    helpers = tests / "helpers.rs"
    source = helpers.read_text()
    hooks = {
        "    // 1. Reference `wtime-runtime` instance.": """
    use std::{fs, io::Write};
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::path::PathBuf::from(std::env::var_os("WTIME_TRACE_DIR").unwrap())
        .join(format!("{id:04}"));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("test"), std::thread::current().name().unwrap()).unwrap();
    fs::write(dir.join("name"), label).unwrap();
    fs::write(dir.join("guest.wasm"), wasm).unwrap();
    fs::write(dir.join("reference.so"), &img.elf).unwrap();
    let mut input = fs::File::create(dir.join("input")).unwrap();
    let mut expected = fs::File::create(dir.join("expected")).unwrap();
""",
        "        match ref_res {": """
        writeln!(input, "call {fname} {arg_bits:016x}").unwrap();
        if rc == 0 { writeln!(expected, "Exact {a64_res:016x} 0").unwrap(); }
        else { writeln!(expected, "Trap {a64_trap} 0").unwrap(); }
""",
        "        let a64_mem_base =": """
        writeln!(input, "mem 0 {mem_check_len}").unwrap();
        write!(expected, "MEM ").unwrap();
        for b in &ref_mem { write!(expected, "{b:02x}").unwrap(); }
        writeln!(expected).unwrap();
""",
    }
    for needle, hook in hooks.items():
        if source.count(needle) != 1:
            raise RuntimeError(f"ARM64 helper changed at {needle}")
        source = source.replace(needle, hook + needle)
    helpers.write_text(source)
    driver = (crate / "src/x64/tests_oracle/helpers.rs").read_text()
    (trace / "driver.c").write_text(driver.split('const ORACLE_DRIVER_C: &str = r#"', 1)[1].split('"#;', 1)[0])
    env = dict(os.environ, WTIME_TRACE_DIR=str(trace), CARGO_TARGET_DIR=str(work / "target"))
    subprocess.run(["cargo", "test", "--locked", "--lib", "aarch64::tests_aarch64::",
                    "--", "--test-threads=1"], cwd=crate, env=env, check=True)


def capture(source, trace, work, arm=False):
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
    if arm:
        return capture_arm(crate, trace, work)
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
    # Other tests spawning subprocesses can temporarily inherit the writer
    # of gc_stress.bin between fork and exec, causing ETXTBSY at launch.
    # Serialize the reference harness only. Keep the full oracle filter.
    subprocess.run(["cargo", "test", "--locked", "--lib", "x64::tests_oracle::",
                    "--", "--test-threads=1"],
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


def memory_nan_differences(expected, actual):
    """Report changed bytes in quiet NaN lanes after exact native agreement."""
    if expected[0] != "MEM" or actual[0] != "MEM":
        return None
    a, b = bytes.fromhex(expected[1]), bytes.fromhex(actual[2])
    if len(a) != len(b):
        return None
    offsets = []
    for i, (x, y) in enumerate(zip(a, b)):
        if x == y:
            continue
        for width, mask in ((4, 0x7fc00000), (8, 0x7ff8000000000000)):
            pos = i - i % width
            if pos + width <= len(a) and all(
                    int.from_bytes(data[pos:pos+width], "little") & mask == mask for data in (a, b)):
                offsets.append(i)
                break
        else:
            return None
    return offsets or None


def arm_compare(args, trace, work, driver):
    """Compare native ARM64 results, keeping rejected modules out of the call count."""
    flags = ["--backend", "aarch64", "--cdylib"]
    if args.flag:
        flags.append("--" + args.flag)
    runner = [args.qemu] if args.qemu else []
    admitted = calls = rejected = skipped_calls = 0
    differences = []
    failures = []
    for case in sorted(trace.glob("[0-9]*")):
        name = (case / "name").read_text()
        script = (case / "input").read_bytes()
        count = script.count(b"call ")
        native = []
        for producer in (args.arm_oracle, args.aot):
            if producer is None:
                # Replay the exact image exercised by the Rust simulator,
                # including its profile, size and incremental options.
                image = case / "reference.so"
            else:
                image = work / "guest.so"
                image.unlink(missing_ok=True)
                result = subprocess.run([producer, case / "guest.wasm", *flags, "-o", image],
                                        capture_output=True, timeout=60)
                if result.returncode:
                    if result.returncode != 4 or b"only supported for StoreCdylib target" not in result.stderr:
                        raise SystemExit(f"{name} unexpected rejection by {producer}: {result.stderr!r}")
                    native.append(("rejected", result.stdout, result.stderr))
                    continue
            result = subprocess.run([*runner, driver, image], input=script, capture_output=True,
                                    check=True, timeout=30)
            output = result.stdout.splitlines()
            if (not output or output[0] != b"NEW_OK"
                    or len(output) != len((case / "expected").read_bytes().splitlines()) + 1
                    or sum(line.startswith(b"CALL ") for line in output) != count):
                raise SystemExit(f"{name} incomplete ARM64 driver output from {producer}")
            native.append(("executed", result.stdout, result.stderr))
        if native[0] != native[1]:
            rust, goose = native[0][1], native[1][1]
            pos = next((i for i, (x, y) in enumerate(zip(rust, goose)) if x != y), min(len(rust), len(goose)))
            for label, (status, out, err) in zip(("Rust", "Goose"), native, strict=True):
                print(f"{name} {label} {status} stdout at byte {pos}={out[pos:pos+100]!r} stderr={err[:200]!r}")
            failures.append(name)
            continue
        if native[0][0] == "rejected":
            rejected += 1
            skipped_calls += count
        else:
            admitted += 1
            calls += count
            expected = (case / "expected").read_text().splitlines()
            actual = native[0][1].decode().splitlines()[1:]
            for want, got in zip(expected, actual, strict=True):
                if not matches(want.split(), got.split()):
                    differences.append(name)
                    if args.arm_tests:
                        offsets = memory_nan_differences(want.split(), got.split())
                        if not offsets:
                            raise SystemExit(f"{name} ARM64 simulator mismatch: {want[:100]} vs {got[:100]}")
                        print(f"{name} differs from simulator in quiet NaN bytes at offsets {offsets}")
                    else:
                        break
    if failures:
        raise SystemExit(f"ARM64 mismatches {failures}. Matched {admitted} sequences "
                         f"({calls} calls) and {rejected} admission errors.")
    totals = (44, 0, 407, 0) if args.arm_tests else (52, 10, 1100, 408)
    if (admitted, rejected, calls, skipped_calls) != totals:
        raise SystemExit(f"unexpected ARM64 coverage: {admitted=} {rejected=} {calls=} {skipped_calls=}")
    print(f"ARM64 matched Rust on {admitted} sequences ({calls} calls) and "
          f"{rejected} admission errors ({skipped_calls} calls not run)")
    print(f"Both ARM64 producers differed from the interpreter on {sorted(differences)}")
    if args.arm_tests:
        groups = {(case / "test").read_text() for case in trace.glob("[0-9]*")}
        if len(groups) != 23:
            raise SystemExit(f"Unexpected ARM64 oracle group count {len(groups)}")
    return 0


def compare(args, trace, work):
    driver = work / "driver"
    subprocess.run([*shlex.split(args.cc), "-O1", "-o", driver, trace / "driver.c", "-ldl", "-lm"],
                   check=True, timeout=60)
    if args.arm_oracle or args.arm_tests:
        return arm_compare(args, trace, work, driver)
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
    parser.add_argument("--arm-oracle", type=Path,
                        help="compare the full ARM64 matrix directly with this Rust wtime-aot")
    parser.add_argument("--filter")
    parser.add_argument("--arm-tests", action="store_true", help="use the original ARM64 comparisons (only use trusted traces, which contain native code)")
    parser.add_argument("--verbose", action="store_true")
    sources = parser.add_mutually_exclusive_group(required=True)
    sources.add_argument("--trace", type=Path, help="existing trace directory")
    sources.add_argument("--reference", type=Path, help="Rust v0.15.0 source checkout on Linux x64")
    parser.add_argument("--save", type=Path, help="new directory for reusable reference traces")
    args = parser.parse_args()
    if args.arm_tests and (args.backend != "aarch64" or args.arm_oracle or args.filter):
        parser.error("--arm-tests requires --backend aarch64 without --arm-oracle")
    if args.arm_oracle and (args.filter or args.backend != "aarch64"):
        parser.error("--arm-oracle requires the full aarch64 comparison")
    if args.save and not args.reference:
        parser.error("--save requires --reference")
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp).resolve()
        trace = args.trace
        if args.reference:
            trace = args.save.resolve() if args.save else work / "traces"
            capture(args.reference, trace, work, args.arm_tests)
        return compare(args, trace, work)


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Check conformance report output with an optional default Rust v0.15.0 runner."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
from pathlib import Path
import re
import shlex
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
IDENTITY = {"binary_sha256", "engine_revision", "implementation_sources", "replay", "text_tool"}
SUITES = [
    ("interactions", "all-phase3-core", 15),
    ("mvp", "mvp", 18480),
    ("core3", "stable-core", 62968),
    ("phase3", "all-phase3-core", 64297),
]


def original_scripts(root):
    """Extract the WAST inputs embedded in the v0.15.0 script tests."""
    src = (root / "tools/wtime-conformance/src/script.rs").read_text()
    wide = re.search(r'const WIDE: &str = r#"(.*?)"#;', src)[1]
    cases = []
    for name, body in re.findall(r'\n    fn (t\d+_\w+)\(\) \{(.*?)\n    \}', src, re.S):
        if name == "t135_case_02":
            # Requires the 10 ms library watchdog exercised by test_workers.
            continue
        if name == "t013_case_01":
            profile = "stable-core"
        elif name.startswith(("t012_", "t034_")) or name in ("t013_case_02", "t013_case_03"):
            profile = "mvp"
        else:
            profile = "all-phase3-core"
        for raw, quoted in re.findall(r'r#"(.*?)"#|("(?:[^"\\]|\\.)*")', body, re.S):
            script = raw or json.loads(quoted)
            if script.startswith(("(", "{WIDE}")):
                cases.append((name, profile, script.replace("{WIDE}", wide)))
        if name == "t013_thread_shared_memory":
            script = (root / "tests/fixtures/conformance/thread.wast").read_text()
            cases.append((name, profile, script))
    assert len(cases) == 25 and len({name for name, _, _ in cases}) == 19
    return cases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--oracle", type=Path)
    parser.add_argument("--locked", action="store_true", help="Also run all named suites from .cache")
    parser.add_argument("--rust-source", type=Path, help="Compare WAST inputs from the Rust checkout")
    parser.add_argument("--jobs", type=int, default=1, help="parallel locked suite reports")
    args = parser.parse_args()
    if args.rust_source and not args.oracle:
        parser.error("--rust-source requires --oracle")
    elf = args.target.with_suffix(".elf")
    binary_hash = sha256(elf.read_bytes()).hexdigest()

    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp) / "nested dir" / "report's file.json"

        def run(binary, command, report):
            report.unlink(missing_ok=True)
            result = subprocess.run([binary, *command], cwd=ROOT, capture_output=True, timeout=300)
            data = json.loads(report.read_bytes()) if report.exists() else None
            return (result.returncode, result.stdout, result.stderr), data

        def check(command, status=None, selected=None, failed=0, *, destination=report):
            output, result = run(args.target, command, destination)
            if status is None:
                # The oracle supplies the full expected report for each script.
                assert args.oracle and result is not None, (command, output)
            else:
                assert output[0] == status, (command, output)
                assert (result is None) == (selected is None), (command, output)
            if args.oracle:
                expected, reference = run(args.oracle, command, destination)
                assert output == expected, (command, output, expected)
                assert (reference is None) == (result is None), command
                if result is not None:
                    assert result.keys() == reference.keys()
                    for key in result.keys() - IDENTITY:
                        assert result[key] == reference[key], (command, key, result[key], reference[key])
            if result is not None:
                if status is not None:
                    assert result["selected"] == result["executed"] == selected
                    assert result["failed"] == failed and result["skipped"] == result["unsupported"] == 0
                assert result["binary_sha256"] == binary_hash
                assert result["text_tool"] == "wtime Goose"
                assert result["implementation_sources"]
                for source, digest in result["implementation_sources"].items():
                    assert sha256((ROOT / source).read_bytes()).hexdigest() == digest, source
                assert shlex.split(result["replay"]) == [str(elf), "--allow-files", "/", "--", *command]
            return result

        for command in ([], ["encode"], ["run"], ["run", "--profile"], ["run", "--mode", "other"],
                        ["run", "--profile", "mvp"], ["run", "--filter", "bad", "--mode", "decoded"],
                        ["run", "--register-entry-threshold", "1"],
                        ["run", "--register-entry-threshold", "1", "--register-entry-threshold", "2"]):
            check(command, 1)
        for value in ("", "0", "-1", "+3", "3.0", "1_0", "0x3", " 3", "03",
                      "18446744073709551615", "18446744073709551616"):
            check(["run", "--register-entry-threshold", value], 1)
        for mode in ("decoded", "portable", "compact", "reference"):
            check(["run", "--mode", mode, "--register-entry-threshold", "3"], 1)

        def suite(name, profile="stable-core", destination=report):
            return ["run", "--profile", profile, "--suite", str(name), "--report", str(destination)]

        scalar = suite("tests/fixtures/conformance/scalar.wast")
        for mode in ("compact", "reference", "register"):
            check(scalar + ["--mode", mode], 1)
        check(scalar + ["--mode", "portable", "--filter", "sca"], 0, 5)
        check(scalar + ["--filter", "unknown"], 1, 0, 1)
        check(suite("interactions", "all-phase3-core") + ["--filter", "no-such-prefix"], 1, 0, 1)
        empty = Path(tmp) / "module.wast"
        empty.write_text("(module)")
        original = check(suite(empty), 1, 0)["source_hash"]
        assert original.endswith(f";{empty}:{sha256(empty.read_bytes()).hexdigest()}")
        assert check(suite(empty), 1, 0)["source_hash"] == original
        empty.write_text("(module (func))")
        modified = check(suite(empty), 1, 0)["source_hash"]
        assert modified != original and modified.endswith(f";{empty}:{sha256(empty.read_bytes()).hexdigest()}")
        bad = Path(tmp) / "errors.wast"
        bad.write_text("""(module (func (export "x") (result i32) i32.const 3))
(assert_return (invoke "x") (i32.const 7))
(assert_return (invoke "x"))
(assert_trap (invoke "x") "unreachable")
(assert_invalid (module (func)) "type mismatch")
(assert_return (invoke "y"))
""")
        errors = check(suite(bad), 1, 5, 5)["errors"]
        assert len(errors) == 5 and errors[0].endswith("byte 55: result mismatch: I32(3) versus I32(7)")
        bad.write_text('(module (func (export "f") unreachable))\n(invoke "f")\n(invoke "f")')
        traps = check(suite(bad), 1, 2, 2)["errors"]
        assert len(traps) == 2 and all("\nwasm backtrace:" in error for error in traps)
        bad.write_text('(invoke "missing")\n(assert_malformed (module (func unknown)) "bad")')
        parse = check(suite(bad), 1, 0, 1)
        assert len(parse["errors"]) == 1 and parse["text_tool_errors"] == 1
        bad.write_text('(assert_malformed (module quote "(func unknown)") "bad")')
        check(suite(bad), 0, 1)
        print("CLI options, filters, empty selection, failures and report metadata passed")
        if args.oracle:
            root = Path(tmp)
            invalid = root / "invalid.wast"
            invalid.write_bytes(b"\xff")
            directory = root / "directory"
            directory.mkdir()
            missing = root / "missing"
            out = root / "out.wasm"
            for path in (missing, directory, invalid, empty / "child"):
                check(["encode", str(path), "-o", str(out)], 1)
                assert not out.exists()
            for path in (missing / "child", directory, empty / "child"):
                check(["encode", str(empty), "-o", str(path)], 1)
            for path in (directory, empty / "child", empty / "subdir" / "child"):
                check([*suite(empty)[:-1], str(path)], 1)
            check(suite(invalid), 1)
            check(suite(missing), 1, 0, 1)
            print("12 input, output and report path checks matched the oracle")
            cases = ROOT / "tests/fixtures/conformance/report-cases.txt"
            scripts = cases.read_text().splitlines()
            for number, script in enumerate(scripts, 1):
                path = Path(tmp) / f"case-{number}.wast"
                path.write_text(script)
                check(suite(path))
            print(len(scripts), "individual WAST reports matched the oracle")
        if args.rust_source:
            originals = original_scripts(args.rust_source)
            for i, (name, profile, source) in enumerate(originals):
                path = root / f"{name}-{i}.wast"
                path.write_text(source)
                check(suite(path, profile))
            print(len(originals), "inputs from 19 Rust script tests matched the oracle")

        def locked(case):
            name, profile, count = case
            path = report.with_name(f"{name} {report.name}")
            result = check(suite(name, profile, path), 0, count, destination=path)
            assert not result["errors"] and not result["text_tool_errors"]
            print(name, count, "assertions passed")

        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            list(pool.map(locked, SUITES if args.locked else SUITES[:1]))


if __name__ == "__main__":
    main()

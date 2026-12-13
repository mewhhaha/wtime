#!/usr/bin/env python3
"""Replay WIT and option sets from the original Rust bindgen integration tests.

This exercises code generation through the CLI. Macro expansion, embedding and
the Rust tests' own source_files and execution checks are separate requirements.
"""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile


def fixtures(source, tmp):
    tests = dict(re.findall(r"#\[test\]\s*fn (\w+)\(\) \{(.*?)(?=\n#\[test\]|\Z)", source, re.S))
    if len(tests) != 13:
        raise ValueError(f"expected 13 Rust tests, found {len(tests)}")
    for test, text in tests.items():
        raw = re.findall(r'r#"(.*?)"#', text, re.S)
        name = test + ".wit"
        path = tmp / name
        if test.startswith("multi_file"):
            path.mkdir()
            dep = path / "deps/acme-common-0.2.0"
            dep.mkdir(parents=True)
            for dst, data in zip((dep / "types.wit", path / "types.wit", path / "world.wit"), raw, strict=True):
                dst.write_text(data)
            yield [name]
            yield [name, "--guest", "--world", "app"]
            continue
        if test.startswith("guest_rejects"):
            assert len(raw) == 4
            for index, data in enumerate(raw):
                single = f"async-{index}.wit"
                (tmp / single).write_text(data)
                yield [single, "--world", "app", "--guest"]
                yield [single, "--world", "app"]
            continue
        data = raw[0]
        if test.startswith("guest_flags"):
            data = data.format(", ".join(f"f{i}" for i in range(65)))
        path.write_text(data)
        if test.startswith("cli_binary"):
            yield [name, "--world", "cli-world", "--async-exports"]
        elif test.startswith("generate_from_doc"):
            yield [name]
            yield [name, "--world", "missing"]
            yield [name, "--module-prefix", "   "]
        elif test.startswith("derive_serde"):
            yield [name, "--derive-serde", "--module-prefix", "my_custom_host"]
        else:
            options = []
            world = re.search(r'world: Some\("([^"]+)"', text)
            if world:
                options.extend(["--world", world[1]])
            for flag in ("async_exports", "async_imports", "guest"):
                if flag + ": true" in text:
                    options.append("--" + flag.replace("_", "-"))
            yield [name, *options]
            if test.startswith("guest_bindings_compile"):
                yield [name, *options[:-1]]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path, help="Rust wtime checkout at 2fe6f48")
    parser.add_argument("--bindgen", type=Path, default=Path("build/wtime-bindgen"))
    args = parser.parse_args()
    tool = args.rust.resolve() / "tools/wtime-bindgen"
    total = passed = 0
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        for argv in fixtures((tool / "tests/bindgen.rs").read_text(), tmp):
            total += 1
            rust, goose = [subprocess.run([exe, *argv], cwd=tmp, capture_output=True, timeout=15)
                           for exe in (tool / "target/debug/wtime-bindgen", args.bindgen.resolve())]
            label = " ".join(argv)
            if rust.returncode not in (0, 1):
                raise RuntimeError(f"reference failed on {label}: {rust.stderr!r}")
            if (rust.returncode, rust.stdout, rust.stderr) == (goose.returncode, goose.stdout, goose.stderr):
                passed += 1
                print("PASS", label)
            else:
                print("FAIL", label, f"exit {rust.returncode}/{goose.returncode}",
                      f"bytes {len(rust.stdout)}/{len(goose.stdout)}", goose.stderr[:150])
    print(f"Matched {passed}/{total} Rust bindgen fixture invocations")
    if passed != total:
        raise SystemExit(1)


if __name__ == "__main__":
    main()

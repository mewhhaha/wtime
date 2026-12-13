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


def fixtures(tests, tmp):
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


def compile_guests(test, code, tmp):
    """Expand the original implementation snippets against the Goose-generated source."""
    templates = re.findall(r'let (\w+) = format!\(\s*r#"\s*(\{(?:guest_)?code\}.*?)"#', test, re.S)
    diagnostics = {"double_move_guest": "use of moved value", "borrow_as_own_guest": "mismatched types"}
    for name, template in templates:
        program = template.format(code=code, guest_code=code)
        (tmp / "guest.rs").write_text(program)
        result = subprocess.run(["rustc", "--edition=2024", "-Dwarnings", "--crate-type=cdylib",
                                 "--target=wasm32-unknown-unknown", "guest.rs", "-o", "guest.wasm"],
                                cwd=tmp, capture_output=True, text=True, timeout=90)
        if name in diagnostics:
            if result.returncode == 0 or diagnostics[name] not in result.stderr:
                raise RuntimeError(f"expected {diagnostics[name]} in {name}: {result.stderr}")
        elif result.returncode or not (tmp / "guest.wasm").read_bytes().startswith(b"\0asm"):
            raise RuntimeError(f"failed to compile {name}: {result.stderr}")
        print("PASS wasm32", name)
    return len(templates)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path, help="Rust wtime checkout at 2fe6f48")
    parser.add_argument("--bindgen", type=Path, default=Path("build/wtime-bindgen"))
    parser.add_argument("--compile-guests", action="store_true", help="Compile original guest implementations where source matches")
    args = parser.parse_args()
    tool = args.rust.resolve() / "tools/wtime-bindgen"
    source = (tool / "tests/bindgen.rs").read_text()
    tests = dict(re.findall(r"#\[test\]\s*fn (\w+)\(\) \{(.*?)(?=\n#\[test\]|\Z)", source, re.S))
    if len(tests) != 13:
        raise ValueError(f"expected 13 Rust tests, found {len(tests)}")
    total = passed = compiled = 0
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        for argv in fixtures(tests, tmp):
            total += 1
            rust, goose = [subprocess.run([exe, *argv], cwd=tmp, capture_output=True, timeout=15)
                           for exe in (tool / "target/debug/wtime-bindgen", args.bindgen.resolve())]
            label = " ".join(argv)
            if rust.returncode not in (0, 1):
                raise RuntimeError(f"reference failed on {label}: {rust.stderr!r}")
            if (rust.returncode, rust.stdout, rust.stderr) == (goose.returncode, goose.stdout, goose.stderr):
                passed += 1
                print("PASS", label)
                if args.compile_guests and "--guest" in argv and goose.returncode == 0:
                    compiled += compile_guests(tests[Path(argv[0]).stem], goose.stdout.decode(), tmp)
            else:
                print("FAIL", label, f"exit {rust.returncode}/{goose.returncode}",
                      f"bytes {len(rust.stdout)}/{len(goose.stdout)}", goose.stderr[:150])
    print(f"Matched {passed}/{total} Rust bindgen fixture invocations")
    if args.compile_guests:
        print(f"Checked {compiled}/9 original wasm32 guest implementations including negative tests")
        if compiled != 9:
            raise SystemExit(1)
    if passed != total:
        raise SystemExit(1)


if __name__ == "__main__":
    main()

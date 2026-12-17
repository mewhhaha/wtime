#!/usr/bin/env python3
"""Replay WIT input from the original component tests through both bindgen CLIs."""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile

from release_versions import generated_source


LITERAL = r'(r#".*?"#|"(?:\\.|[^"\\])*")'


def source(literal):
    return literal[3:-2] if literal.startswith('r#"') else json.loads(literal)


def fixtures(tmp, tests):
    for name, body in tests:
        inline = re.findall(r'parse_wit\(\s*' + LITERAL, body, re.S)
        inline += re.findall(r'let (?:same_pkg|src) = ' + LITERAL, body, re.S)
        for i, literal in enumerate(inline):
            filename = f"{name}-{i}.wit"
            (tmp / filename).write_text(source(literal))
            yield filename

        files = re.findall(r'tmp.write\(\s*"([^"]+)",\s*' + LITERAL, body, re.S)
        if name == "forward_declarations_and_later_top_level_aliases_match_between_file_and_dir":
            files.append(("all.wit", inline[0]))
        if not files and not inline:
            raise SystemExit(f"No WIT inputs found for {name}")
        for key, literal in files:
            path = tmp / name / key
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(source(literal))
        if files:
            yield name
            if name == "parse_wit_path_supports_both_single_file_and_directory":
                yield name + "/single.wit"


def integration_fixtures(tmp, root):
    for suite in ("component_model", "component_async"):
        text = (root / f"{suite}.rs").read_text()
        cases = re.findall(
            r"^fn (wit_\w+|remediation_reject_transitive_borrow_in_future_and_stream_wit_and_binary)"
            r"\(\) \{(.*?)(?=^\})", text, re.S | re.M)
        for name, body in cases:
            inputs = re.findall(r'r#"(.*?)"#', body, re.S)
            inputs += [source(x) for x in re.findall(r'parse_wit\(("(?:\\.|[^"\\])*")', body)]
            if name == "wit_parse_with_external_context_and_component_types":
                # Supply the external interface through the CLI dependency directory.
                dep, consumer = inputs
                bundle = tmp / name
                (bundle / "deps").mkdir(parents=True)
                (bundle / "deps/base.wit").write_text(dep)
                (bundle / "consumer.wit").write_text(consumer)
                yield name
            else:
                for i, contents in enumerate(inputs):
                    filename = f"{name}-{i}.wit"
                    (tmp / filename).write_text(contents)
                    yield filename


def run(tmp, tool, path):
    result = subprocess.run([tool, path], cwd=tmp, capture_output=True, timeout=15)
    return result.returncode, result.stdout, result.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Checkout of Rust wtime v0.15.0")
    parser.add_argument("--bindgen", type=Path, default=Path("build/wtime-bindgen"))
    args = parser.parse_args()
    rust = (args.reference / "tools/wtime-bindgen/target/debug/wtime-bindgen").resolve(strict=True)
    goose = args.bindgen.resolve(strict=True)
    text = (args.reference / "tools/wtime-component/src/wit.rs").read_text()
    tests = re.findall(r'#\[test\]\s*fn (\w+)\(\) \{(.*?)(?=\n    #\[test\]|\Z)', text, re.S)
    passed = 0
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        paths = list(fixtures(tmp, tests))
        if (len(tests), len(paths)) != (10, 19):
            raise SystemExit(f"Unexpected coverage of {len(tests)} tests and {len(paths)} WIT inputs")
        extra = list(integration_fixtures(tmp, args.reference / "tools/wtime-component/tests"))
        if len(extra) != 8:
            raise SystemExit(f"Unexpected integration coverage of {len(extra)} WIT inputs")
        paths.extend(extra)
        for path in paths:
            code, stdout, stderr = run(tmp, rust, path)
            expected = code, generated_source(stdout), stderr
            actual = run(tmp, goose, path)
            if expected == actual and expected[0] in (0, 1):
                passed += 1
                continue
            print(path, "exit", expected[0], actual[0])
            for label, left, right in zip(("stdout", "stderr"), expected[1:], actual[1:]):
                if left != right:
                    offset = next((i for i, (x, y) in enumerate(zip(left, right)) if x != y), min(len(left), len(right)))
                    print(label, offset, left[offset:offset+100], right[offset:offset+100])
    print(f"Matched {passed}/{len(paths)} inputs from component WIT unit and integration tests")
    if passed != len(paths):
        raise SystemExit(1)


if __name__ == "__main__":
    main()

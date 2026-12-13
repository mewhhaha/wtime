"""Compare rejected CLI inputs from the Rust wtime-run parser tests."""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile


def rejected(source):
    # Literal parse_args(s(&[...])) rejections, including multiline tests.
    pattern = r"assert!\(\s*parse_args\(s\(&\[([^\]]*)\]\)\)\s*\.is_err\(\)\s*\);"
    inputs = re.findall(pattern, source.read_text(), re.S)
    if len(inputs) != 36:
        raise RuntimeError(f"Expected 36 v0.15.0 parser rejections, found {len(inputs)}")
    return [json.loads("[" + case.strip().rstrip(",") + "]") for case in inputs]


def check(args, tmp):
    host = args.rust_checkout.resolve() / "tools/wtime-component-host"
    rust = host / "target/debug/wtime-run"
    runner = args.runner.resolve()

    def run(tool, *argv):
        p = subprocess.run([tool, *argv], cwd=tmp, capture_output=True, timeout=15)
        return p.returncode, p.stdout, p.stderr

    help_text = {}
    for tool in (runner, rust):
        code, stdout, stderr = run(tool, "--help")
        assert code == 0 and stdout and not stderr, (tool, code, stderr)
        help_text[tool] = stdout
    inputs = rejected(host / "src/main.rs")
    complete = 0
    for argv in inputs:
        expected = run(rust, *argv)
        actual = run(runner, *argv)
        assert expected[:2] == actual[:2] == (2, b""), (argv, expected[:2], actual[:2])
        for tool, result in [(runner, actual), (rust, expected)]:
            first, split, usage = result[2].partition(b"\n\n")
            assert split and first and usage in (help_text[tool], help_text[tool] + b"\n"), (tool, argv, result[2])
        assert actual[2].partition(b"\n\n")[0] == expected[2].partition(b"\n\n")[0], (argv, actual[2], expected[2])
        complete += actual == expected
    print(f"Matched status, stdout and diagnostic on {len(inputs)} rejected command lines. "
          f"{complete}/{len(inputs)} including the usage text.")
    if args.strict_usage and complete != len(inputs):
        raise SystemExit(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--strict-usage", action="store_true", help="also require identical help text")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        check(args, Path(td))

#!/usr/bin/env python3
"""Check the typed-call fixtures and the original Rust embedding tests."""
import argparse
from pathlib import Path
import subprocess
import tempfile

FIXTURES = Path(__file__).resolve().parents[1] / "tests/fixtures/typed"


def capture(root, tmp):
    # Compile just the original byte construction expressions separately.
    # This leaves both the reference source and its test binaries unchanged.
    internal = (root / "src/typed.rs").read_text().split("mod tests {")[1]
    external = (root / "tests/typed_api.rs").read_text()
    source = internal[internal.index("fn leb("):internal.index("#[test]")]
    policy = (root / "tests/performance/p016.rs").read_text()
    source += policy[policy.index("const WASM:"):policy.index("fn guest(")]
    source += "\nfn main() {\n"
    source += 'std::fs::write("increment.wasm", WASM).unwrap();\n'
    for label, src, test, var, end in (
        ("calc", external, "external_consumer_typed_func", "mut wasm", "let engine"),
        ("greet", external, "external_consumer_typed_store", "mut wasm", "#[derive"),
        ("run", internal, "typed_store_stateful", "mut wasm", "let engine"),
        ("add", internal, "typed_store_and_typed_func_work", "mut wasm", "let module"),
        ("mixed", internal, "typed_func_validates", "wasm", "let module"),
        ("memory", internal, "typed_func_validates", "mut mem_wasm", "let mem_mod"),
    ):
        body = src.split("fn " + test, 1)[1]
        start = body.index("let " + var + " =")
        source += "{\n" + body[start:body.index(end, start)]
        source += f'std::fs::write("{label}.wasm", {var.split()[-1]}).unwrap();\n}}\n'
    for label in ("trap", "loop"):
        body = internal.split(f"let {label}_mod = engine", 1)[1].split(".compile(&", 1)[1]
        expression = body[:body.index(".unwrap()")].rstrip()[:-1]
        source += f'std::fs::write("{label}.wasm", {expression}).unwrap();\n'
    (tmp / "capture.rs").write_text(source + "}\n")
    subprocess.run(["rustc", "--edition=2024", "capture.rs"], cwd=tmp, check=True)
    subprocess.run([tmp / "capture"], cwd=tmp, check=True)
    for path in ("compact/long_metadata.wasm", "plans/wide_local.wasm"):
        fixture = root / "tests/fixtures/performance" / path
        (tmp / fixture.name).write_bytes(fixture.read_bytes())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    for count, options in ((6, ["--lib", "typed::tests::"]),
                           (6, ["--all-features", "--lib", "typed::tests::"]),
                           (3, ["--test", "typed_api"]),
                           (2, ["--test", "performance", "p016_"]),
                           (2, ["--test", "performance", "--all-features", "p016_reference_"]),
                           (4, ["--test", "performance", "p036_public_"])):
        p = subprocess.run(["cargo", "test", "--locked", *options], cwd=root,
                           stdout=subprocess.PIPE, text=True, check=True)
        print(p.stdout, end="")
        if f"{count} passed; 0 failed; 0 ignored;" not in p.stdout:
            raise AssertionError("unexpected number of typed tests")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        capture(root, tmp)
        for path in sorted(tmp.glob("*.wasm")):
            if path.read_bytes() != (FIXTURES / path.name).read_bytes():
                raise AssertionError(f"typed fixture differs from Rust: {path.name}")
            print(f"Matched {path.name}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Compare Rust's seven embedding interactions with a Goose Store on identical Wasm."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_linux_test


def capture(reference, tmp, all_features=False):
    root = reference.resolve() / "tools/wtime-conformance"
    build_result = subprocess.run(
        ["cargo", "test", "--locked", *(["--all-features"] if all_features else []), "--test", "interactions", "--no-run", "--message-format=json"],
        cwd=root, stdout=subprocess.PIPE, text=True, check=True,
    )
    artifacts = [json.loads(line) for line in build_result.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in artifacts if a["reason"] == "compiler-artifact"}
    subprocess.run([targets["interactions"]["executable"]], cwd=root, timeout=60, check=True)
    # Preserve the tests and intercept the encoder's return value before it enters the Engine.
    source = (root / "tests/interactions.rs").read_text()
    original = "fn modules(source: &str) -> Vec<Vec<u8>> {"
    assert source.count(original) == 1
    instrumented = source.replace(original, r"""
fn modules(source: &str) -> Vec<Vec<u8>> {
    let result = encoded(source);
    let thread = std::thread::current();
    let test = thread.name().unwrap();
    let dir = std::path::PathBuf::from(std::env::var_os("WTIME_MODULES").unwrap());
    for (i, bytes) in result.iter().enumerate() {
        let prefix = if test.starts_with("t163") { &test[..12] } else { &test[..4] };
        std::fs::write(dir.join(format!("{prefix}-{i}.wasm")), bytes).unwrap();
    }
    result
}
fn encoded(source: &str) -> Vec<Vec<u8>> {
""")
    fixtures = (reference.resolve() / "tests/fixtures").as_posix()
    path = tmp / "capture.rs"
    path.write_text(instrumented.replace("../../../tests/fixtures", fixtures))
    command = ["rustc", "--edition=2024", "--test", str(path), "-o", str(tmp / "capture")]
    for crate in ("wtime_runtime", "wtime_types", "wast"):
        library = next(Path(p) for p in targets[crate]["filenames"] if p.endswith(".rlib"))
        command.extend(["-L", f"dependency={library.parent}", "--extern", f"{crate}={library}"])
    subprocess.run(command, cwd=root, check=True)
    subprocess.run([tmp / "capture"], cwd=root, timeout=60, check=True,
                   env={**os.environ, "WTIME_MODULES": str(tmp)})
    expected = {"t163_case_01": 2, "t163_case_02": 3, "t163_case_03": 1,
                "t141": 1, "t142": 1, "t115": 1, "t146": 2}
    files = {f"{name}-{i}.wasm" for name, count in expected.items() for i in range(count)}
    assert files == {file.name for file in tmp.glob("*.wasm")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--all-features", action="store_true")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        capture(args.reference, tmp, args.all_features)
        exe = build_linux_test(tmp, "interactions", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
        subprocess.run([exe, "--allow-files", "/", "--", tmp], timeout=60, check=True)


if __name__ == "__main__":
    main()

"""Compile a test-only probe against a locked, all-feature Rust runtime."""
import json
from pathlib import Path
import subprocess


def compile_probe(root: Path, tmp: Path, text: str, *, tests=False, all_features=True) -> Path:
    features = ["--all-features"] if all_features else []
    out = subprocess.check_output(
        ["cargo", "build", "--locked", *features, "--lib", "--message-format=json"],
        cwd=root, text=True)
    artifacts = (json.loads(line) for line in out.splitlines())
    lib = next(Path(name) for a in artifacts if a["reason"] == "compiler-artifact"
               and a["target"]["name"] == "wtime_runtime" for name in a["filenames"] if name.endswith(".rlib"))
    (tmp / "src").mkdir()
    (tmp / "fixtures").symlink_to(root / "tests/fixtures", target_is_directory=True)
    source = tmp / "src/probe.rs"
    source.write_text(text)
    exe = tmp / "reference"
    command = ["rustc", "--edition=2024", "-o", exe, source, "-L", f"dependency={lib.parent}/deps",
               "--extern", f"wtime_runtime={lib}"]
    if tests:
        command.append("--test")
    subprocess.run(command, cwd=root, check=True)
    return exe

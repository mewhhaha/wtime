"""Run a Rust test target, then collect fixtures from a temporary instrumented copy."""
import json
import os
from pathlib import Path
import subprocess


def capture_test(root, tmp, name, instrument):
    result = subprocess.run(
        ["cargo", "test", "--locked", "--all-features", "--test", name, "--no-run", "--message-format=json"],
        cwd=root, stdout=subprocess.PIPE, text=True, check=True,
    )
    artifacts = [json.loads(line) for line in result.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in artifacts if a["reason"] == "compiler-artifact"}
    subprocess.run([targets[name]["executable"]], cwd=root, check=True, timeout=120)
    source = (root / f"tests/{name}.rs").read_text()
    path = tmp / f"{name}.rs"
    path.write_text(instrument(source))
    lib = next(Path(p) for p in targets["wtime_runtime"]["filenames"] if p.endswith(".rlib"))
    cmd = ["rustc", "--edition=2024", "--test", str(path), "-o", str(tmp / name),
           "-L", f"dependency={lib.parent}", "--extern", f"wtime_runtime={lib}"]
    for feature in ("register-executor", "compact-executor", "execution-reference"):
        cmd.extend(["--cfg", f'feature="{feature}"'])
    subprocess.run(cmd, cwd=root, check=True)
    subprocess.run([tmp / name], cwd=root, check=True, timeout=120,
                   env={**os.environ, "WTIME_MODULES": str(tmp)})

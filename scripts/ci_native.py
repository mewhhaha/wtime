"""Verify the current runner's native tools and publish Store metadata inputs."""
import os
from pathlib import Path
import subprocess
import sys


def check(name, *args):
    subprocess.run([sys.executable, "-B", f"scripts/check_{name}.py", *args], check=True)


def main(target):
    images = Path("images")
    tools = images / "arm64" if target == "aarch64-macos" else images
    if target == "x86_64-linux":
        tools = Path("build")
    suffix = ".exe" if os.name == "nt" else ""
    runner = tools / ("wtime-run" + suffix)
    check("c_embedding", tools, images / "clients")
    check("native_wasi", tools / ("wtime-wasi" + suffix), images)
    if target != "x86_64-linux":
        check("cli", "--build", tools)
        check("store_cache", "--commands-only", runner)
    if not target.endswith("-linux"):
        check("native_wasi", tools / ("wtime-wasi-run" + suffix), images)
        check("desktop_network", tools)
        check("desktop_aot", "--aot", tools / ("wtime-aot" + suffix))
        if target.endswith("-macos"):
            check("goose_host", "--build", tools)
            check("goose_imports", "--build", tools)
        check("reactor", "--desktop", tools, "--threads")
        check("shutdown", "--desktop", tools)
    if target in ("aarch64-macos", "aarch64-linux"):
        check("aot_workers", "--aot", tools / "wtime-aot", "--module", tools / "wtime-aot.wasm")
    if target == "aarch64-macos":
        check("standalone_host", "--aot", tools / "wtime-aot", "--encoder", tools / "wtime-conformance",
              "--program", tools / "standalone-host.wasm", "--compiler", tools / "wtime-aot.wasm",
              "--host", tools / "macos-host.wasm")
    check("store_targets", "--execute", runner, target, images)
    check("store_targets", "--capture", tools, target, "fixtures")


if __name__ == "__main__":
    main(sys.argv[1])

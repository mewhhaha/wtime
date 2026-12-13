#!/usr/bin/env python3
"""Compare Linux x64 standalone file and directory imports with the Rust runtime."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def compare(tmp: Path, build: Path, oracle: Path) -> None:
    root = tmp / "granted"
    root.mkdir()
    folder = root / "files"
    folder.mkdir()
    names = [f"entry-{i:04d}".encode() for i in range(600)]
    names.extend([b"a", b"aa", b".hidden", b"\xff", b"z" * 255])
    for name in [*reversed(names), b"skip\nline"]:
        (folder / os.fsdecode(name)).touch()
    listing = b"".join(name + b"\n" for name in sorted(names))
    wat = tmp / "files.wat"
    wasm = wat.with_suffix(".wasm")
    # Print the slice from the callback's single allocation. The payload
    # crosses the original page boundary and forces reserve to grow memory.
    wat.write_text("""(module
      (import "env" "gs_os_read_file" (func $read (param i64 i64 i64) (result i32)))
      (import "env" "gs_os_list_dir" (func $list (param i64 i64 i64) (result i32)))
      (import "goose" "write" (func $write (param i64 i32)))
      (memory 1 8)
      (data (i32.const 16) "inputfiles")
      (global $size (mut i32) (i32.const 0))
      (func (export "goose.reserve") (param i64 i64) (result i64)
        local.get 1 i32.wrap_i64 global.set $size
        i32.const 3 memory.grow drop
        i64.const 65536)
      (func (export "_start")
        i64.const 16 i64.const 5 i64.const 0 call $read
        if i64.const 65536 global.get $size call $write end
        i64.const 21 i64.const 5 i64.const 0 call $list
        if i64.const 65536 global.get $size call $write end))""")
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    executables = []
    for name, compiler in [("rust", oracle), ("goose", build / "wtime-aot")]:
        exe = tmp / name
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", exe], check=True)
        executables.append(exe)
    cases = 0
    for size in (0, 4095, 4096, 4097, 131073):
        content = (bytes(range(256)) * (size // 256 + 1))[:size]
        (root / "input").write_bytes(content)
        for limit in (None, 4096, 131073):
            flags = [] if limit is None else ["--allow-files", str(root), "--output-limit", str(limit)]
            expected = (content if limit and size <= limit else b"") + (
                listing if limit and len(listing) <= limit else b"")
            for exe in executables:
                out = subprocess.run([exe, *flags], cwd=root, capture_output=True, timeout=15, check=True)
                if out.stdout != expected or out.stderr:
                    raise AssertionError((exe.name, size, limit, len(out.stdout), len(expected), out.stderr))
            cases += 1
    print(f"Matched {cases} file and listing cases with memory growth, grants and byte limits")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True, help="Rust wtime-aot binary")
    parser.add_argument("--build", type=Path, default=Path("build"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        compare(Path(tmp).resolve(), args.build, args.oracle)


if __name__ == "__main__":
    main()

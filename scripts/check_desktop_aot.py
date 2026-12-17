#!/usr/bin/env python3
"""Exercise the native macOS and Windows wtime-aot commands against Rust."""

import argparse
import hashlib
from pathlib import Path
import re
import struct
import subprocess
import tempfile

# (module (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
#         (func (export "_start") i32.const 37 call $exit))
EXIT = bytes.fromhex(
    "0061736d0100000001080260017f0060000002240116776173695f736e61"
    "7073686f745f70726576696577310970726f635f65786974000003020101"
    "070a01065f737461727400010a08010600412510000b"
)
EMPTY_START = bytes.fromhex("0061736d0100000001040160000003020100070a01065f737461727400000a040102000b")


def check_elf(path, library, qemu):
    image = path.read_bytes()
    assert image[:7] == b"\x7fELF\x02\x01\x01" and len(image) >= 64, path
    assert struct.unpack_from("<HH", image, 16) == (3 if library else 2, 183), path
    if not library and qemu:
        path.chmod(0o700)
        p = subprocess.run([qemu, path], capture_output=True, timeout=30)
        assert p.returncode == 37 and not p.stdout and not p.stderr, (p, path)
    return image


def exercise(args, compiler, root):
    root.mkdir()
    (root / "exit.wasm").write_bytes(EXIT)
    (root / "mini.wasm").write_bytes(EMPTY_START)
    (root / "directory").mkdir()

    def run(*cmd, status=0):
        proc = subprocess.run(
            [*(["wine"] if args.wine else []), compiler.resolve(), *cmd],
            cwd=root, capture_output=True, encoding="utf-8", timeout=60,
        )
        assert proc.returncode == status, (cmd, compiler, proc.returncode, proc.stderr)
        if not status:
            assert not proc.stderr, (cmd, proc.stderr)
        # A new process creates one fresh staging file for each invocation.
        return proc.stdout, re.sub(r"\.\d+\.0\.tmp:", ".PID.0.tmp:", proc.stderr)

    with (root / "large.wasm").open("wb") as file:
        file.truncate(67108865)
    traces = []
    for status, cmd in (
        (0, ["--help"]),
        (2, ["--version"]),
        (1, ["mini.wasm", "-o", "out", "--backend", "x64"]),
        (1, ["mini.wasm", "-o", "out", "--backend", "x64", "--target-cpu", "invalid"]),
        (1, ["build", "mini.wasm", "--backend", "x64", "--cache", "unused"]),
        (1, ["missing.wasm", "-o", "out"]),
        (1, ["missing.wasm", "--backend", "aarch64", "-o", "out"]),
        (4, ["large.wasm", "--backend", "aarch64", "-o", "out"]),
        (1, [".", "--backend", "aarch64", "-o", "out"]),
        (1, ["mini.wasm", "--backend", "aarch64", "-o", "absent/out"]),
        (1, ["mini.wasm", "--backend", "aarch64", "-o", "directory"]),
    ):
        traces.append((cmd, run(*cmd, status=status)))
    assert not (root / "out").exists() and (root / "directory").is_dir()
    assert not list(root.glob(".*.tmp"))

    for library in (False, True):
        module = "mini.wasm" if library else "exit.wasm"
        options = ["--backend", "aarch64", *(["--cdylib"] if library else [])]
        dest = root / "directory" / "new object"
        dest.write_bytes(b"old")
        assert run(module, *options, "-o", "directory/new object") == ("", "")
        check_elf(dest, library, args.qemu)
        assert list(dest.parent.iterdir()) == [dest]

        def build():
            line, _ = run("build", module, "--cache", "cache dir", *options)
            assert line.endswith("\n") and line.count("\n") == 1, line
            name = line.rstrip("\n")
            if args.wine:
                name = name.removeprefix("\\\\?\\Z:").replace("\\", "/")
            artifact = Path(name)
            assert artifact.is_absolute() and artifact.parent.parent.samefile(root / "cache dir"), line
            assert artifact.name == ("library.so" if library else "program")
            return artifact

        artifact = build()
        image = check_elf(artifact, library, args.qemu)
        stamp = artifact.stat().st_mtime_ns
        digest = artifact.with_name(artifact.name + ".sha256")
        assert digest.read_text().strip() == hashlib.sha256(image).hexdigest(), digest
        assert build() == artifact and artifact.stat().st_mtime_ns == stamp, artifact
        artifact.chmod(0o600)
        artifact.write_bytes(b"bad")
        assert build() == artifact
        assert check_elf(artifact, library, args.qemu) == image, artifact

    for project, backend in (("default", []), ("rust", ["--backend", "rust"]),
                             ("c", ["--backend", "c", "--cdylib"])):
        assert run("mini.wasm", *backend, "-o", project) == ("", "")
        required = (["types.h", "wtime_aot_rt.h", "rt_exports.c", "sc0.c"] if project == "c"
                    else ["Cargo.toml", "src/main.rs", "core/Cargo.toml", "p0/Cargo.toml"])
        for name in required:
            assert (root / project / name).stat().st_size, (compiler, project, name)
    return traces


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    parser.add_argument("--wine", action="store_true", help="compare two Windows executables on Linux")
    parser.add_argument("--qemu", type=Path, help="execute Linux AArch64 outputs with QEMU user mode")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        reference = exercise(args, args.oracle, Path(work) / "rust")
        candidate = exercise(args, args.aot, Path(work) / "goose")
        for (cmd, expected), (_, actual) in zip(reference, candidate, strict=True):
            assert expected == actual, (cmd, expected, actual)
    print(f"Matched {len(reference)} CLI cases, ARM64 executables and libraries, "
          "cache reuse and repair, and 3 project layouts")


if __name__ == "__main__":
    main()

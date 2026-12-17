#!/usr/bin/env python3
"""Exercise the native macOS and Windows wtime-aot commands against Rust."""

import argparse
import ctypes
import hashlib
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile

# (module (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
#         (func (export "_start") i32.const 37 call $exit))
EXIT = bytes.fromhex(
    "0061736d0100000001080260017f0060000002240116776173695f736e61"
    "7073686f745f70726576696577310970726f635f65786974000003020101"
    "070a01065f737461727400010a08010600412510000b"
)
EMPTY_START = bytes.fromhex("0061736d0100000001040160000003020100070a01065f737461727400000a040102000b")


# Export grow(i64) -> i64. Grow a 1..2 page memory, store/load the
# parameter at 65536, and add the unsigned result of memory.grow.
GROW = bytes.fromhex(
    "0061736d0100000001060160017e017e030201000504010101020708010467726f770000"
    "0a20011e01017f410140002101418080042000370300418080042903002001ad7c0b"
)


def sidecar(data):
    block = 262144
    if len(data) <= block:
        return hashlib.sha256(data).hexdigest()
    digest = hashlib.sha256(b"WTIME-MERKLE256K-1" + struct.pack("<Q", len(data)))
    for i in range(0, len(data), block):
        digest.update(hashlib.sha256(data[i:i + block]).digest())
    return "merkle256k:" + digest.hexdigest()


def check_library(artifact):
    # Leave the mapping in a short-lived child so Windows can remove the
    # DLL and the cache test can corrupt and republish the same path.
    lib = ctypes.CDLL(str(artifact))
    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    lib.wtime_aot_new.argtypes = [ptr, ptr, word, ctypes.POINTER(byte)]
    lib.wtime_aot_new.restype = ptr
    lib.wtime_aot_call_export.argtypes = [
        ptr, ctypes.c_char_p, ctypes.c_size_t, word, ctypes.POINTER(word), ctypes.POINTER(byte)
    ]
    lib.wtime_aot_call_export.restype = ctypes.c_int32
    lib.wtime_aot_drop.argtypes = [ptr]
    lib.wtime_aot_drop.restype = None
    trap = byte()
    context = lib.wtime_aot_new(None, None, 2, ctypes.byref(trap))
    assert context and not trap.value, (artifact, trap.value)
    try:
        for old in (1, 0xffffffff):
            value = word()
            rc = lib.wtime_aot_call_export(context, b"grow", 4, 41, ctypes.byref(value), ctypes.byref(trap))
            assert (rc, trap.value, value.value) == (0, 0, 41 + old), (artifact, rc, trap.value, value.value)
    finally:
        lib.wtime_aot_drop(context)


def call_library(artifact):
    subprocess.run([sys.executable, "-B", Path(__file__).resolve(), "--call-library", artifact],
                   check=True, timeout=30)


def test_native(compiler, root):
    (root / "grow.wasm").write_bytes(GROW)
    (root / "exit.wasm").write_bytes(EXIT)

    def invoke(*args):
        return subprocess.run([compiler.resolve(), *args], cwd=root, capture_output=True,
                              text=True, timeout=180, check=True).stdout

    if os.name == "nt":
        # The reference's exact-name PATH search can reject clang.exe and
        # rustc.exe. Exercise both generated projects with the installed tools.
        for backend in ("rust", "c"):
            invoke("grow.wasm", "-o", backend, "--backend", backend, "--cdylib")
        subprocess.run(["clang", "-O2", "-std=c99", "-ffp-contract=off", "-shared",
                        "rt_exports.c", "sc0.c", "sh0.c", "-o", "grow.dll"],
                       cwd=root / "c", check=True, timeout=90)
        call_library(root / "c/grow.dll")
        subprocess.run(["cargo", "+1.99.0", "build", "--release", "--offline", "--quiet"],
                       cwd=root / "rust", check=True, timeout=180,
                       env={**os.environ, "CARGO_TARGET_DIR": str(root / "rust/target")})
        call_library(root / "rust/target/release/aot_grow.dll")
        return

    def build(module, backend, *extra):
        name = invoke("build", module, "--backend", backend, "--cache", "host cache", *extra)
        path = Path(name.rstrip("\n"))
        assert name.count("\n") == 1 and path.parent.parent.samefile(root / "host cache"), name
        assert path.with_name(path.name + ".sha256").read_text().strip() == sidecar(path.read_bytes())
        assert not list((root / "host cache").glob(".work-*"))
        return path

    for backend in ("c", "rust"):
        artifact = build("grow.wasm", backend, "--cdylib")
        call_library(artifact)
        stamp = artifact.stat().st_mtime_ns
        assert build("grow.wasm", backend, "--cdylib") == artifact
        assert artifact.stat().st_mtime_ns == stamp, artifact
        artifact.chmod(0o600)
        artifact.write_bytes(b"bad")
        assert build("grow.wasm", backend, "--cdylib") == artifact
        call_library(artifact)

    ordinary = build("exit.wasm", "rust")
    trained = build("exit.wasm", "rust", "--train", "--", "a single training argument")
    assert trained != ordinary
    for program in (ordinary, trained):
        proc = subprocess.run([program], capture_output=True, timeout=30)
        assert proc.returncode == 37 and not proc.stdout and not proc.stderr, proc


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

    def run(*cmd, status=0, no_compilers=False):
        proc = subprocess.run(
            [*(["wine"] if args.wine else []), compiler.resolve(), *cmd],
            cwd=root, capture_output=True, encoding="utf-8", timeout=60,
            env={**os.environ, "PATH": "."} if no_compilers and not args.wine else None,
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
    for flags in (["rust"], ["rust", "--cdylib"], ["rust", "--rt", "nonexistent"],
                  ["c"], ["c", "--cdylib"], ["c", "--cdylib", "--target-cpu", "invalid!"],
                  ["c", "--cdylib", "--guard-pages"], ["c", "--cdylib", "--spectre-mitigations"],
                  ["c", "--cdylib", "--train"]):
        cmd = ["build", "mini.wasm", "--cache", "missing tools", "--backend", *flags]
        traces.append((cmd, run(*cmd, status=1, no_compilers=True)))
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
        assert digest.read_text().strip() == sidecar(image), digest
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
    if len(sys.argv) == 3 and sys.argv[1] == "--call-library":
        check_library(Path(sys.argv[2]))
        return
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
        if not args.wine:
            native = Path(work).resolve() / "native"
            native.mkdir()
            test_native(args.aot, native)
            print("Generated C and Rust libraries both passed initial growth, readback and the memory limit")
    print(f"Matched {len(reference)} CLI cases, ARM64 executables and libraries, "
          "cache reuse and repair, and 3 project layouts")


if __name__ == "__main__":
    main()

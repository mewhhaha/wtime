#!/usr/bin/env python3
"""Exercise the native macOS and Windows wtime-aot commands with generated C libraries."""

import argparse
import ctypes
import hashlib
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile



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

    def invoke(*args):
        return subprocess.run([compiler.resolve(), *args], cwd=root, capture_output=True,
                              text=True, timeout=180, check=True).stdout

    if os.name == "nt":
        invoke("grow.wasm", "-o", "c", "--backend", "c", "--cdylib")
        subprocess.run(["clang", "-O2", "-std=c99", "-ffp-contract=off", "-shared",
                        "rt_exports.c", "sc0.c", "sh0.c", "-o", "grow.dll"],
                       cwd=root / "c", check=True, timeout=90)
        call_library(root / "c/grow.dll")
        return

    def build(module, backend, *extra):
        name = invoke("build", module, "--backend", backend, "--cache", "host cache", *extra)
        path = Path(name.rstrip("\n"))
        assert name.count("\n") == 1 and path.parent.parent.samefile(root / "host cache"), name
        assert path.with_name(path.name + ".sha256").read_text().strip() == sidecar(path.read_bytes())
        assert not list((root / "host cache").glob(".work-*"))
        return path

    backend = "c"
    artifact = build("grow.wasm", backend, "--cdylib")
    call_library(artifact)
    stamp = artifact.stat().st_mtime_ns
    assert build("grow.wasm", backend, "--cdylib") == artifact
    assert artifact.stat().st_mtime_ns == stamp, artifact
    artifact.chmod(0o600)
    artifact.write_bytes(b"bad")
    assert build("grow.wasm", backend, "--cdylib") == artifact
    call_library(artifact)


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--call-library":
        check_library(Path(sys.argv[2]))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        native = Path(work).resolve() / "native"
        native.mkdir()
        test_native(args.aot, native)


if __name__ == "__main__":
    main()

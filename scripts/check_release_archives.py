"""Verify the exact archives staged by package_release.py on their native host."""
import argparse
import hashlib
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import zipfile

from package_release import TARGETS

X64_V2 = ("qemu-x86_64", "-cpu", "Nehalem")


def check_version(cmd, dest, expected):
    actual = subprocess.check_output(cmd, cwd=dest, text=True, timeout=30).strip()
    if actual != expected:
        raise ValueError(f"{cmd} returned {actual!r}, expected {expected!r}")


def check_x64_compiler(exe):
    """Run the installed compiler and its output on an x86-64-v2 CPU."""
    # (module (func (export "_start")))
    module = exe.parent / "start.wasm"
    module.write_bytes(bytes.fromhex(
        "0061736d01000000 010401600000 03020100 070a01065f73746172740000 0a040102000b"))
    program = exe.parent / "start.elf"
    for cmd in ([exe, "--help"],
                [exe, module, "--backend", "x64", "--target-cpu", "generic", "-o", program],
                [program]):
        subprocess.run([*X64_V2, *cmd], cwd=exe.parent, check=True, timeout=60)
    print("Verified packaged compiler startup, compilation and execution on Nehalem")


def check(directory, tag, target):
    manifest = directory / f"SHA256SUMS-{target}.txt"
    windows = "windows" in target
    extension = "zip" if windows else "tar.gz"
    files = ("wtime-cli", "wtime-run", "wtime-aot", "wtime-bindgen", "wtime-c-api")
    entries = manifest.read_text().splitlines()
    if len(entries) != len(files):
        raise ValueError(f"Expected {len(files)} archives in {manifest}")
    for tool, record in zip(files, entries):
        archive = directory / f"{tool}-{tag}-{target}.{extension}"
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        if record != f"{digest}  {archive.name}":
            raise ValueError(f"Checksum or name mismatch for {archive}")
        # A consumer installs each tool independently, sometimes by copying
        # only the executable. Do not let another archive supply dependencies.
        with tempfile.TemporaryDirectory() as work:
            dest = Path(work)
            if windows:
                with zipfile.ZipFile(archive) as z:
                    z.extractall(dest)
            else:
                with tarfile.open(archive) as t:
                    t.extractall(dest, filter="data")
            if tool == "wtime-c-api":
                static = "wtime_c_api.lib" if windows else "libwtime_c_api.a"
                dynamic = ("wtime_c_api.dll" if windows else
                           "libwtime_c_api.dylib" if "darwin" in target else "libwtime_c_api.so")
                for path in (dest / "include/wtime.h", dest / "lib" / static):
                    if not path.stat().st_size:
                        raise ValueError(f"Empty SDK file {path}")
                # Windows holds DLL files open until the loading process exits.
                cmd = [sys.executable, "-B", "-c",
                       "import ctypes, sys\nlib = ctypes.CDLL(sys.argv[1])\n"
                       "lib.wtime_version.restype = ctypes.c_char_p\nprint(lib.wtime_version().decode())",
                       dest / "lib" / dynamic]
                expected = tag[1:]
            else:
                exe = dest / (tool + (".exe" if windows else ""))
                if tool == "wtime-aot":
                    subprocess.run([exe, "--help"], cwd=dest, capture_output=True, check=True, timeout=30)
                    if target == "x86_64-unknown-linux-gnu":
                        check_x64_compiler(exe)
                    continue
                cmd = [exe, "--version"]
                expected = f"{tool} {tag[1:]}"
                if target == "x86_64-unknown-linux-gnu":
                    check_version([*X64_V2, *cmd], dest, expected)
            check_version(cmd, dest, expected)
    print(f"Verified five {target} archives, checksums and installed tools for {tag}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=TARGETS, required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--directory", type=Path, default=Path("dist"))
    opts = parser.parse_args()
    check(opts.directory, opts.tag, opts.target)

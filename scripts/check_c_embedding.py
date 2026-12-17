"""Link native C clients against both Goose library formats."""
import argparse
import ctypes
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from check_c_api import ROOT, header_names


def client(tmp, label, source, library):
    folder = tmp / label
    folder.mkdir(exist_ok=True)
    name = source.stem + ("-exchange" if source.parent == tmp else "")
    if os.name == "nt":
        # Put each DLL next to its client to isolate equal filenames.
        if library.name.endswith(".dll.lib"):
            dll = library.with_suffix("")
            shutil.copyfile(dll, folder / dll.name)
        exe = folder / (name + ".exe")
        cmd = ["clang", "-std=c11", "-UNDEBUG", "-D_CRT_SECURE_NO_WARNINGS", "-Iinclude",
               source, library, "-lntdll", "-lbcrypt", "-lws2_32", "-o", exe]
    else:
        exe = folder / name
        cmd = ["cc", "-std=c11", "-UNDEBUG", "-Iinclude", source, library,
               "-pthread", "-lm", f"-Wl,-rpath,{library.parent}", "-o", exe]
    subprocess.run(cmd, check=True, cwd=tmp)
    return exe


def compare(tmp, tools, inputs):
    header = ROOT / "include/wtime.h"
    api = header_names(header)
    assert len(api) == 77, api
    shutil.copytree(header.parent, tmp / "include")
    if os.name == "nt":
        shared = "wtime_c_api.dll"
        link = shared + ".lib"
        archive = "wtime_c_api.lib"
    else:
        shared = link = "libwtime_c_api.dylib" if sys.platform == "darwin" else "libwtime_c_api.so"
        archive = "libwtime_c_api.a"
    lib = ctypes.CDLL(str(tools / shared))
    missing = sorted(name for name in api if not getattr(lib, name, None))
    assert not missing, missing
    print(f"Goose shared library supplies {len(api)} API names", flush=True)
    libraries = {"Goose": tools / link, "Static": tools / archive}
    fixture = ROOT / "tests/fixtures/c-api"
    for name in ("lifecycle", "callback", "core", "generations", "command"):
        guest = "core" if name == "generations" else name
        args = [] if name == "lifecycle" else [inputs / f"{guest}.wasm"]
        reference = None
        for label, library in libraries.items():
            exe = client(tmp, label, fixture / f"{name}.c", library)
            p = subprocess.run([exe, *args], cwd=tmp, capture_output=True, timeout=60)
            if p.returncode:
                raise RuntimeError(f"{label} {name} failed ({p.returncode}): {p.stderr!r}")
            if reference is None:
                reference = p.stdout
            elif p.stdout != reference:
                raise AssertionError((name, label, p.stdout, reference))
        print(f"Goose shared and Goose static passed {name}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tools", type=Path)
    parser.add_argument("inputs", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        compare(Path(td), args.tools.resolve(), args.inputs.resolve())


if __name__ == "__main__":
    main()
